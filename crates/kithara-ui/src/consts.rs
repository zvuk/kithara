use kithara_platform::time::Duration;

/// The slot of an item template that holds the fill's document.
pub(crate) const CONTENT: &str = "content";
/// How long the scroll thumb stays drawn after the offset last changed.
pub(crate) const SCROLL_THUMB_LINGER: Duration = Duration::from_millis(800);
/// How long the scroll thumb takes to leave once it stops being drawn in full.
pub(crate) const SCROLL_THUMB_FADE: Duration = Duration::from_millis(150);

/// The room a modal keeps between itself and every edge of the window it
/// stands in. A window narrower than a modal's least size plus this margin
/// on both sides cannot hold it whole.
pub const MODAL_MARGIN: f32 = 24.0;
