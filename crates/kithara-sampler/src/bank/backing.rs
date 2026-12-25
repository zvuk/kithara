use std::num::NonZeroU32;

use super::{DfdSlice, Slice};

/// RT-safe backing seam unifying resident slices and DFD head-plus-tail entries.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum SampleBacking {
    /// Resident PCM slice with bidirectional O(1) random access.
    Resident(Slice),
    /// Bounded resident attack head (and optional loop-start head) paired with an
    /// off-RT streamed tail.
    Dfd(DfdSlice),
}

impl SampleBacking {
    pub(crate) fn channels(&self) -> usize {
        match self {
            Self::Resident(slice) => slice.channels(),
            Self::Dfd(dfd) => dfd.channels(),
        }
    }

    pub(crate) fn frames(&self) -> usize {
        match self {
            Self::Resident(slice) => slice.frames(),
            Self::Dfd(dfd) => dfd.total_frames(),
        }
    }

    pub(crate) fn is_unbuffered_dfd(&self) -> bool {
        matches!(self, Self::Dfd(dfd) if !dfd.is_fully_resident())
    }

    pub(crate) fn sample_rate(&self) -> NonZeroU32 {
        match self {
            Self::Resident(slice) => slice.sample_rate(),
            Self::Dfd(dfd) => dfd.sample_rate(),
        }
    }

    pub(crate) fn resident_sample(&self, channel: usize, frame: usize) -> Option<f32> {
        match self {
            Self::Resident(slice) => slice.plane(channel).get(frame).copied(),
            Self::Dfd(dfd) => dfd.resident_sample(channel, frame),
        }
    }
}

impl From<Slice> for SampleBacking {
    fn from(slice: Slice) -> Self {
        Self::Resident(slice)
    }
}

impl From<DfdSlice> for SampleBacking {
    fn from(dfd: DfdSlice) -> Self {
        Self::Dfd(dfd)
    }
}
