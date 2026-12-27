use std::any::Any;

use iced::{
    Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Renderer as _, Shell, Widget as IcedWidget,
        graphics::geometry::Renderer as _,
        layout::{Layout, Limits, Node},
        mouse,
        mouse::Interaction,
        overlay, renderer,
        widget::{
            Id, Operation, Tree,
            tree::{State, Tag},
        },
    },
    widget::canvas::Frame,
};

use crate::{
    backends::{finish, replay_ordered},
    draw::{DrawListBuilder, Rect},
    hosts::scroll::{Bar, Window},
    interact::{CursorShape, Hit, Input, Outcome, PointerOwnership, iced as iced_interact},
    render::{Published, Skin},
};

/// The window a viewport keeps between frames, and whether the last press
/// landed inside it. Keys reach a rack only after such a press.
struct Held {
    focused: bool,
    window: Window,
}

/// A window over a child taller than itself.
///
/// Iced's built-in scrollable hides its offset, which would force duplicate
/// state for a scrollbar. This viewport shares the common window with Masonry,
/// keeping wheel distance and scrollbar math identical.
pub(crate) struct Viewport<'a> {
    skin: &'a Skin,
    child: Element<'a, Published>,
    height: Length,
    width: Length,
}

impl<'a> Viewport<'a> {
    pub(crate) const fn new(
        child: Element<'a, Published>,
        width: Length,
        height: Length,
        skin: &'a Skin,
    ) -> Self {
        Self {
            skin,
            child,
            height,
            width,
        }
    }
}

impl IcedWidget<Published, Theme, Renderer> for Viewport<'_> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.child)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.child));
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let Some(child) = layout.children().next() else {
            return;
        };
        renderer.with_layer(bounds, |renderer| {
            self.child.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                child,
                cursor,
                &bounds,
            );
        });
        let mut list = DrawListBuilder::default();
        tree.state.downcast_ref::<Held>().window.indicate(
            Rect {
                h: bounds.height,
                w: bounds.width,
                x: 0.0,
                y: 0.0,
            },
            (Bar::new(self.skin), cursor.is_over(bounds)),
            &mut list,
        );
        let list = list.finish();
        if list.commands().is_empty() {
            return;
        }
        renderer.with_layer(bounds, |renderer| {
            renderer.with_translation(Vector::new(bounds.x, bounds.y), |renderer| {
                let mut frame = Frame::new(renderer, bounds.size());
                replay_ordered(&list, &mut frame, self.skin.text_resources.as_ref());
                renderer.draw_geometry(finish(frame.into_geometry()));
            });
        });
    }

    /// The window is the declared box; the child keeps whatever height it asked
    /// for and the window moves it under itself.
    ///
    /// Measures the scrolled axis uncompressed so a `Fill` child reports its
    /// content size. A compressed limit would match the window height, leaving
    /// nothing to scroll.
    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &Limits) -> Node {
        let size = limits.resolve(self.width, self.height, limits.max());
        let inner = Limits::with_compression(
            Size::ZERO,
            Size::new(size.width, f32::INFINITY),
            Size::new(false, true),
        );
        let mut child = self
            .child
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, &inner);
        let offset = tree
            .state
            .downcast_mut::<Held>()
            .window
            .measured(child.size().height, size.height);
        child.move_to_mut(Point::new(0.0, -offset));
        Node::with_children(size, vec![child])
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        renderer: &Renderer,
    ) -> Interaction {
        let bounds = layout.bounds();
        let window = &tree.state.downcast_ref::<Held>().window;
        let shape = window.cursor(&iced_interact::hit(bounds, cursor), Bar::new(self.skin));
        if shape != CursorShape::None {
            return shape.into();
        }
        layout
            .children()
            .next()
            .map_or_else(Interaction::default, |child| {
                self.child.as_widget().mouse_interaction(
                    &tree.children[0],
                    child,
                    cursor,
                    &bounds,
                    renderer,
                )
            })
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let bounds = layout.bounds();
        let Some(child) = layout.children().next() else {
            return;
        };
        operation.container(None, bounds);
        operation.traverse(&mut |operation| {
            operation.custom(None, bounds, tree.state.downcast_mut::<Held>());
            self.child
                .as_widget_mut()
                .operate(&mut tree.children[0], child, renderer, operation);
        });
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Published, Theme, Renderer>> {
        overlay::from_children(
            std::slice::from_mut(&mut self.child),
            tree,
            layout,
            renderer,
            &layout.bounds().intersection(viewport).unwrap_or_default(),
            translation,
        )
    }

    fn size(&self) -> Size<Length> {
        Size::new(self.width, self.height)
    }

    fn state(&self) -> State {
        State::new(Held {
            focused: false,
            window: Window::new(),
        })
    }

    fn tag(&self) -> Tag {
        Tag::of::<Held>()
    }

    /// The window hears its own gesture before the child does, and the child
    /// then hears the event as one outside itself. The wheel goes to the child
    /// first. The window takes only what the child left.
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let bar = Bar::new(self.skin);
        let held = tree.state.downcast_mut::<Held>();
        if matches!(
            event,
            Event::Window(iced::window::Event::RedrawRequested(_))
        ) && held.window.animating(bar)
        {
            shell.request_redraw();
        }
        let input = iced_interact::input_at(event, cursor);
        let hit = iced_interact::hit(bounds, cursor);
        let taken = input.is_some_and(|input| settle(held.first(input, &hit, bar), shell));
        let within = if taken || (starts_gesture(event) && bar.covers(&hit)) {
            mouse::Cursor::Unavailable
        } else if starts_gesture(event) {
            clipped(cursor, bounds)
        } else {
            cursor
        };
        let Some(child) = layout.children().next() else {
            return;
        };
        let shown = bounds.intersection(viewport);
        self.child.as_widget_mut().update(
            &mut tree.children[0],
            event,
            child,
            within,
            renderer,
            clipboard,
            shell,
            &shown.unwrap_or_default(),
        );
        if let Some(input) = input
            && shown.is_some()
            && !shell.is_event_captured()
        {
            let held = tree.state.downcast_mut::<Held>();
            settle(held.unclaimed(input, &hit, bar), shell);
        }
    }
}

