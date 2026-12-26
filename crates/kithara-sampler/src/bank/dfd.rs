use kithara_platform::time::Duration;
use kithara_signal::AudioSpec;

use super::{Clip, Slice};

/// Direct-from-disk sample entry with a resident attack head and optional loop-start head.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct DfdSlice {
    attack_head: Slice,
    loop_head: Option<(usize, Slice)>,
    #[field(copy)]
    source_start: usize,
    #[field(copy)]
    total_frames: usize,
    /// Raw time of media zero, if known. Prepared PCM defaults to zero.
    #[field(get, copy, with)]
    media_origin: Option<Duration>,
}

impl DfdSlice {
    /// # Errors
    /// Returns [`DfdError`] for an invalid source range or incompatible heads.
    pub fn try_new(
        attack_head: Clip,
        source_start: usize,
        total_frames: usize,
        loop_head: Option<(usize, Clip)>,
    ) -> Result<Self, DfdError> {
        Self::try_bind(
            attack_head.into(),
            source_start,
            total_frames,
            loop_head.map(|(at, clip)| (at, clip.into())),
        )
    }

    pub(super) fn try_bind(
        attack_head: Slice,
        source_start: usize,
        total_frames: usize,
        loop_head: Option<(usize, Slice)>,
    ) -> Result<Self, DfdError> {
        let frames_ok =
            source_start.checked_add(total_frames).is_some() && i64::try_from(total_frames).is_ok();
        frames_ok.then_some(()).ok_or(DfdError::SourceOverflow)?;
        let head_frames = attack_head.region().len();
        if total_frames < head_frames {
            return Err(DfdError::TotalFrames {
                total_frames,
                head_frames,
            });
        }
        if let Some((loop_start, ref clip)) = loop_head {
            if clip.clip().pcm().spec() != attack_head.clip().pcm().spec() {
                return Err(DfdError::LoopSpecMismatch);
            }
            if clip.region().len() > total_frames.saturating_sub(loop_start) {
                return Err(DfdError::LoopBounds {
                    loop_start,
                    total_frames,
                });
            }
        }
        Ok(Self {
            attack_head,
            loop_head,
            source_start,
            total_frames,
            media_origin: Some(Duration::ZERO),
        })
    }

    /// Whether the resident attack head already covers every slice frame.
    #[must_use]
    pub fn is_fully_resident(&self) -> bool {
        self.head_frames() >= self.total_frames
    }

    delegate::delegate! {
        to self.attack_head {
            #[call(frames)]
            pub(crate) fn head_frames(&self) -> usize;
            pub(crate) fn spec(&self) -> AudioSpec;
            pub(crate) fn channels(&self) -> usize;
        }
    }

    #[cfg(feature = "dfd")]
    pub(crate) fn tail_offset(&self, info: &kithara_signal::AudioChunkInfo) -> Option<usize> {
        if info.spec != self.spec() || info.media_origin != self.media_origin {
            return None;
        }
        usize::try_from(info.frame_offset).ok()
    }

    pub(crate) fn resident_sample(&self, channel: usize, frame: usize) -> Option<f32> {
        let (offset, clip) = if frame < self.head_frames() {
            (frame, &self.attack_head)
        } else {
            let (start, clip) = self.loop_head.as_ref()?;
            (frame.checked_sub(*start)?, clip)
        };
        let plane = clip.plane(channel % self.channels());
        plane.get(offset).copied()
    }
}

/// Why a [`DfdSlice`] failed validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DfdError {
    #[error("DFD frame range exceeds the signed address space")]
    SourceOverflow,
    #[error("total frames ({total_frames}) must be at least attack head ({head_frames})")]
    TotalFrames {
        total_frames: usize,
        head_frames: usize,
    },
    #[error("loop head AudioSpec must match the attack head")]
    LoopSpecMismatch,
    #[error("loop head at {loop_start} exceeds {total_frames} slice frames")]
    LoopBounds {
        loop_start: usize,
        total_frames: usize,
    },
}
