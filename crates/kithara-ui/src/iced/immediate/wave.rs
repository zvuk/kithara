use std::cell::RefCell;

use iced::{
    Element, Event, Length, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Renderer as _, Shell, Widget as IcedWidget,
        graphics::geometry::Renderer as _,
        layout::{self, Layout, Node},
        renderer,
        widget::{
            Tree,
            tree::{State, Tag},
        },
    },
    event::Status,
    keyboard::{Event as KeyboardEvent, Modifiers},
    mouse::{self, Button, Cursor, Interaction},
    widget::canvas::{Action, Geometry},
    window,
};
use kithara_platform::time::Instant;

use crate::{
    atoms::wave::{
        face::{Drawn, Wave as Face},
        hero::HeroCanvas,
        strips::WaveStrips,
        zoom_math::{window_bounds, zoom_for_wheel},
    },
    backends::{layer_ranges, replay_slice_ordered_in},
    draw::{DrawListBuilder, Rect},
    hosts::hosted::finite_scale,
    iced::{
        controls::snapped,
        immediate::cache,
        paint::x_to_norm,
        tree::{Widget, scalar, scalar_child},
    },
    interact::{
        CursorShape, Hover, Input, iced as iced_interact,
        recognizers::{Scalar, ScalarState, Track},
    },
    module::WaveStyle,
    render::{Published, Skin},
    shaping::TextContext,
};

/// The waveform with the gesture only the immediate host recognises: shift to
/// mark a loop, the wheel to zoom, a drag to scrub. The picture is the shared
/// painter's; this adds nothing to it.
#[derive(bon::Builder)]
pub(crate) struct MiniWave<'path, 'skin> {
    skin: &'skin Skin,
    path: &'path str,
    data: Drawn,
    style: WaveStyle,
}

impl<'a, 'skin: 'a> Widget<'a> for MiniWave<'_, 'skin> {
    fn view(self) -> Element<'a, Published> {
        let painter = Face::new(self.style, self.skin);
        let hero = painter.hero();
        let drag = Scalar::builder()
            .track(if hero {
                Track::RelativeHorizontal {
                    scale: self.data.zoom.into(),
                    value: self.data.progress,
                }
            } else {
                Track::HorizontalClick
            })
            .hover(Hover::new(if hero {
                CursorShape::Grab
            } else {
                CursorShape::Pointer
            }))
            .build();
        Element::new(MiniWaveCanvas {
            drag,
            painter,
            data: self.data,
            path: self.path.to_owned(),
            skin: self.skin,
        })
    }
}

struct MiniWaveCanvas<'skin> {
    skin: &'skin Skin,
    data: Drawn,
    painter: Face,
    drag: Scalar,
    path: String,
}

struct MiniWaveState {
    /// One tessellated layer cache per draw-order layer so images never paint
    /// ahead of non-image geometry that follows them in the neutral draw list.
    layers: RefCell<Vec<cache::Cache>>,
    modifiers: Modifiers,
    loop_start: Option<f32>,
    /// Everything the picture is built from. The cache is dropped exactly when
    /// this changes, so a reused picture can never be a stale one.
    painted: RefCell<Option<Painted>>,
    scale: f32,
    strips: RefCell<WaveStrips>,
    text: RefCell<Option<TextContext>>,
    drag: ScalarState,
}

impl Default for MiniWaveState {
    fn default() -> Self {
        Self {
            layers: RefCell::default(),
            drag: ScalarState::default(),
            loop_start: None,
            modifiers: Modifiers::default(),
            painted: RefCell::default(),
            scale: 1.0,
            strips: RefCell::default(),
            text: RefCell::default(),
        }
    }
}

/// The inputs that decide what the wave looks like.
#[derive(PartialEq)]
struct Painted {
    data: Drawn,
    bounds: Rectangle,
    scale_bits: u32,
    overlay: bool,
}