impl Held {
    /// Offers the window what it hears before its child. A primary press gives
    /// it the keys or takes them away.
    fn first(&mut self, input: Input<'_>, hit: &Hit, bar: Bar) -> Outcome<f32> {
        let Input::Pointer(pointer) = input else {
            return Outcome::IGNORED;
        };
        if pointer.presses_primary() {
            self.focused = hit.over();
        }
        self.window.pointer(input, hit, bar)
    }

    /// Offers the window an input that no control took. A key reaches it only
    /// while it holds the keys, any other input only over it.
    fn unclaimed(&mut self, input: Input<'_>, hit: &Hit, bar: Bar) -> Outcome<f32> {
        let reaches = match input {
            Input::KeyPressed { .. } => self.focused,
            _ => hit.over(),
        };
        if reaches {
            self.window.unclaimed(input, hit, bar)
        } else {
            Outcome::IGNORED
        }
    }
}

/// Tells every window about a primary press that a control above them took.
/// A window under the press takes the keys, and any other gives them up. A
/// gesture whose lift never came ends.
pub(crate) struct Pressed {
    /// Where the press landed, or `None` outside the window that holds the
    /// widgets under visit.
    at: Option<Point>,
}

impl Pressed {
    /// The notice of `input`, if that is a primary press.
    pub(crate) fn of(input: Option<Input<'_>>, cursor: mouse::Cursor) -> Option<Self> {
        let pressed = matches!(input, Some(Input::Pointer(pointer)) if pointer.presses_primary());
        pressed.then(|| Self {
            at: cursor.position(),
        })
    }
}

impl Operation for Pressed {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let at = self.at;
        operate(self);
        self.at = at;
    }

    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
        if let Some(held) = state.downcast_mut::<Held>() {
            self.at = self.at.filter(|at| bounds.contains(*at));
            held.focused = self.at.is_some();
            held.window.let_go();
        } else if let Some(anchor) = state.downcast_mut::<super::anchored::State>() {
            anchor.press = self.at.filter(|at| bounds.contains(*at));
        }
    }
}

