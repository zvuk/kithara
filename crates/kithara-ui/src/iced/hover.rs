use iced::{
    Color, Element, Event, Length, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Renderer as _, Shell, Widget as IcedWidget,
        layout::{Layout, Limits, Node},
        mouse::{Cursor, Interaction},
        overlay,
        renderer::{Quad, Style},
        widget::{
            Operation, Tree,
            tree::{State, Tag},
        },
    },
};

use crate::render::Published;

/// Fills the box behind an element while the pointer is over it. The host of
/// the press follows the same pointer and asks for the frame.
pub(crate) fn hover_filled(child: Element<'_, Published>, fill: Color) -> Element<'_, Published> {
    Element::new(HoverFill { child, fill })
}

/// Stands in the tree and in the layout as the child itself.
struct HoverFill<'a> {
    child: Element<'a, Published>,
    fill: Color,
}

impl IcedWidget<Published, Theme, Renderer> for HoverFill<'_> {
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &Style,
        layout: Layout<'_>,
        cursor: Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        if cursor.is_over(bounds) {
            let quad = Quad {
                bounds,
                ..Quad::default()
            };
            renderer.fill_quad(quad, self.fill);
        }
        let child = self.child.as_widget();
        child.draw(tree, renderer, theme, style, layout, cursor, viewport);
    }

    delegate::delegate! {
        to self.child.as_widget() {
            fn children(&self) -> Vec<Tree>;
            fn diff(&self, tree: &mut Tree);
            fn mouse_interaction(
                &self,
                tree: &Tree,
                layout: Layout<'_>,
                cursor: Cursor,
                viewport: &Rectangle,
                renderer: &Renderer,
            ) -> Interaction;
            fn size(&self) -> Size<Length>;
            fn size_hint(&self) -> Size<Length>;
            fn state(&self) -> State;
            fn tag(&self) -> Tag;
        }
        to self.child.as_widget_mut() {
            fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &Limits) -> Node;
            fn operate(
                &mut self,
                tree: &mut Tree,
                layout: Layout<'_>,
                renderer: &Renderer,
                operation: &mut dyn Operation,
            );
            fn overlay<'b>(
                &'b mut self,
                tree: &'b mut Tree,
                layout: Layout<'b>,
                renderer: &Renderer,
                viewport: &Rectangle,
                translation: Vector,
            ) -> Option<overlay::Element<'b, Published, Theme, Renderer>>;
            fn update(
                &mut self,
                tree: &mut Tree,
                event: &Event,
                layout: Layout<'_>,
                cursor: Cursor,
                renderer: &Renderer,
                clipboard: &mut dyn Clipboard,
                shell: &mut Shell<'_, Published>,
                viewport: &Rectangle,
            );
        }
    }
}
