use kithara_platform::time::Duration;

pub(crate) const QUARTER_TURN: f32 = 90.0;
pub(crate) const HALF_TURN: f32 = 180.0;
pub(crate) const THREE_QUARTER_TURN: f32 = 270.0;
pub(crate) const FULL_TURN: f32 = 360.0;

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

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) const HINT_GAP: f32 = 6.0;
#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) const HINT_PAD_X: f32 = 8.0;
#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) const HINT_PAD_Y: f32 = 4.0;
#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) const FOCUS_WIDTH: f32 = 1.0;
/// How far a focus ring stands out of its control: a clear pixel and the ring.
#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) const FOCUS_REACH: f32 = 1.0 + FOCUS_WIDTH;
