use std::collections::BTreeMap;

use kithara_platform::time::Duration;

use crate::interact::ScrollAxis;

/// Alignment of the untransformed content of a Scroll.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum SnapMode {
    /// Items have equal pitch in logical points. The band is a viewport fraction in 0..=1.
    Item { extent: f32, band: f32 },
    /// A page fills one viewport and aligns to its leading edge.
    Page,
}

/// Bind a Scroll node at mount by its full path in [`super::Reads::scroll`].
/// Supply unique keys in display order. Start the first item at the content
/// origin. The application draws the band and applies poses after alignment.
///
/// Only a changed release or rest in [`super::UiEvent::Scroll`] selects a key.
/// Empty lists, duplicate keys and missing explicit selections expose no
/// position through `Ui::scroll_position(path)`.
///
/// Bind tap, hold and cancellation paths in `slots`. Other controls keep
/// capture. The first frame after direct input starts the hold clock.
/// Pass motion to `Ui::frame_with_input` to resolve a tie with a hold.
/// Drive frames until the host returns to idle.
#[derive(bon::Builder, Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ScrollSnap {
    /// Direction of increasing offsets.
    pub axis: ScrollAxis,
    /// Where the active item aligns.
    pub snap: SnapMode,
    /// Stable identities of the items.
    pub keys: Vec<u64>,
    /// Initial key or an explicit selection from the application.
    pub selected: Option<u64>,
    /// Map an activation path to its current key. Other controls keep their own capture.
    #[builder(default)]
    pub slots: BTreeMap<String, u64>,
    /// Minimum axial travel in logical points. The distance must be positive.
    #[builder(default = 6.0)]
    pub threshold: f32,
    /// Optional delay for a stationary item press.
    pub hold: Option<Duration>,
    /// Time from release to rest on the UI clock.
    #[builder(default = Duration::from_millis(240))]
    pub max_coast: Duration,
}

#[cfg(any(feature = "iced", feature = "masonry"))]
impl ScrollSnap {
    pub(crate) fn slot_key(&self, path: &str) -> Option<u64> {
        self.slots
            .get(path)
            .copied()
            .filter(|key| self.keys.contains(key))
    }
}

/// A position before the caller applies object poses.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct ScrollPosition {
    /// Nearest key. A tie selects the next key.
    pub key: u64,
    /// Logical points from the first aligned item.
    pub offset: f32,
    /// Fraction of aligned travel. One key has zero travel.
    pub progress: f32,
}

/// Only a phase with `changed: true` requests a new selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ScrollPhase {
    /// The content moved without a selection.
    Motion,
    /// A slot kept its press through release.
    Tap { key: u64 },
    /// A slot reached the hold deadline.
    Hold { key: u64 },
    /// A pan, lost capture, or a new binding retired the pending press.
    Cancel { key: u64 },
    /// The user released a pan.
    Release { changed: bool },
    /// The viewport settled or took a keyboard or wheel step.
    Rest { changed: bool },
}
