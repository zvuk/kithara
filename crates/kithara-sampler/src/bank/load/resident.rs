use std::num::NonZeroUsize;

use kithara_audio::{AudioControl, AudioRead, AudioReadError, ReadOutcome, SeekOutcome};
use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_signal::{AudioSpec, FrameCount, PlanarBuffer, SampleCount, SignalError, SourceSpan};

use crate::{AdmitError, Clip, DfdError, consts};

/// Off-RT load. A frame count requests an exact range. Otherwise read to EOF.
#[derive(Clone, Copy, Debug, PartialEq, Eq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, with)]
#[non_exhaustive]
pub struct Load {
    #[field(get, copy, with, option_set_some)]
    start: Option<Duration>,
    #[field(get, copy)]
    budget: NonZeroUsize,
    #[field(get, copy, with, option_set_some)]
    frames: Option<NonZeroUsize>,
}

impl Load {
    #[must_use]
    pub const fn new(budget: NonZeroUsize) -> Self {
        Self {
            budget,
            start: None,
            frames: None,
        }
    }

    /// # Errors
    /// Returns [`LoadError`] when `frames` exceeds `budget`, arithmetic overflows, or seek fails.
    pub fn open<R: AudioRead + AudioControl + ?Sized, S: HasPool<f32>>(
        self,
        reader: &mut R,
        pools: &PoolRegion<S>,
        cancel: CancelToken,
    ) -> Result<Loader, LoadError> {
        check_cancel(&cancel)?;
        let budget = self.budget.get();
        let limit = self.frames.unwrap_or(self.budget).get();
        if limit > budget {
            return Err(LoadError::Budget { budget });
        }
        let spec = reader.spec();
        let samples = spec.sample_count(FrameCount::new(limit))?.get();
        let required_samples =
            samples.min(consts::LOAD_CHUNK_FRAMES * usize::from(spec.channels()));
        let scratch = pools
            .get_with_len::<f32>(required_samples)
            .map_err(|_| SignalError::PoolCapacity { required_samples })?;
        let target = self
            .start
            .map(|start| frame_index(spec, start))
            .transpose()?;
        check_cancel(&cancel)?;
        if let SeekOutcome::PastEof { duration, .. } =
            reader.seek(self.start.unwrap_or_default())?
        {
            return Err(LoadError::PastEnd { duration });
        }
        check_reader(&cancel, spec, reader.spec())?;
        Ok(Loader {
            cancel,
            scratch,
            limit,
            landing: Landing::First(target),
            buffer: PlanarBuffer::new(pools, spec, FrameCount::new(0))?,
            exact: self.frames.is_some(),
        })
    }
}

// The decoder can trim preroll before it returns the first PCM block.
enum Landing {
    First(Option<usize>),
    Next { expected: usize, skip: usize },
}

/// A clip load in progress.
#[non_exhaustive]
pub struct Loader {
    cancel: CancelToken,
    landing: Landing,
    buffer: PlanarBuffer,
    scratch: SampleBuffer,
    exact: bool,
    limit: usize,
}

impl Loader {
    fn admit_frames(
        &self,
        spec: AudioSpec,
        count: usize,
        capacity: usize,
        remaining: usize,
    ) -> Result<usize, LoadError> {
        let frames = spec.frame_count(SampleCount::new(count))?.get();
        if count > capacity {
            return Err(SignalError::Capacity {
                required_samples: count,
                available_samples: capacity,
            }
            .into());
        }
        if remaining == 0 {
            return Err(LoadError::Budget { budget: self.limit });
        }
        Ok(frames)
    }

    fn append(
        &mut self,
        frames: usize,
        end: Duration,
        span: Option<SourceSpan>,
    ) -> Result<(), LoadError> {
        let spec = self.buffer.spec();
        let skip = self.block_discard(spec, end, span, frames)?;
        if skip == frames {
            return Ok(());
        }
        let channels = usize::from(spec.channels());
        let range = self.buffer.extend_frames(FrameCount::new(frames - skip))?;
        let src = &self.scratch[skip * channels..frames * channels];
        for ch in 0..channels {
            let dst = &mut self.buffer.channel_mut(ch)?[range.clone()];
            for (sample, frame) in dst.iter_mut().zip(src.chunks_exact(channels)) {
                *sample = frame[ch];
            }
        }
        Ok(())
    }

    fn block_discard(
        &mut self,
        spec: AudioSpec,
        end: Duration,
        span: Option<SourceSpan>,
        frames: usize,
    ) -> Result<usize, LoadError> {
        let start = block_start(spec, end, span, frames)?;
        let skip = match self.landing {
            Landing::First(target) => target
                .unwrap_or(start)
                .checked_sub(start)
                .ok_or(LoadError::Landing)?,
            Landing::Next { expected, skip } => {
                if start != expected {
                    return Err(LoadError::Discontinuity {
                        expected,
                        actual: start,
                    });
                }
                skip
            }
        };
        let expected = start.checked_add(frames).ok_or(DfdError::SourceOverflow)?;
        let discard = skip.min(frames);
        self.landing = Landing::Next {
            expected,
            skip: skip - discard,
        };
        Ok(discard)
    }

