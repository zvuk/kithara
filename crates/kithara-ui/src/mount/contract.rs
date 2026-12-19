use crate::{size::SizeSpec, skin::SkinDoc};

/// One built-in control, described in the one file that owns it.
///
/// The document settles this half, so it compiles without a renderer.
/// Each host adds its own trait for the same types.
pub(crate) trait Control {
    /// Whether that size is what a parent composes with. A control that says
    /// no takes its box from whatever holds it.
    fn composes_size(&self) -> bool {
        true
    }

    /// The size the skin gives this control, before any override the document
    /// declares on the node itself.
    fn size(&self, skin: &SkinDoc) -> SizeSpec;
}
