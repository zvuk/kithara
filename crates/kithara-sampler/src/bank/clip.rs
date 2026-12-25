use std::{fmt, num::NonZeroU32, ops::Range};

use kithara_platform::sync::Arc;
use kithara_signal::{PlanarBuffer, SignalError};

/// Validated immutable PCM shared across slices without copying samples.
#[derive(Clone, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct Clip {
    #[field(get, deref = false)]
    pcm: Arc<PlanarBuffer>,
}

impl Clip {
    /// Admits shared PCM without copying samples.
    ///
    /// # Errors
    /// Returns [`AdmitError`] when the buffer is empty, overflows addressing, or is nonfinite.
    pub fn try_new(pcm: Arc<PlanarBuffer>) -> Result<Self, AdmitError> {
        pcm.spec().sample_count(pcm.frames())?;
        if pcm.frames().get() == 0 {
            return Err(AdmitError::Empty);
        }
        pcm.view()
            .channels()
            .enumerate()
            .find_map(|(channel, plane)| {
                plane
                    .iter()
                    .position(|sample| !sample.is_finite())
                    .map(|frame| AdmitError::NonFinite { channel, frame })
            })
            .map_or(Ok(Self { pcm }), Err)
    }

    /// Binds `region` as one playable slice of this clip without copying PCM.
    ///
    /// # Errors
    /// Returns [`SliceError`] when `region` is empty or exceeds the clip.
    pub fn slice(&self, region: Range<usize>) -> Result<Slice, SliceError> {
        let frames = self.pcm.frames().get();
        if region.start >= region.end || region.end > frames {
            return Err(SliceError {
                start: region.start,
                end: region.end,
                frames,
            });
        }
        Ok(Slice {
            clip: self.clone(),
            region,
        })
    }
}

impl fmt::Debug for Clip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clip")
            .field("spec", &self.pcm.spec())
            .field("frames", &self.pcm.frames().get())
            .finish_non_exhaustive()
    }
}

/// One frame region of a [`Clip`], playable like a separate sample.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct Slice {
    #[field(get)]
    clip: Clip,
    region: Range<usize>,
}

impl Slice {
    /// Clip frame range bound to this slice.
    #[must_use]
    pub fn region(&self) -> Range<usize> {
        self.region.clone()
    }

    pub(crate) fn channels(&self) -> usize {
        usize::from(self.clip.pcm.spec().channels())
    }

    pub(crate) fn frames(&self) -> usize {
        self.region.len()
    }

    pub(crate) fn plane(&self, channel: usize) -> &[f32] {
        self.clip
            .pcm
            .channel(channel)
            .ok()
            .and_then(|p| p.get(self.region.clone()))
            .unwrap_or_default()
    }

    pub(crate) fn sample_rate(&self) -> NonZeroU32 {
        self.clip.pcm.spec().sample_rate
    }
}

/// Why prepared PCM failed admission.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AdmitError {
    #[error("PCM must contain at least one frame")]
    Empty,
    #[error("sample {frame} of channel {channel} is not finite")]
    NonFinite { channel: usize, frame: usize },
    #[error(transparent)]
    Signal(#[from] SignalError),
}

/// A slice region that is empty or exceeds its clip length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, fieldwork::Fieldwork, thiserror::Error)]
#[fieldwork(get)]
#[error("region {start}..{end} is empty or exceeds {frames} clip frames")]
#[non_exhaustive]
pub struct SliceError {
    #[field(copy)]
    start: usize,
    #[field(copy)]
    end: usize,
    #[field(copy)]
    frames: usize,
}
