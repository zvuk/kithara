use iced::{
    Element, Length, Rectangle, Renderer, Size, Theme,
    advanced::{
        Renderer as _, Widget,
        layout::{Layout, Limits, Node},
        mouse::Cursor,
        renderer::Style,
        widget::Tree,
    },
};
use iced_wgpu::primitive::Renderer as _;

use crate::{
    backends::{iced_group::Composite, rect_rectangle},
    draw::{Pt, Rect, Transform},
    render::{Published, Skin, presentation::Presentation},
};

trait GroupRenderer {
    fn supports_groups(&self) -> bool;
}

impl GroupRenderer for iced_wgpu::Renderer {
    fn supports_groups(&self) -> bool {
        true
    }
}

impl<B> GroupRenderer for iced_renderer::fallback::Renderer<iced_wgpu::Renderer, B> {
    fn supports_groups(&self) -> bool {
        matches!(self, Self::Primary(_))
    }
}

struct Layer<'skin> {
    presentation: Presentation,
    skin: &'skin Skin,
}

pub(crate) fn layer<'a>(presentation: &Presentation, skin: &'a Skin) -> Element<'a, Published> {
    Element::new(Layer {
        presentation: presentation.handle(),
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
        let parent = Transform::translate(Pt {
            x: bounds.x,
            y: bounds.y,
        });
        self.presentation.paint(
            Rect {
                x: 0.0,
                y: 0.0,
                w: bounds.width,
                h: bounds.height,
            },
            parent,
            |sample, group| {
                let Some(mut clip) = sample.clip.map(rect_rectangle) else {
                    return;
                };
                clip.x += bounds.x;
                clip.y += bounds.y;
                let Some(clip) = clip.intersection(viewport) else {
                    return;
                };
                if !renderer.supports_groups() {
                    group.refused.get_or_init(|| ());
                    return;
                }
                let mut primitive = Composite::new(
                    group.picture.clone(),
                    self.skin.text_resources.clone(),
                    bounds,
                    clip,
                    sample.state.pose.matrix(),
                    sample.state.opacity,
                );
                primitive.refused = group.refused.clone();
                renderer.with_layer(clip, |renderer| renderer.draw_primitive(bounds, primitive));
            },
        );
    }

    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &Limits) -> Node {
        Node::new(limits.max())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }
}
