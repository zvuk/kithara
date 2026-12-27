use iced::{
    Event, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Renderer as _, Shell,
        graphics::geometry::Renderer as _,
        layout::{Layout, Node},
        overlay,
        overlay::Element,
        renderer,
    },
    event::Status,
    mouse::{self, Cursor},
    widget::canvas::{Action, Frame, Geometry, Program},
    window,
};
use kithara_platform::time::Instant;

use crate::{
    backends::finish,
    draw::{DrawListBuilder, Rect},
    hosts::surface::{Entry, SteppingSurface},
    iced::tree::step,
    interact::iced as iced_interact,
    render::{Published, Skin},
};

pub(crate) struct WheelSurface<'skin> {
    pub(crate) path: String,
    pub(crate) entry: Option<(String, &'skin Skin)>,
}

struct Editor<'editor, 'skin> {
    wheel: &'editor WheelSurface<'skin>,
    state: &'editor mut SteppingSurface,
    bounds: Rectangle,
}

impl overlay::Overlay<Published, Theme, Renderer> for Editor<'_, '_> {
    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        cursor: Cursor,
    ) {
        let bounds = layout.bounds();
        renderer.with_translation(Vector::new(bounds.x, bounds.y), |renderer| {
            for geometry in Program::draw(self.wheel, self.state, renderer, theme, bounds, cursor) {
                renderer.draw_geometry(geometry);
            }
        });
    }

    fn layout(&mut self, _: &Renderer, _: Size) -> Node {
        Node::new(self.bounds.size()).move_to(self.bounds.position())
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: Cursor,
        _: &Renderer,
        _: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
    ) {
        if !cursor.is_over(layout.bounds()) || !matches!(event, Event::Mouse(_) | Event::Touch(_)) {
            self.wheel
                .dispatch(self.state, event, layout.bounds(), cursor, shell);
        }
    }
}

impl WheelSurface<'_> {
    pub(crate) fn dispatch(
        &self,
        state: &mut SteppingSurface,
        event: &Event,
        bounds: Rectangle,
        cursor: Cursor,
        shell: &mut Shell<'_, Published>,
    ) {
        let editing = state.editing();
        if let Some(action) = Program::update(self, state, event, bounds, cursor) {
            let (message, redraw, status) = action.into_inner();
            if let Some(message) = message {
                shell.publish(message);
            }
            shell.request_redraw_at(redraw);
            if status == Status::Captured {
                shell.capture_event();
            }
        }
        if editing != state.editing() {
            shell.invalidate_widgets();
            shell.request_redraw();
        }
    }

    pub(crate) fn editor<'a>(
        &'a self,
        state: &'a mut SteppingSurface,
        bounds: Rectangle,
    ) -> Element<'a, Published, Theme, Renderer> {
        Element::new(Box::new(Editor {
            state,
            bounds,
            wheel: self,
        }))
    }
}

impl Program<Published> for WheelSurface<'_> {
    type State = SteppingSurface;

    fn draw(
        &self,
        state: &SteppingSurface,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: Cursor,
    ) -> Vec<Geometry> {
        let Some((_, skin)) = self.entry.as_ref().filter(|_| state.editing()) else {
            return Vec::new();
        };
        let mut frame = Frame::new(renderer, bounds.size());
        let mut list = DrawListBuilder::default();
        state.paint(
            &mut list,
            Rect {
                x: 0.0,
                y: 0.0,
                w: bounds.width,
                h: bounds.height,
            },
            skin,
        );
        crate::backends::replay_ordered(&list.finish(), &mut frame, skin.text_resources.as_ref());
        vec![finish(frame.into_geometry())]
    }

    fn mouse_interaction(
        &self,
        state: &SteppingSurface,
        bounds: Rectangle,
        cursor: Cursor,
    ) -> mouse::Interaction {
        state.cursor(&iced_interact::hit(bounds, cursor)).into()
    }

    fn update(
        &self,
        state: &mut SteppingSurface,
        event: &Event,
        bounds: Rectangle,
        cursor: Cursor,
    ) -> Option<Action<Published>> {
        let input = iced_interact::input(event)?;
        let hit = iced_interact::hit(bounds, cursor);
        let editing = state.editing();
        if matches!(event, Event::Window(window::Event::Unfocused)) {
            state.close();
        }
        let entry = self
            .entry
            .as_ref()
            .map(|(value, skin)| Entry { value, skin });
        let outcome = state.on_input(input, &hit, Instant::now(), entry);
        if (editing || state.editing()) && outcome.clone().value().is_none() {
            return Some(if outcome.is_captured() {
                Action::request_redraw().and_capture()
            } else {
                Action::request_redraw()
            });
        }
        step(&self.path, outcome)
    }
}

#[cfg(test)]
mod tests {
    use iced::{Point, mouse::ScrollDelta};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{builtin, render::ControlAction};

    #[kithara::test]
    fn the_surface_publishes_its_step_under_its_own_path() {
        let surface = WheelSurface {
            path: "deck-a/tempo".to_owned(),
            entry: None,
        };
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(80.0, 38.0));
        let cursor = Cursor::Available(Point::new(40.0, 19.0));
        let detent = Event::Mouse(mouse::Event::WheelScrolled {
            delta: ScrollDelta::Lines { x: 0.0, y: -1.0 },
        });

        let action = surface
            .update(&mut SteppingSurface::default(), &detent, bounds, cursor)
            .expect("a detent over the surface must publish");

        assert_eq!(
            action.into_inner().0,
            Some(Published::Gesture {
                path: "deck-a/tempo".to_owned(),
                action: ControlAction::StepScalar(1.0),
            })
        );
    }

    #[kithara::test]
    fn a_lost_focus_closes_the_open_field_and_is_not_captured() {
        let surface = WheelSurface {
            path: "deck-a/tempo".to_owned(),
            entry: Some(("120".to_owned(), builtin::skin())),
        };
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(80.0, 38.0));
        let cursor = Cursor::Available(Point::new(40.0, 19.0));
        let mut state = SteppingSurface::default();
        let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        for _ in 0..2 {
            surface.update(&mut state, &press, bounds, cursor);
        }
        assert!(state.editing());

        let lost_focus = Event::Window(window::Event::Unfocused);
        let action = surface.update(&mut state, &lost_focus, bounds, cursor);

        assert!(!state.editing());
        let (_, _, status) = action.expect("the closed field is drawn").into_inner();
        assert_eq!(status, Status::Ignored);
    }
}