/// Whether `event` starts a gesture. A gesture already under way keeps its
/// pointer when that pointer leaves the window.
const fn starts_gesture(event: &Event) -> bool {
    matches!(
        event,
        Event::Mouse(mouse::Event::ButtonPressed(_) | mouse::Event::WheelScrolled { .. })
            | Event::Touch(iced::touch::Event::FingerPressed { .. })
    )
}

/// The pointer as the children of one box see it: itself while it is inside
/// that box, and nothing at all while it is outside. A child laid out past
/// the edge of a viewport is not under a pointer that never entered it.
/// That holds whatever the child's own layout still says its box is.
pub(crate) fn clipped(cursor: mouse::Cursor, bounds: Rectangle) -> mouse::Cursor {
    match cursor.position() {
        Some(point) if bounds.contains(point) => cursor,
        Some(_) | None => mouse::Cursor::Unavailable,
    }
}

/// Shows what the window did with an input, and answers whether it took it.
fn settle(outcome: Outcome<f32>, shell: &mut Shell<'_, Published>) -> bool {
    if outcome.is_captured() {
        shell.capture_event();
    }
    if outcome.has_value() {
        shell.invalidate_layout();
    }
    if outcome.has_value() || outcome.ownership() != PointerOwnership::Unchanged {
        shell.request_redraw();
    }
    outcome.is_captured()
}

impl<'a> From<Viewport<'a>> for Element<'a, Published> {
    fn from(viewport: Viewport<'a>) -> Self {
        Self::new(viewport)
    }
}

#[cfg(test)]
mod tests {
    use iced::{
        advanced::clipboard,
        mouse::{Cursor, ScrollDelta},
        widget::Space,
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{builtin, iced::testing::headless_renderer, skin::ScrollStyle};

    mod consts {
        use iced::Point;

        pub(super) const CONTENT: f32 = 300.0;
        pub(super) const END: f32 = 240.0;
        pub(super) const OUTER: f32 = 100.0;
        pub(super) const RACK: f32 = 200.0;
        pub(super) const RAIL: f32 = 2.0;
        pub(super) const STEP: f32 = 40.0;
        pub(super) const WIDTH: f32 = 200.0;
        pub(super) const WHEEL: Point = Point { x: 100.0, y: 50.0 };
    }

    struct TakesWheel;

    impl IcedWidget<Published, Theme, Renderer> for TakesWheel {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Fixed(consts::WIDTH), Length::Fixed(consts::CONTENT))
        }

