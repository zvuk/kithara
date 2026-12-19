use crate::{
    atoms::icon::mark::Marked,
    draw::{DrawListBuilder, Rect, Rgba},
    hosts::icons::Mark,
    shaping::TextContext,
};

/// One icon on its own, centred in the box it was given.
///
/// Unlike a button or rail icon, this icon is the whole control. Nothing sits
/// beside it, so it centers in the box instead of starting on the left.
#[derive(Clone, PartialEq, kithara_derive::ControlPainter)]
#[control_painter(
    data = GlyphData,
    draw = self.paint(list, text, data, bounds)
)]
pub(crate) struct Glyph {
    size: f32,
}

/// What a glyph is handed each frame: the art and colour it draws right now.
#[derive(Clone, PartialEq)]
pub(crate) struct GlyphData {
    pub(crate) mark: Mark,
    pub(crate) color: Rgba,
}

impl Glyph {
    pub(crate) const fn new(size: f32) -> Self {
        Self { size }
    }

    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &GlyphData,
        bounds: Rect,
    ) {
        Marked::new(data.mark, self.size).centred(list, text, bounds, data.color);
    }
}
