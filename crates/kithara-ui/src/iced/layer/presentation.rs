use iced::{
    Element, Event, Length, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Renderer as _, Shell, Widget,
        layout::{Layout, Limits, Node},
        mouse::{Cursor, Interaction},
        overlay,
        renderer::Style,
        widget::{
            Operation, Tree,
            tree::{State, Tag},
        },
    },
};
use iced_wgpu::primitive::Renderer as _;

use crate::{
    backends::{LinearGeometry as _, iced_group::Composite, rect_rectangle},
    draw::Transform,
    render::{Published, Skin, presentation::Presentation},
};

pub(crate) struct Masked<'child> {
    pub(crate) child: Element<'child, Published>,
    pub(crate) presentation: Presentation,
    pub(crate) pose: Transform,
    pub(crate) region: Option<crate::module::HitRegion>,
}

impl Widget<Published, Theme, Renderer> for Masked<'_> {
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
        let origin = Transform::translate(layout.position().into());
        let masks = &self.presentation.masks;
        masks
            .borrow_mut()
            .push((self.pose.then(origin), self.region.clone()));
        self.child
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
        masks.borrow_mut().pop();
    }

    delegate::delegate! {
        to self.child.as_widget() {
            fn children(&self) -> Vec<Tree>;
            fn diff(&self, tree: &mut Tree);
            fn state(&self) -> State;
            fn tag(&self) -> Tag;
            fn size(&self) -> Size<Length>;
            fn size_hint(&self) -> Size<Length>;
            fn mouse_interaction(&self, tree: &Tree, layout: Layout<'_>, cursor: Cursor, viewport: &Rectangle, renderer: &Renderer) -> Interaction;
        }
        to self.child.as_widget_mut() {
            fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &Limits) -> Node;
            fn operate(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation);
            fn update(&mut self, tree: &mut Tree, event: &Event, layout: Layout<'_>, cursor: Cursor, renderer: &Renderer, clipboard: &mut dyn Clipboard, shell: &mut Shell<'_, Published>, viewport: &Rectangle);
            fn overlay<'b>(&'b mut self, tree: &'b mut Tree, layout: Layout<'b>, renderer: &Renderer, viewport: &Rectangle, translation: Vector) -> Option<overlay::Element<'b, Published, Theme, Renderer>>;
        }
    }
}

struct Layer<'skin> {
    presentation: Presentation,
    skin: &'skin Skin,
}

pub(crate) fn layer<'a>(presentation: &Presentation, skin: &'a Skin) -> Element<'a, Published> {
    Element::new(Layer {
        presentation: presentation.clone(),
        skin,
    })
}

impl Widget<Published, Theme, Renderer> for Layer<'_> {
    fn draw(
        &self,
        _: &Tree,
        renderer: &mut Renderer,
        _: &Theme,
        _: &Style,
        layout: Layout<'_>,
        _: Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let stage = Rectangle::with_size(bounds.size()).into();
        let parent = Transform::translate(bounds.position().into());
        self.presentation
            .paint(stage, parent, |state, clip, group| {
                let clip = rect_rectangle(clip) + Vector::new(bounds.x, bounds.y);
                let Some(clip) = clip.intersection(viewport) else {
                    return;
                };
                let Some(gpu) = renderer.primary() else {
                    group.refused.get_or_init(|| ());
                    return;
                };
                let resources = &self.skin.text_resources;
                let primitive = Composite::new(gpu, group, resources, bounds, clip, state);
                renderer.with_layer(clip, |renderer| renderer.draw_primitive(bounds, primitive));
            });
    }

    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &Limits) -> Node {
        Node::new(limits.max())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }
}