        fn layout(&mut self, _tree: &mut Tree, _renderer: &Renderer, limits: &Limits) -> Node {
            Node::new(limits.resolve(
                Length::Fixed(consts::WIDTH),
                Length::Fixed(consts::CONTENT),
                limits.max(),
            ))
        }

        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut Renderer,
            _theme: &Theme,
            _style: &renderer::Style,
            _layout: Layout<'_>,
            _cursor: Cursor,
            _viewport: &Rectangle,
        ) {
        }

        fn update(
            &mut self,
            _tree: &mut Tree,
            event: &Event,
            _layout: Layout<'_>,
            _cursor: Cursor,
            _renderer: &Renderer,
            _clipboard: &mut dyn Clipboard,
            shell: &mut Shell<'_, Published>,
            _viewport: &Rectangle,
        ) {
            if matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. })) {
                shell.capture_event();
            }
        }
    }

    struct Rig<'a> {
        element: Element<'a, Published>,
        node: Node,
        renderer: Renderer,
        tree: Tree,
        viewport: Rectangle,
    }

    impl<'a> Rig<'a> {
        fn mount(element: Element<'a, Published>, viewport: Size) -> Self {
            let renderer = headless_renderer();
            let tree = Tree::new(element.as_widget());
            let mut rig = Self {
                element,
                node: Node::new(Size::ZERO),
                renderer,
                tree,
                viewport: Rectangle::with_size(viewport),
            };
            rig.layout();
            rig
        }

        fn layout(&mut self) {
            self.node = self.element.as_widget_mut().layout(
                &mut self.tree,
                &self.renderer,
                &Limits::new(Size::ZERO, self.viewport.size()),
            );
        }

        fn wheel_at(&mut self, at: Point, y: f32) {
            let mut clipboard = clipboard::Null;
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            self.element.as_widget_mut().update(
                &mut self.tree,
                &Event::Mouse(mouse::Event::WheelScrolled {
                    delta: ScrollDelta::Lines { x: 0.0, y },
                }),
                Layout::new(&self.node),
                Cursor::Available(at),
                &self.renderer,
                &mut clipboard,
                &mut shell,
                &self.viewport,
            );
            self.layout();
        }
    }

    fn racked() -> Skin {
        let mut skin = builtin::skin().clone();
        skin.scroll.style = ScrollStyle::Rack;
        skin
    }

    fn space(height: f32) -> Element<'static, Published> {
        Space::new()
            .width(Length::Fixed(consts::WIDTH))
            .height(Length::Fixed(height))
            .into()
    }

    fn stacked<'a>(plain: &'a Skin, rack: &'a Skin, content: f32) -> Element<'a, Published> {
        Viewport::new(
            Viewport::new(
                space(content),
                Length::Fixed(consts::WIDTH),
                Length::Fixed(consts::RACK),
                rack,
            )
            .into(),
            Length::Fixed(consts::WIDTH),
            Length::Fixed(consts::OUTER),
            plain,
        )
        .into()
    }

    fn child_y(layout: Layout<'_>) -> f32 {
        layout
            .children()
            .next()
            .expect("the viewport lays out its child")
            .bounds()
            .y
    }

    fn nested_offsets(node: &Node) -> (f32, f32) {
        let outer = Layout::new(node);
        let rack = outer
            .children()
            .next()
            .unwrap_or_else(|| panic!("BUG: the outer window holds the rack"));
        (-child_y(outer), rack.bounds().y - child_y(rack))
    }

    fn offset(node: &Node) -> f32 {
        -child_y(Layout::new(node))
    }

    #[kithara::test]
    fn a_nested_rack_takes_the_wheel_before_the_outer_window() {
        let rack = racked();
        let mut rig = Rig::mount(
            stacked(builtin::skin(), &rack, consts::CONTENT),
            Size::new(consts::WIDTH, consts::OUTER),
        );

        rig.wheel_at(consts::WHEEL, -1.0);

        assert_eq!(nested_offsets(&rig.node), (0.0, consts::STEP));
    }

    #[kithara::test]
    fn a_nested_rack_keeps_the_wheel_at_its_limit() {
        let rack = racked();
        let mut rig = Rig::mount(
            stacked(builtin::skin(), &rack, consts::END),
            Size::new(consts::WIDTH, consts::OUTER),
        );

        rig.wheel_at(consts::WHEEL, -1.0);
        rig.wheel_at(consts::WHEEL, -1.0);

        assert_eq!(nested_offsets(&rig.node), (0.0, consts::STEP));
    }

    #[kithara::test]
    fn wheel_over_a_nested_rack_rail_moves_the_rack() {
        let rack = racked();
        let mut rig = Rig::mount(
            stacked(builtin::skin(), &rack, consts::CONTENT),
            Size::new(consts::WIDTH, consts::OUTER),
        );

        rig.wheel_at(Point::new(consts::RAIL, consts::WHEEL.y), -1.0);

        assert_eq!(nested_offsets(&rig.node), (0.0, consts::STEP));
    }

    #[kithara::test]
    fn a_control_that_takes_the_wheel_keeps_it_from_the_rack() {
        let rack = racked();
        let mut rig = Rig::mount(
            Viewport::new(
                Element::new(TakesWheel),
                Length::Fixed(consts::WIDTH),
                Length::Fixed(consts::RACK),
                &rack,
            )
            .into(),
            Size::new(consts::WIDTH, consts::RACK),
        );

        rig.wheel_at(consts::WHEEL, -1.0);

        assert_eq!(offset(&rig.node), 0.0);
    }
}
