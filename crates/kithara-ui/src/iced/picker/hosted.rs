use std::cell::{Cell, RefCell};

use iced::{
    Event, Renderer, Size, Theme,
    advanced::{
        Clipboard, Shell,
        layout::{Layout, Node},
        mouse, overlay,
        overlay::{Element, Nested},
        renderer,
        widget::Operation,
    },
};

use crate::render::Published;

pub(crate) fn hosted_picker_overlay<'a>(
    child: Element<'a, Published, Theme, Renderer>,
    route: impl for<'b> FnMut(&Event, (mouse::Cursor, Size), &mut Shell<'b, Published>) -> bool + 'a,
) -> Element<'a, Published, Theme, Renderer> {
    Element::new(Box::new(HostedPickerPortal {
        route,
        child: RefCell::new(Nested::new(child)),
        room: Cell::new(Size::ZERO),
    }))
}

struct HostedPickerPortal<'a, F> {
    route: F,
    child: RefCell<Nested<'a, Published, Theme, Renderer>>,
    /// The window as the last layout saw it.
    room: Cell<Size>,
}

impl<F> overlay::Overlay<Published, Theme, Renderer> for HostedPickerPortal<'_, F>
where
    F: for<'a> FnMut(&Event, (mouse::Cursor, Size), &mut Shell<'a, Published>) -> bool,
{
    fn draw(
        &self,
        _renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
    ) {
    }

    fn layout(&mut self, _renderer: &Renderer, _bounds: Size) -> Node {
        Node::new(Size::ZERO)
    }

    fn overlay<'a>(
        &'a mut self,
        _layout: Layout<'a>,
        _renderer: &Renderer,
    ) -> Option<Element<'a, Published, Theme, Renderer>> {
        Some(Element::new(Box::new(HostedPickerLayer {
            child: &self.child,
            room: &self.room,
            route: &mut self.route,
        })))
    }
}

struct HostedPickerLayer<'a, 'child, F> {
    route: &'a mut F,
    child: &'a RefCell<Nested<'child, Published, Theme, Renderer>>,
    room: &'a Cell<Size>,
}

impl<F> overlay::Overlay<Published, Theme, Renderer> for HostedPickerLayer<'_, '_, F>
where
    F: for<'a> FnMut(&Event, (mouse::Cursor, Size), &mut Shell<'a, Published>) -> bool,
{
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> Node {
        self.room.set(bounds);
        self.child.borrow_mut().layout(renderer, bounds)
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
    ) {
        if (self.route)(event, (cursor, self.room.get()), shell) {
            return;
        }
        self.child
            .borrow_mut()
            .update(event, layout, cursor, renderer, clipboard, shell);
    }

    delegate::delegate! {
        to self.child.borrow_mut() {
            fn mouse_interaction(
                &self,
                layout: Layout<'_>,
                cursor: mouse::Cursor,
                renderer: &Renderer,
            ) -> mouse::Interaction;
            fn draw(
                &self,
                renderer: &mut Renderer,
                theme: &Theme,
                style: &renderer::Style,
                layout: Layout<'_>,
                cursor: mouse::Cursor,
            );
            fn operate(&mut self, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation);
        }
    }
}
