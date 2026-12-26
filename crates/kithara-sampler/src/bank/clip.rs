use std::{fmt, ops::Range};

use kithara_platform::{sync::Arc, time::Duration};
use kithara_signal::{AudioSpec, PlanarBuffer, SignalError};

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
        let invalid = pcm
            .view()
            .channels()
            .enumerate()
            .find_map(|(channel, plane)| {
                plane
                    .iter()
                    .position(|sample| !sample.is_finite())
                    .map(|frame| AdmitError::NonFinite { channel, frame })
            });
        invalid.map_or(Ok(Self { pcm }), Err)
    }

    /// Binds `region` as one playable slice of this clip without copying PCM.
    ///
    /// # Errors
    /// Returns [`SliceError`] when `region` is empty or exceeds the clip.
    pub fn slice(&self, region: Range<usize>) -> Result<Slice, SliceError> {
        let frames = self.pcm.frames().get();
        if region.start >= region.end || region.end > frames {
            return Err(SliceError {
                frames,
                start: region.start,
                end: region.end,
            });
        }
        Ok(Slice {
            region,
            clip: self.clone(),
        })
    }

    /// Slice covering every clip frame.
    #[must_use]
    pub fn full(&self) -> Slice {
        self.clone().into()
    }

    delegate::delegate! {
        to self.pcm {
            /// Number of PCM frames.
            #[must_use]
            #[expr($.get())]
            pub fn frames(&self) -> usize;
            /// PCM format and channel layout.
            #[must_use]
            pub fn spec(&self) -> AudioSpec;
        }
    }

    /// Duration of all frames on the clip sample grid.
    ///
    /// # Errors
    /// Returns [`SignalError`] when the frame count or duration is not representable.
    pub fn duration(&self) -> Result<Duration, SignalError> {
        let spec = self.spec();
        spec.duration_for(u64::try_from(self.frames()).map_err(|_| {
            SignalError::DurationOverflow {
                frames: u64::MAX,
                sample_rate: spec.sample_rate.get(),
            }
        })?)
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

impl From<Clip> for Slice {
    fn from(clip: Clip) -> Self {
        Self {
            region: 0..clip.pcm.frames().get(),
            clip,
        }
    }
}

impl Slice {
    delegate::delegate! {
        to self.region {
            /// Clip frame range bound to this slice.
            #[must_use]
            #[call(clone)]
            pub fn region(&self) -> Range<usize>;
            /// Number of frames in this slice.
            #[must_use]
            #[call(len)]
            pub fn frames(&self) -> usize;
        }
        to self.clip {
            /// PCM format and channel layout.
            #[must_use]
            pub fn spec(&self) -> AudioSpec;
        }
    }

    pub(crate) fn channels(&self) -> usize {
        usize::from(self.clip.pcm.spec().channels())
    }

    pub(crate) fn plane(&self, channel: usize) -> &[f32] {
        let plane = self
            .clip
            .pcm
            .channel(channel)
            .expect("invariant: mapped clip channel");
        &plane[self.region.clone()]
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
#[fieldwork(get, copy)]
#[error("region {start}..{end} is empty or exceeds {frames} clip frames")]
#[non_exhaustive]
pub struct SliceError {
    end: usize,
    frames: usize,
    start: usize,
}
