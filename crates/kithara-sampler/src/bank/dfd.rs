use super::Clip;

/// Direct-from-disk sample entry with a resident attack head and optional loop-start head.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct DfdSlice {
    attack_head: Clip,
    loop_head: Option<(usize, Clip)>,
    #[field(copy)]
    source_start: usize,
    #[field(copy)]
    total_frames: usize,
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
        source_start
            .checked_add(total_frames)
            .ok_or(DfdError::SourceOverflow)?;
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
            if clip.pcm().frames().get() > total_frames.saturating_sub(loop_start) {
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

    pub(crate) fn resident_sample(&self, channel: usize, frame: usize) -> Option<f32> {
        let (offset, clip) = if frame < self.head_frames() {
            (frame, &self.attack_head)
        } else {
            let (start, clip) = self.loop_head.as_ref()?;
            (frame.checked_sub(*start)?, clip)
        };
        clip.pcm()
            .channel(channel % self.channels())
            .ok()?
            .get(offset)
            .copied()
    }
}

/// Why a [`DfdSlice`] failed validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DfdError {
    #[error("DFD source endpoint exceeds the frame address space")]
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
