use std::sync::OnceLock;

use iced::{
    Rectangle, Renderer, Size,
    advanced::graphics::cache::{Cache as ValueCache, Cached, State},
    widget::canvas::{Frame, Geometry, Group},
};

use crate::{
    backends::finish,
    draw::{DrawList, Rect},
    iced::controls::{PaintState, Probe},
    shaping::TextResources,
};

#[derive(Debug, Clone)]
struct Prepared {
    bounds: Rectangle,
    geometry: <Geometry as Cached>::Cache,
}

/// Geometry is linearized once before entering the shared renderer cache.
#[derive(Debug)]
pub(crate) struct Cache {
    inner: ValueCache<Prepared>,
}

impl Cache {
    pub(crate) fn clear(&self) {
        self.inner.clear();
    }

    pub(crate) fn draw(
        &self,
        renderer: &Renderer,
        size: Size,
        draw: impl FnOnce(&mut Frame),
    ) -> Geometry {
        self.draw_with_bounds(renderer, Rectangle::with_size(size), draw)
    }

    pub(crate) fn draw_with_bounds(
        &self,
        renderer: &Renderer,
        bounds: Rectangle,
        draw: impl FnOnce(&mut Frame),
    ) -> Geometry {
        let previous = match &*self.inner.state().borrow() {
            State::Filled { current } if current.bounds == bounds => {
                return <Geometry as Cached>::load(&current.geometry);
            }
            State::Filled { current } => Some(current.geometry.clone()),
            State::Empty { previous } => previous.as_ref().map(|value| value.geometry.clone()),
        };
        let mut frame = Frame::with_bounds(renderer, bounds);
        draw(&mut frame);
        let geometry = finish(frame.into_geometry()).cache(self.inner.group(), previous);
        let result = <Geometry as Cached>::load(&geometry);
        self.inner.put(Prepared { bounds, geometry });
        result
    }
}

/// The group shared by every canvas cache this toolkit builds.
fn group() -> Group {
    static GROUP: OnceLock<Group> = OnceLock::new();
    *GROUP.get_or_init(Group::unique)
}

/// An empty canvas cache in the shared group.
pub(crate) fn canvas() -> Cache {
    Cache {
        inner: ValueCache::with_group(group()),
    }
}

/// Bounds and paint state for one immediate-mode mark-and-replay pass.
pub(crate) struct MarkReplay<'a, K>
where
    K: PartialEq,
{
    pub(crate) paint: &'a PaintState<K>,
    pub(crate) renderer: &'a mut Renderer,
    pub(crate) text_resources: &'a TextResources,
    pub(crate) layout_bounds: Rectangle,
    pub(crate) paint_bounds: Rectangle,
}

/// Guards empty layout boxes, marks from a local origin rect, then replays.
pub(crate) fn mark_and_replay<K, Asked>(
    args: &mut MarkReplay<'_, K>,
    probe: impl FnOnce(Rect) -> Asked,
    build: impl FnOnce(Rect) -> DrawList,
) where
    K: PartialEq,
    Asked: Probe<Key = K>,
{
    if args.layout_bounds.width < 1.0 || args.layout_bounds.height < 1.0 {
        return;
    }
    let local = Rect {
        h: args.paint_bounds.height,
        w: args.paint_bounds.width,
        x: 0.0,
        y: 0.0,
    };
    let paint_bounds = args.paint_bounds;
    args.paint.mark(probe(local), || build(local));
    args.paint.replay(
        args.renderer,
        paint_bounds,
        |_| Rectangle::with_size(paint_bounds.size()),
        args.text_resources,
    );
}

macro_rules! forward_anchor_widget {
    () => {
        fn draw(
            &self,
            tree: &Tree,
            renderer: &mut Renderer,
            theme: &Theme,
            style: &renderer::Style,
            layout: Layout<'_>,
            cursor: iced::mouse::Cursor,
            viewport: &Rectangle,
        ) {
            self.anchor.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                layout,
                cursor,
                viewport,
            );
        }

        fn layout(
            &mut self,
            tree: &mut Tree,
            renderer: &Renderer,
            limits: &iced::advanced::layout::Limits,
        ) -> iced::advanced::layout::Node {
            self.anchor
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, limits)
        }

        fn mouse_interaction(
            &self,
            tree: &Tree,
            layout: Layout<'_>,
            cursor: iced::mouse::Cursor,
            viewport: &Rectangle,
            renderer: &Renderer,
        ) -> iced::mouse::Interaction {
            self.anchor.as_widget().mouse_interaction(
                &tree.children[0],
                layout,
                cursor,
                viewport,
                renderer,
            )
        }
    };
}

pub(crate) use forward_anchor_widget;

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use iced::{Color, Font, Pixels, Point, Renderer, Size, widget::canvas::Frame};
    use kithara_test_utils::kithara;

    use super::canvas;

    #[kithara::test]
    fn geometry_is_prepared_only_after_invalidation_or_bounds_change() {
        let renderer =
            Renderer::Secondary(iced_tiny_skia::Renderer::new(Font::DEFAULT, Pixels(16.0)));
        let cache = canvas();
        let count = Cell::new(0);
        let draw = |frame: &mut Frame| {
            count.set(count.get() + 1);
            frame.fill_rectangle(Point::ORIGIN, Size::new(8.0, 8.0), Color::WHITE);
        };
        cache.draw(&renderer, Size::new(32.0, 32.0), draw);
        cache.draw(&renderer, Size::new(32.0, 32.0), |_| {
            panic!("a cache hit must not prepare geometry")
        });
        cache.clear();
        cache.draw(&renderer, Size::new(32.0, 32.0), draw);
        cache.draw(&renderer, Size::new(64.0, 32.0), draw);
        assert_eq!(count.get(), 3);
    }
}
