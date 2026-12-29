use kithara_platform::sync::Arc;
use kithara_signal::AudioSpec;

use super::{Clip, DfdSlice, Slice};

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
    /// Format of this backing.
    #[must_use]
    pub fn spec(&self) -> AudioSpec {
        match self {
            Self::Resident(slice) => slice.spec(),
            Self::Dfd(dfd) => dfd.spec(),
        }
    }

    /// Frame count of this backing.
    #[must_use]
    pub fn frames(&self) -> usize {
        match self {
            Self::Resident(slice) => slice.frames(),
            Self::Dfd(dfd) => dfd.total_frames(),
        }
    }

    pub(crate) fn same_source(&self, other: &Self) -> bool {
        let same = |a: &Slice, b: &Slice| {
            a.region() == b.region() && Arc::ptr_eq(a.clip().pcm(), b.clip().pcm())
        };
        match (self, other) {
            (Self::Resident(a), Self::Resident(b)) => same(a, b),
            (Self::Dfd(a), Self::Dfd(b)) => {
                a.source_start() == b.source_start()
                    && a.media_origin() == b.media_origin()
                    && a.total_frames() == b.total_frames()
                    && same(a.attack_head(), b.attack_head())
                    && match (a.loop_head(), b.loop_head()) {
                        (Some((x, left)), Some((y, right))) => x == y && same(left, right),
                        (None, None) => true,
                        _ => false,
                    }
            }
            _ => false,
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

impl From<Clip> for SampleBacking {
    fn from(clip: Clip) -> Self {
        Self::Resident(clip.into())
    }
}

impl From<DfdSlice> for SampleBacking {
    fn from(dfd: DfdSlice) -> Self {
        Self::Dfd(dfd)
    }
}