    /// Reads until the clip completes or the reader needs more input.
    /// # Errors
    /// Returns [`LoadError`] for cancellation, invalid PCM, reader failure, or budget exhaustion.
    pub fn step<R: AudioRead + ?Sized>(self, reader: &mut R) -> Result<Progress, LoadError> {
        self.step_with(reader, |source, samples| {
            source.read(samples).map_err(LoadError::from)
        })
    }

    pub(super) fn step_with<R: AudioRead + ?Sized>(
        mut self,
        reader: &mut R,
        mut read: impl FnMut(&mut R, &mut [f32]) -> Result<ReadOutcome, LoadError>,
    ) -> Result<Progress, LoadError> {
        let spec = self.buffer.spec();
        let channels = usize::from(spec.channels());
        loop {
            check_reader(&self.cancel, spec, reader.spec())?;
            let remaining = self.limit - self.buffer.frames().get();
            if remaining == 0 && self.exact {
                break;
            }
            let capacity = self.scratch.len().min(remaining.max(1) * channels);
            let outcome = read(reader, &mut self.scratch[..capacity])?;
            check_reader(&self.cancel, spec, reader.spec())?;
            let (count, end, span) = match outcome {
                ReadOutcome::Pending { .. } => return Ok(Progress::Pending(self)),
                ReadOutcome::Eof { position } if self.exact => {
                    return Err(LoadError::PastEnd { duration: position });
                }
                ReadOutcome::Eof { .. } => break,
                ReadOutcome::Frames {
                    count,
                    position,
                    source_span,
                } => (count.get(), position, source_span),
            };
            let frames = self.admit_frames(spec, count, capacity, remaining)?;
            self.append(frames, end, span)?;
        }
        self.finish()
    }

    fn finish(mut self) -> Result<Progress, LoadError> {
        self.buffer.shrink_to_fit();
        let clip = Clip::try_new(Arc::new(self.buffer))?;
        check_cancel(&self.cancel)?;
        Ok(Progress::Ready(clip))
    }
}

/// Result of one [`Loader::step`] call.
#[non_exhaustive]
pub enum Progress {
    Pending(Loader),
    Ready(Clip),
}

/// Why an off-RT resident or DFD load failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LoadError {
    #[error(transparent)]
    Read(#[from] AudioReadError),
    #[error(transparent)]
    Signal(#[from] SignalError),
    #[error(transparent)]
    Admit(#[from] AdmitError),
    #[error(transparent)]
    Dfd(#[from] DfdError),
    #[error("stream exceeds the {budget}-frame resident budget")]
    Budget { budget: usize },
    #[error("requested range exceeds stream end {duration:?}")]
    PastEnd { duration: Duration },
    #[error("DFD load requires either explicit frames or a known stream duration")]
    UnknownDuration,
    #[error("seek landing is invalid or past the requested frame")]
    Landing,
    #[error("expected source frame {expected}, got {actual}")]
    Discontinuity { expected: usize, actual: usize },
    #[error("loop span of {frames} frames exceeds the {head_frames}-frame DFD head")]
    LoopHead { frames: usize, head_frames: usize },
    #[error("reader format changed during loading")]
    FormatChanged,
    #[error("media origin changed from {expected:?} to {actual:?} during DFD loading")]
    OriginChanged {
        expected: Option<Duration>,
        actual: Option<Duration>,
    },
    #[error("DFD loader already completed or failed")]
    Finished,
    #[error("load was cancelled")]
    Cancelled,
}

pub(super) fn check_cancel(cancel: &CancelToken) -> Result<(), LoadError> {
    (!cancel.is_cancelled())
        .then_some(())
        .ok_or(LoadError::Cancelled)
}

pub(super) fn check_reader(
    cancel: &CancelToken,
    spec: AudioSpec,
    actual: AudioSpec,
) -> Result<(), LoadError> {
    check_cancel(cancel)?;
    (actual == spec)
        .then_some(())
        .ok_or(LoadError::FormatChanged)
}

pub(super) fn block_start(
    spec: AudioSpec,
    end: Duration,
    span: Option<SourceSpan>,
    frames: usize,
) -> Result<usize, LoadError> {
    match span {
        Some(span) => Ok(frame_index(
            spec,
            span.position_at(0).ok_or(LoadError::Landing)?,
        )?),
        None => frame_index(spec, end)?
            .checked_sub(frames)
            .ok_or(LoadError::Landing),
    }
}

pub(super) fn frame_index(spec: AudioSpec, time: Duration) -> Result<usize, SignalError> {
    usize::try_from(spec.frame_at(time)?).map_err(|_| SignalError::FrameCountOverflow {
        duration_nanos: time.as_nanos(),
        sample_rate: spec.sample_rate.get(),
    })
}
