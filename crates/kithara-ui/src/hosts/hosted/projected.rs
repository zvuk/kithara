use crate::{
    draw::{DrawList, Rect},
    render::document::Ctx,
    shaping::TextContext,
};

pub(crate) trait Projected {
    fn draw_list(&self, text: &mut TextContext, bounds: Rect) -> DrawList;

    /// Keep frames active while the thumb is held, visible, or fading.
    fn animating(&self) -> bool;

    fn refresh(&self, ctx: Ctx<'_, '_>) -> bool;
}
