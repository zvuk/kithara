use kithara_signal::AudioSpec;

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
    pub(crate) fn spec(&self) -> AudioSpec {
        match self {
            Self::Resident(slice) => slice.clip().pcm().spec(),
            Self::Dfd(dfd) => dfd.attack_head().pcm().spec(),
        }
    }

    pub(crate) fn frames(&self) -> usize {
        match self {
            Self::Resident(slice) => slice.region().len(),
            Self::Dfd(dfd) => dfd.total_frames(),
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
