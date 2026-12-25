use std::num::NonZeroU32;

use super::Clip;

/// Direct-from-disk sample entry with a resident attack head and optional loop-start head.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct DfdSlice {
    #[field(get)]
    attack_head: Clip,
    #[field(get)]
    loop_head: Option<(usize, Clip)>,
    #[field(get, copy)]
    source_start: usize,
    #[field(get, copy)]
    total_frames: usize,
}

impl DfdSlice {
    /// Builds a DFD entry from a preloaded resident `attack_head`.
    ///
    /// # Errors
    /// Returns [`DfdError`] when `total_frames` or `loop_head` is invalid.
    pub fn try_new(
        attack_head: Clip,
        source_start: usize,
        total_frames: usize,
        loop_head: Option<(usize, Clip)>,
    ) -> Result<Self, DfdError> {
        let head_frames = attack_head.pcm().frames().get();
        if total_frames < head_frames {
            return Err(DfdError::TotalFrames {
                total_frames,
                head_frames,
            });
        }
        if let Some((loop_start, ref clip)) = loop_head {
            if clip.pcm().spec() != attack_head.pcm().spec() {
                return Err(DfdError::LoopSpecMismatch);
            }
            loop_start
                .checked_add(clip.pcm().frames().get())
                .filter(|&end| end <= total_frames)
                .ok_or(DfdError::LoopBounds {
                    loop_start,
                    total_frames,
                })?;
        }
        Ok(Self {
            attack_head,
            loop_head,
            source_start,
            total_frames,
        })
    }

    /// Whether the resident attack head already covers every slice frame.
    #[must_use]
    pub fn is_fully_resident(&self) -> bool {
        self.head_frames() >= self.total_frames
    }

    pub(crate) fn head_frames(&self) -> usize {
        self.attack_head.pcm().frames().get()
    }

    pub(crate) fn channels(&self) -> usize {
        usize::from(self.attack_head.pcm().spec().channels())
    }

    pub(crate) fn sample_rate(&self) -> NonZeroU32 {
        self.attack_head.pcm().spec().sample_rate
    }

    pub(crate) fn resident_sample(&self, channel: usize, frame: usize) -> Option<f32> {
        let ch = channel % self.channels();
        if frame < self.head_frames() {
            return self.attack_head.pcm().channel(ch).ok()?.get(frame).copied();
        }
        let (loop_start, clip) = self.loop_head.as_ref()?;
        let offset = frame.checked_sub(*loop_start)?;
        (offset < clip.pcm().frames().get())
            .then(|| clip.pcm().channel(ch).ok()?.get(offset).copied())
            .flatten()
    }
}

/// Why a [`DfdSlice`] failed validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DfdError {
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
