use iced::{
    Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Shell, Widget as IcedWidget,
        layout::{Layout, Limits, Node},
        mouse,
        mouse::Interaction,
        overlay, renderer,
        widget::{
            Operation, Tree,
            tree::{State, Tag},
        },
    },
};

use crate::{
    draw::Pt,
    hosts::event::control_event,
    iced::tree::blur_skipped,
    interact::{Input, PointerPhase, Propagation, iced as iced_interact, recognizers::Carry},
    render::{ControlAction, Published, Snap},
};

/// Puts one child of a stage at a point in it, and lets the pointer carry it
/// where the document says it can be carried.
pub(crate) fn placed<'a>(
    path: String,
    at: Pt,
    carried: bool,
    snap: Option<Snap>,
    child: Element<'a, Published>,
) -> Element<'a, Published> {
    Element::new(Placed {
        child,
        snap,
        at,
        path,
        carried,
    })
}

struct Placed<'a> {
    child: Element<'a, Published>,
    snap: Option<Snap>,
    at: Pt,
    path: String,
    carried: bool,
}

impl Placed<'_> {
    /// The box the child ended up in, which is what the pointer is tested
    /// against: the placement itself is the whole stage.
    fn child_bounds(layout: Layout<'_>) -> Rectangle {
        layout
            .children()
            .next()
            .map_or_else(|| layout.bounds(), |child| child.bounds())
    }

    fn culled(layout: Layout<'_>, viewport: &Rectangle) -> bool {
        !Self::child_bounds(layout).intersects(viewport)
    }

    /// Where a corner in the window lands in the stage that holds it.
    fn in_stage(corner: Pt, layout: Layout<'_>) -> Pt {
        let origin = layout.bounds();
        Pt {
            x: corner.x - origin.x,
            y: corner.y - origin.y,
        }
    }
}

impl IcedWidget<Published, Theme, Renderer> for Placed<'_> {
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
        viewport: &Rectangle,
    ) {
        let Some(child) = layout.children().next() else {
            return;
        };
        if Self::culled(layout, viewport) {
            return;
        }
        self.child.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            child,
            cursor,
            viewport,
        );
    }

    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &Limits) -> Node {
        let room = limits.max();
        let child = self
            .child
            .as_widget_mut()
            .layout(
                &mut tree.children[0],
                renderer,
                &Limits::new(Size::ZERO, room),
            )
            .move_to(Point::new(self.at.x, self.at.y));
        Node::with_children(room, vec![child])
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> Interaction {
        let carry = tree.state.downcast_ref::<Carry>();
        if Self::culled(layout, viewport) && !carry.is_carried() {
            return Interaction::None;
        }
        if self.carried && (carry.is_carried() || cursor.is_over(Self::child_bounds(layout))) {
            return carry.cursor().into();
        }
        let Some(child) = layout.children().next() else {
            return Interaction::default();
        };
        self.child.as_widget().mouse_interaction(
            &tree.children[0],
            child,
            cursor,
            viewport,
            renderer,
        )
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            self.child.as_widget_mut().operate(
                &mut tree.children[0],
                layout.child(0),
                renderer,
                operation,
            );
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
            viewport,
            translation,
        )
    }

    /// A placement fills its stage and places its child inside it. This lets
    /// the child stand anywhere instead of following container flow.
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn state(&self) -> State {
        State::new(Carry::default())
    }

    fn tag(&self) -> Tag {
        Tag::of::<Carry>()
    }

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
        let input = iced_interact::input(event);
        if Self::culled(layout, viewport) {
            match input {
                Some(Input::Pointer(p)) if p.phase == PointerPhase::Down => return,
                Some(Input::KeyPressed { .. } | Input::KeyReleased { .. }) => {
                    blur_skipped(&mut tree.children[0], shell);
                    return;
                }
                _ => {}
            }
        }
        if let Some(child) = layout.children().next() {
            self.child.as_widget_mut().update(
                &mut tree.children[0],
                event,
                child,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }
        if !self.carried || shell.is_event_captured() {
            return;
        }
        let Some(input) = input else {
            return;
        };
        let hit = iced_interact::hit(Self::child_bounds(layout), cursor);
        let outcome = tree.state.downcast_mut::<Carry>().on_input(input, &hit);
        if let Some(corner) = outcome.value() {
            let at = Self::in_stage(corner, layout);
            let at = self.snap.as_ref().map_or(at, |snap| snap.take(at));
            shell.publish(control_event(&self.path, ControlAction::Place(at)));
        }
        if outcome.propagation() == Propagation::Captured {
            shell.capture_event();
        }
    }
}
