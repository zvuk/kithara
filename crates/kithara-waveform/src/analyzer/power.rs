use std::{num::NonZeroU32, ops::Range};

pub(super) type PowerSink<'a> = Option<&'a mut dyn FnMut(Range<u64>, BandPower)>;

/// Per-channel mean-square levels of a reduced source window, before display gain.
/// Each side contains broadband, low, low-mid, high-mid and high power.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct BandPower {
    pub(super) mean: [[f64; 5]; 2],
    pub(super) frames: NonZeroU32,
}

impl BandPower {
    #[must_use]
    pub const fn mean_square(self) -> [[f64; 5]; 2] {
        self.mean
    }

    #[must_use]
    pub const fn frames(self) -> NonZeroU32 {
        self.frames
    }
}
