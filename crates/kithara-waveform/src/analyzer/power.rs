use std::{num::NonZeroU32, ops::Range};

pub(super) type PowerSink<'a> = Option<&'a mut dyn FnMut(Range<u64>, BandPower)>;

const CHANNELS: usize = 6;

/// Per-channel mean-square levels of a reduced source window, before display gain.
/// Each side contains broadband power followed by the measured bands in
/// frequency order; slots past the layout's band count stay zero.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct BandPower {
    pub(super) mean: [[f64; CHANNELS]; 2],
    pub(super) frames: NonZeroU32,
    pub(super) bands: usize,
}

impl BandPower {
    /// Broadband plus the most bands any layout measures.
    pub const CHANNELS: usize = CHANNELS;

    /// Bands measured after the broadband slot.
    #[must_use]
    pub const fn bands(self) -> usize {
        self.bands
    }

    #[must_use]
    pub const fn mean_square(self) -> [[f64; Self::CHANNELS]; 2] {
        self.mean
    }

    #[must_use]
    pub const fn frames(self) -> NonZeroU32 {
        self.frames
    }
}