impl IcedWidget<Published, Theme, Renderer> for MiniWaveCanvas<'_> {
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        cursor: Cursor,
        _viewport: &Rectangle,
    ) {
        let placed = layout.bounds();
        if placed.width < 1.0 || placed.height < 1.0 {
            return;
        }
        let state = tree.state.downcast_ref::<MiniWaveState>();
        let geometries = self.layer_geometries(state, renderer, placed, cursor);
        let clip = Rectangle::with_size(placed.size());
        renderer.with_translation(Vector::new(placed.x, placed.y), |renderer| {
            for geometry in geometries {
                renderer.with_layer(clip, |renderer| {
                    renderer.draw_geometry(geometry);
                });
            }
        });
    }

    fn layout(&mut self, _tree: &mut Tree, _renderer: &Renderer, limits: &layout::Limits) -> Node {
        layout::atomic(limits, Length::Fill, Length::Fill)
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> Interaction {
        if self.data.has_waveform() {
            let state = tree.state.downcast_ref::<MiniWaveState>();
            self.drag
                .cursor(&state.drag, &iced_interact::hit(layout.bounds(), cursor))
                .into()
        } else {
            Interaction::default()
        }
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn state(&self) -> State {
        State::new(MiniWaveState::default())
    }

    fn tag(&self) -> Tag {
        Tag::of::<MiniWaveState>()
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<MiniWaveState>();
        if let Some(action) = self.update_state(state, event, layout.bounds(), cursor) {
            let (message, redraw, status) = action.into_inner();
            shell.request_redraw_at(redraw);
            if let Some(message) = message {
                shell.publish(message);
            }
            if matches!(status, Status::Captured) {
                shell.capture_event();
            }
        }
    }
}

impl MiniWaveCanvas<'_> {
    fn layer_geometries(
        &self,
        state: &MiniWaveState,
        renderer: &Renderer,
        placed: Rectangle,
        cursor: Cursor,
    ) -> Vec<Geometry> {
        let bounds = snapped(placed);
        let show_overlay = !cursor.is_over(iced_bounds(self.painter.overlay_bounds(
            &self.data,
            Rect {
                h: bounds.height,
                w: bounds.width,
                x: bounds.x,
                y: bounds.y,
            },
        )));
        let bounds = local_bounds(&bounds, placed);
        let scale = state.scale;
        let scale_bits = scale.to_bits();
        let stale = state.painted.borrow().as_ref().is_none_or(|painted| {
            painted.data != self.data
                || painted.bounds != placed
                || painted.scale_bits != scale_bits
                || painted.overlay != show_overlay
        });
        let size = Size::new(placed.width, placed.height);
        let mut layers = state.layers.borrow_mut();
        if !stale {
            return layers
                .iter()
                .map(|cache| cache.draw(renderer, size, |_| {}))
                .collect();
        }
        let mut text = state.text.borrow_mut();
        let text = text.get_or_insert_with(|| self.skin.text_resources.as_ref().into());
        let mut strips = state.strips.borrow_mut();
        let mut builder = DrawListBuilder::default();
        let mut canvas = HeroCanvas {
            list: &mut builder,
            text,
            strips: &mut strips,
            scale,
        };
        self.painter
            .paint_with_strips(&mut canvas, &self.data, bounds, show_overlay);
        let list = builder.finish();
        let ranges = layer_ranges(&list);
        layers.resize_with(ranges.len(), cache::canvas);
        let whole = Rect {
            h: placed.height,
            w: placed.width,
            x: 0.0,
            y: 0.0,
        };
        let geometries = layers
            .iter()
            .zip(ranges)
            .map(|(cache, range)| {
                cache.clear();
                cache.draw(renderer, size, |frame| {
                    replay_slice_ordered_in(
                        &list.commands()[range],
                        frame,
                        self.skin.text_resources.as_ref(),
                        whole,
                    );
                })
            })
            .collect();
        *state.painted.borrow_mut() = Some(Painted {
            bounds: placed,
            data: self.data.clone(),
            scale_bits,
            overlay: show_overlay,
        });
        geometries
    }

    fn loop_gesture(
        &self,
        state: &mut MiniWaveState,
        event: &Event,
        bounds: Rectangle,
        cursor: Cursor,
    ) -> Option<Action<Published>> {
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(Button::Left))
                if state.modifiers.shift() && cursor.is_over(bounds) =>
            {
                let start = self.track_position(bounds, cursor)?;
                state.loop_start = Some(start);
                Some(scalar_child(&self.path, "loop_start", f64::from(start)))
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) if state.loop_start.is_some() => {
                let end = self.track_position(bounds, cursor)?;
                Some(scalar_child(&self.path, "loop_end", f64::from(end)))
            }
            Event::Mouse(mouse::Event::ButtonReleased(Button::Left))
                if state.loop_start.take().is_some() =>
            {
                Some(Action::capture())
            }
            _ => None,
        }
    }

    fn track_position(&self, bounds: Rectangle, cursor: Cursor) -> Option<f32> {
        let position = cursor.position()?;
        let window = window_bounds(self.data.progress, self.data.zoom);
        x_to_norm(position.x - bounds.x, &window, bounds.width)
    }

    fn update_state(
        &self,
        state: &mut MiniWaveState,
        event: &Event,
        bounds: Rectangle,
        cursor: Cursor,
    ) -> Option<Action<Published>> {
        if let Event::Window(window::Event::Rescaled(scale)) = event {
            if let Some(scale) = finite_scale(*scale) {
                state.scale = scale;
            }
            return None;
        }
        if let Event::Keyboard(KeyboardEvent::ModifiersChanged(modifiers)) = event {
            state.modifiers = *modifiers;
            return None;
        }
        if !self.data.has_waveform() {
            return None;
        }
        if self.painter.hero()
            && let Some(action) = self.loop_gesture(state, event, bounds, cursor)
        {
            return Some(action);
        }
        if self.painter.hero()
            && let Some(Input::Wheel(scroll)) = iced_interact::input(event)
            && cursor.is_over(bounds)
        {
            let zoom = zoom_for_wheel(self.data.zoom, scroll.y());
            return Some(scalar_child(&self.path, "zoom", f64::from(f32::from(zoom))));
        }
        let input = iced_interact::input(event)?;
        let hit = iced_interact::hit(bounds, cursor);
        scalar(
            &self.path,
            self.drag
                .on_input(&mut state.drag, input, &hit, Instant::now())
                .map(f64::from),
        )
    }
}

