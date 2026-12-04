use iced::{
    Event, Point, Rectangle, Renderer, Size, Theme,
    advanced::{
        Clipboard, Shell,
        layout::{Layout, Node},
        mouse,
        mouse::Interaction,
        overlay,
        overlay::Element,
        renderer,
    },
};
use num_traits::cast::AsPrimitive;

use super::{program::targets, widget::PickerState};
use crate::{
    iced::{layer::draw_host_layer, picker::paint::PickerPaint},
    render::{InputOwner, Published},
};

pub(super) struct PickerPortal<'a, 'b> {
    pub(super) paint: &'a PickerPaint<'a>,
    pub(super) state: &'b mut PickerState,
    pub(super) path: &'a str,
    pub(super) owner: InputOwner,
    pub(super) anchor: Rectangle,
}

impl overlay::Overlay<Published, Theme, Renderer> for PickerPortal<'_, '_> {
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
        Some(Element::new(Box::new(PickerOverlay {
            anchor: self.anchor,
            owner: self.owner,
            paint: self.paint,
            path: self.path,
            state: self.state,
        })))
    }
}

struct PickerOverlay<'a, 'b> {
    paint: &'a PickerPaint<'a>,
    state: &'b mut PickerState,
    path: &'a str,
    owner: InputOwner,
    anchor: Rectangle,
}

impl overlay::Overlay<Published, Theme, Renderer> for PickerOverlay<'_, '_> {
    fn draw(
        &self,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
    ) {
        let mut text = self.state.text().borrow_mut();
        let text = text.get_or_insert_with(|| self.paint.skin().text_resources.as_ref().into());
        let layer =
            self.paint
                .popup_layer(text, self.anchor.into(), self.state.snapshot().highlighted);
        draw_host_layer(renderer, &layer, self.paint.skin().text_resources.as_ref());
    }

    fn layout(&mut self, _renderer: &Renderer, _bounds: Size) -> Node {
        Node::new(Size::new(
            self.anchor.width,
            self.paint.item_height() * AsPrimitive::<f32>::as_(self.paint.item_count()),
        ))
        .move_to(Point::new(
            self.anchor.x,
            self.anchor.y + self.anchor.height,
        ))
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
    ) -> Interaction {
        if cursor.is_over(layout.bounds()) {
            Interaction::Pointer
        } else {
            Interaction::None
        }
    }

    fn update(
        &mut self,
        event: &Event,
        _layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
    ) {
        if matches!(self.owner, InputOwner::Engine) {
            return;
        }
        let targets = targets(
            self.path,
            self.anchor,
            cursor,
            true,
            self.paint.item_count(),
            self.paint.item_height(),
        );
        if self.state.update(event, &targets, shell) {
            shell.request_redraw();
            shell.invalidate_layout();
        }
    }
}
