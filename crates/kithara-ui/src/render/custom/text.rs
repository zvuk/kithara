use super::Size2;
use crate::{
    shaping::{GlyphRun, TextContext},
    skin::TextRoleSkin,
};

/// Borrowed access to Kithara's canonical text shaper.
///
/// This facade owns no cache and no font collection. Custom widgets so
/// receive the same metrics as built-in Kithara controls instead of creating a
/// second text answer at the host boundary.
#[derive(derive_more::From)]
pub struct TextMeasurer<'a> {
    pub(crate) context: &'a mut TextContext,
}

impl<'a> TextMeasurer<'a> {
    /// Measures a shaped run without retaining a second cached layout.
    #[must_use]
    pub fn measure(&mut self, content: &str, role: TextRoleSkin, max_width: Option<f32>) -> Size2 {
        let run = self.shape(content, role, max_width);
        Size2::new(run.width(), run.height())
    }

    /// Shapes text with the complete skin role and an optional wrapping width.
    #[must_use]
    pub fn shape(&mut self, content: &str, role: TextRoleSkin, max_width: Option<f32>) -> GlyphRun {
        self.context.shape(content, role, max_width)
    }
}