/// The whole-pixel box the painter draws into, in the coordinates of the canvas
/// it is placed at.
///
/// iced lays the geometry down at the box the solver arrived at, fractions and
/// all, so a painter drawing from the canvas origin would put its bars half a
/// pixel off the grid the retained host - which is handed the snapped box -
/// draws them on. Carrying the snap across as an offset lands the same ink on
/// the same pixels in both hosts.
const fn local_bounds(bounds: &Rectangle, placed: Rectangle) -> Rect {
    Rect {
        h: bounds.height,
        w: bounds.width,
        x: bounds.x - placed.x,
        y: bounds.y - placed.y,
    }
}

const fn iced_bounds(bounds: Rect) -> Rectangle {
    Rectangle {
        height: bounds.h,
        width: bounds.w,
        x: bounds.x,
        y: bounds.y,
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    mod consts {
        use super::*;

        /// A box the solver put on a half pixel, which is where the two hosts drew
        /// the same waveform on different rows.
        pub(super) const PLACED: Rectangle = Rectangle {
            height: 120.5,
            width: 262.5,
            x: 197.5,
            y: 182.25,
        };
    }

    /// Where the painter's own origin ends up on the screen.
    fn origin(placed: Rectangle) -> (f32, f32) {
        let local = local_bounds(&snapped(placed), placed);
        (placed.x + local.x, placed.y + local.y)
    }

    #[kithara::test]
    fn a_canvas_placed_off_the_grid_draws_from_the_column_beside_it() {
        assert_eq!(
            origin(consts::PLACED).0,
            198.0,
            "the painter must start on the pixel column the retained host draws from"
        );
    }

    #[kithara::test]
    fn a_canvas_placed_off_the_grid_draws_from_the_row_beside_it() {
        assert_eq!(
            origin(consts::PLACED).1,
            182.0,
            "the painter must start on the pixel row the retained host draws from"
        );
    }

    #[kithara::test]
    fn a_canvas_already_on_the_grid_draws_from_its_own_origin() {
        let placed = Rectangle {
            height: 120.0,
            width: 262.0,
            x: 212.0,
            y: 85.0,
        };
        let local = local_bounds(&snapped(placed), placed);

        assert_eq!((local.x, local.y), (0.0, 0.0));
    }

    #[kithara::test]
    fn the_painter_is_handed_the_size_the_snapped_box_covers() {
        let local = local_bounds(&snapped(consts::PLACED), consts::PLACED);

        assert_eq!((local.w, local.h), (262.0, 121.0));
    }
}
