use std::{num::NonZeroUsize, ops::Range};

use kithara_audio::{
    AudioControl, AudioRead, AudioReadError, AudioSession, ReadOutcome, SeekOutcome,
};
use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_platform::{CancelToken, sync::Arc, thread, time::Duration};
use kithara_signal::{AudioSpec, FrameCount, PlanarBuffer, SampleCount, SignalError, SourceSpan};

use super::{AdmitError, Clip, DfdError, DfdSlice};
use crate::consts;

/// Off-RT load. A frame count requests an exact range. Otherwise read to EOF.
#[derive(Clone, Copy, Debug, PartialEq, Eq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, with)]
#[non_exhaustive]
pub struct Load {
    #[field(get, copy, with)]
    start: Duration,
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
            start: Duration::ZERO,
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
        let target = frame_index(spec, self.start)?;
        check_cancel(&cancel)?;
        let landing = match reader.seek(self.start)? {
            SeekOutcome::Landed { landed_at, .. } => {
                Landing::Skip(preroll(target, frame_index(spec, landed_at)?)?)
            }
            SeekOutcome::Pending { .. } => Landing::Pending(target),
            SeekOutcome::PastEof { duration, .. } => return Err(LoadError::PastEnd { duration }),
        };
        check_reader(&cancel, spec, reader.spec())?;
        Ok(Loader {
            cancel,
            landing,
            scratch,
            limit,
            buffer: PlanarBuffer::new(pools, spec, FrameCount::new(0))?,
            exact: self.frames.is_some(),
        })
    }
}

/// Off-RT request to preload a [`DfdSlice`]'s resident attack and loop heads.
#[derive(Clone, Debug, PartialEq, Eq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
#[non_exhaustive]
pub struct DfdLoad {
    #[field(with)]
    start: Duration,
    head_frames: NonZeroUsize,
    #[field(with, option_set_some)]
    frames: Option<NonZeroUsize>,
    #[field(with, option_set_some)]
    loop_span: Option<Range<usize>>,
}

impl DfdLoad {
    #[must_use]
    pub const fn new(head_frames: NonZeroUsize) -> Self {
        Self {
            head_frames,
            start: Duration::ZERO,
            frames: None,
            loop_span: None,
        }
    }

    /// # Errors
    /// Returns [`LoadError`] for invalid bounds, unknown length, or a head load failure.
    pub fn materialize<R: AudioRead + AudioControl + AudioSession + ?Sized, S: HasPool<f32>>(
        &self,
        reader: &mut R,
        pools: &PoolRegion<S>,
        cancel: &CancelToken,
    ) -> Result<DfdSlice, LoadError> {
        check_cancel(cancel)?;
        let spec = reader.spec();
        let source_start = frame_index(spec, self.start)?;
        let total = if let Some(frames) = self.frames {
            frames
        } else {
            let duration = reader.duration().ok_or(LoadError::UnknownDuration)?;
            frame_index(spec, duration)?
                .checked_sub(source_start)
                .and_then(NonZeroUsize::new)
                .ok_or(LoadError::PastEnd { duration })?
        };
        let mut read = |start, frames| -> Result<Clip, LoadError> {
            let len = self.head_frames.min(frames);
            let request = Load::new(len).with_start(start).with_frames(len);
            let mut loader = request.open(reader, pools, cancel.clone())?;
            loop {
                match loader.step(reader)? {
                    Progress::Ready(clip) => return Ok(clip),
                    Progress::Pending(next) => {
                        thread::yield_now();
                        loader = next;
                    }
                }
            }
        };
        let attack = read(self.start, total)?;
        let loop_head = if let Some(span) = &self.loop_span {
            let len = NonZeroUsize::new(span.len())
                .filter(|_| span.end <= total.get())
                .ok_or_else(|| DfdError::LoopBounds {
                    loop_start: span.start,
                    total_frames: total.get(),
                })?;
            let frame = source_start
                .checked_add(span.start)
                .ok_or(DfdError::SourceOverflow)?;
            let time =
                spec.duration_for(u64::try_from(frame).map_err(|_| DfdError::SourceOverflow)?)?;
            Some((span.start, read(time, len)?))
        } else {
            None
        };
        Ok(DfdSlice::try_new(
            attack,
            source_start,
            total.get(),
            loop_head,
        )?)
    }
}

enum Landing {
    Pending(usize),
    Skip(usize),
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

    fn append(&mut self, skip: usize, frames: usize, channels: usize) -> Result<(), SignalError> {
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

    fn landing_skip(
        &self,
        spec: AudioSpec,
        end: Duration,
        span: Option<SourceSpan>,
        frames: usize,
    ) -> Result<usize, LoadError> {
        match self.landing {
            Landing::Skip(skip) => Ok(skip),
            Landing::Pending(target) => {
                let start = match span {
                    Some(span) => {
                        frame_index(spec, span.position_at(0).ok_or(LoadError::Landing)?)?
                    }
                    None => frame_index(spec, end)?
                        .checked_sub(frames)
                        .ok_or(LoadError::Landing)?,
                };
                preroll(target, start)
            }
        }
    }

    /// Reads until the clip completes or the reader needs more input.
    /// # Errors
    /// Returns [`LoadError`] for cancellation, invalid PCM, reader failure, or budget exhaustion.
    pub fn step<R: AudioRead + ?Sized>(mut self, reader: &mut R) -> Result<Progress, LoadError> {
        let spec = self.buffer.spec();
        let channels = usize::from(spec.channels());
        loop {
            check_reader(&self.cancel, spec, reader.spec())?;
            let remaining = self.limit - self.buffer.frames().get();
            if remaining == 0 && self.exact {
                break;
            }
            let capacity = self.scratch.len().min(remaining.max(1) * channels);
            let outcome = reader.read(&mut self.scratch[..capacity])?;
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
            let skip = self.landing_skip(spec, end, span, frames)?;
            let discard = skip.min(frames);
            self.landing = Landing::Skip(skip - discard);
            if frames > discard {
                self.append(discard, frames, channels)?;
            }
        }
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
    #[error("reader format changed during loading")]
    FormatChanged,
    #[error("load was cancelled")]
    Cancelled,
}

fn check_cancel(cancel: &CancelToken) -> Result<(), LoadError> {
    (!cancel.is_cancelled())
        .then_some(())
        .ok_or(LoadError::Cancelled)
}

fn check_reader(cancel: &CancelToken, spec: AudioSpec, actual: AudioSpec) -> Result<(), LoadError> {
    check_cancel(cancel)?;
    (actual == spec)
        .then_some(())
        .ok_or(LoadError::FormatChanged)
}

fn preroll(target: usize, landed: usize) -> Result<usize, LoadError> {
    target.checked_sub(landed).ok_or(LoadError::Landing)
}

fn frame_index(spec: AudioSpec, time: Duration) -> Result<usize, SignalError> {
    usize::try_from(spec.frame_at(time)?).map_err(|_| SignalError::FrameCountOverflow {
        duration_nanos: time.as_nanos(),
        sample_rate: spec.sample_rate.get(),
    })
}
