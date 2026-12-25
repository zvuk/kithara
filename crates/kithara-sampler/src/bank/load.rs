use std::{num::NonZeroUsize, ops::Range};

use kithara_audio::{
    AudioControl, AudioRead, AudioReadError, AudioSession, ReadOutcome, SeekOutcome,
};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_signal::{AudioSpec, FrameCount, PlanarBuffer, SignalError};

use super::{AdmitError, Clip, DfdError, DfdSlice};
use crate::consts;

/// Request to materialize one resident clip from an audio reader off-RT.
#[derive(Clone, Copy, Debug, PartialEq, Eq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, with)]
#[non_exhaustive]
pub struct Load {
    #[field(get, copy, with)]
    start: Duration,
    #[field(get, copy, with, option_set_some)]
    frames: Option<NonZeroUsize>,
    #[field(get, copy)]
    budget: NonZeroUsize,
}

impl Load {
    #[must_use]
    pub const fn new(budget: NonZeroUsize) -> Self {
        Self {
            start: Duration::ZERO,
            frames: None,
            budget,
        }
    }

    /// Validates the request, seeks `reader` to `start`, and opens a [`Loader`].
    ///
    /// # Errors
    /// Returns [`LoadError`] when `frames` exceeds `budget`, arithmetic overflows, or seek fails.
    pub fn open<R: AudioRead + AudioControl + ?Sized, S: HasPool<f32>>(
        self,
        reader: &mut R,
        pools: &PoolRegion<S>,
        cancel: CancelToken,
    ) -> Result<Loader, LoadError> {
        let budget = self.budget.get();
        if self.frames.is_some_and(|f| f.get() > budget) {
            return Err(LoadError::Budget { budget });
        }
        let spec = reader.spec();
        let channels = spec.channel_count()?.get();
        let skip = seek_skip(reader, spec, self.start)?;
        let wanted = self.frames.map(NonZeroUsize::get);
        let extra = usize::from(wanted.is_none());
        let ceiling = skip
            .checked_add(wanted.unwrap_or(budget))
            .and_then(|n| n.checked_add(extra))
            .ok_or(SignalError::SampleCountOverflow {
                frames: budget,
                channels,
            })?;
        spec.sample_count(FrameCount::new(ceiling))?;
        let buffer = PlanarBuffer::new(pools, spec, FrameCount::new(0))?;
        let scratch = Vec::new();
        Ok(Loader {
            buffer,
            scratch,
            cancel,
            skip,
            wanted,
            ceiling,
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
    #[field(with, option_set_some)]
    frames: Option<NonZeroUsize>,
    head_frames: NonZeroUsize,
    #[field(with, option_set_some)]
    loop_span: Option<Range<usize>>,
}

impl DfdLoad {
    #[must_use]
    pub const fn new(head_frames: NonZeroUsize) -> Self {
        Self {
            start: Duration::ZERO,
            frames: None,
            head_frames,
            loop_span: None,
        }
    }

    /// Materializes the bounded resident head(s) from `reader` off-RT.
    ///
    /// # Errors
    /// Returns [`LoadError`] on cancellation, reader failure, unknown length, or
    /// invalid loop bounds.
    pub fn materialize<R: AudioRead + AudioControl + AudioSession + ?Sized, S: HasPool<f32>>(
        &self,
        reader: &mut R,
        pools: &PoolRegion<S>,
        cancel: CancelToken,
    ) -> Result<DfdSlice, LoadError> {
        if cancel.is_cancelled() {
            return Err(LoadError::Cancelled);
        }
        let spec = reader.spec();
        let source_start = frame_index(spec, self.start)?;
        let total_frames = match self.frames {
            Some(frames) => frames.get(),
            None => {
                let duration = reader.duration().ok_or(LoadError::UnknownDuration)?;
                spec.frames_for(duration)?
                    .get()
                    .checked_sub(source_start)
                    .filter(|&rem| rem > 0)
                    .ok_or(LoadError::PastEnd { duration })?
            }
        };
        let head_len =
            NonZeroUsize::new(self.head_frames.get().min(total_frames)).ok_or(AdmitError::Empty)?;
        let attack = read_range(reader, pools, cancel.clone(), (self.start, head_len))?;
        let loop_head = if let Some(span) = &self.loop_span {
            if span.start >= span.end || span.end > total_frames {
                let (loop_start, total_frames) = (span.start, total_frames);
                return Err(DfdError::LoopBounds {
                    loop_start,
                    total_frames,
                }
                .into());
            }
            let len = NonZeroUsize::new(self.head_frames.get().min(span.len()))
                .ok_or(AdmitError::Empty)?;
            let frame = u64::try_from(source_start.saturating_add(span.start)).unwrap_or(u64::MAX);
            Some((
                span.start,
                read_range(reader, pools, cancel, (spec.duration_for(frame)?, len))?,
            ))
        } else {
            None
        };
        Ok(DfdSlice::try_new(
            attack,
            source_start,
            total_frames,
            loop_head,
        )?)
    }
}

/// A clip load in progress.
#[non_exhaustive]
pub struct Loader {
    buffer: PlanarBuffer,
    scratch: Vec<f32>,
    cancel: CancelToken,
    skip: usize,
    wanted: Option<usize>,
    ceiling: usize,
}

impl Loader {
    /// Reads frames from `reader` until it pends or the clip completes.
    ///
    /// # Errors
    /// Returns [`LoadError`] on cancellation, budget overflow, reader failure, or nonfinite PCM.
    pub fn step<R: AudioRead + ?Sized>(mut self, reader: &mut R) -> Result<Progress, LoadError> {
        let channels = usize::from(self.buffer.spec().channels());
        loop {
            if self.cancel.is_cancelled() {
                return Err(LoadError::Cancelled);
            }
            let remaining = self.ceiling.saturating_sub(self.buffer.frames().get());
            if remaining == 0 {
                return self.finish();
            }
            self.scratch
                .resize(remaining.min(consts::LOAD_CHUNK_FRAMES) * channels, 0.0);
            match reader.read(&mut self.scratch)? {
                ReadOutcome::Frames { count, .. } => {
                    self.append(count.get() / channels, channels)?;
                }
                ReadOutcome::Pending { .. } => return Ok(Progress::Pending(self)),
                ReadOutcome::Eof { .. } => return self.finish(),
            }
        }
    }

    fn append(&mut self, frames: usize, channels: usize) -> Result<(), LoadError> {
        let range = self.buffer.extend_frames(FrameCount::new(frames))?;
        for ch in 0..channels {
            let src = self.scratch.iter().skip(ch).step_by(channels);
            for (dst, &val) in self.buffer.channel_mut(ch)?[range.clone()]
                .iter_mut()
                .zip(src)
            {
                *dst = val;
            }
        }
        if self.wanted.is_none() && self.buffer.frames().get() >= self.ceiling {
            return Err(LoadError::Budget {
                budget: self.ceiling - self.skip - 1,
            });
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Progress, LoadError> {
        let skip = self.skip.min(self.buffer.frames().get());
        self.buffer.truncate_front(FrameCount::new(skip))?;
        self.buffer.shrink_to_fit();
        Ok(Progress::Ready(Clip::try_new(Arc::new(self.buffer))?))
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
    #[error("start timestamp exceeds stream end {duration:?}")]
    PastEnd { duration: Duration },
    #[error("DFD load requires either explicit frames or a known stream duration")]
    UnknownDuration,
    #[error("load was cancelled")]
    Cancelled,
}

fn seek_skip<R: AudioControl + ?Sized>(
    reader: &mut R,
    spec: AudioSpec,
    start: Duration,
) -> Result<usize, LoadError> {
    if start.is_zero() {
        return Ok(0);
    }
    match reader.seek(start)? {
        SeekOutcome::Landed { target, landed_at } => {
            Ok(frame_index(spec, target)?.saturating_sub(frame_index(spec, landed_at)?))
        }
        SeekOutcome::Pending { .. } => Ok(0),
        SeekOutcome::PastEof { duration, .. } => Err(LoadError::PastEnd { duration }),
    }
}

fn frame_index(spec: AudioSpec, time: Duration) -> Result<usize, SignalError> {
    usize::try_from(spec.frame_at(time)?).map_err(|_| SignalError::SampleCountOverflow {
        frames: usize::MAX,
        channels: usize::from(spec.channels()),
    })
}

fn read_range<R: AudioRead + AudioControl + ?Sized, S: HasPool<f32>>(
    reader: &mut R,
    pools: &PoolRegion<S>,
    cancel: CancelToken,
    (start, len): (Duration, NonZeroUsize),
) -> Result<Clip, LoadError> {
    let mut loader = Load::new(len)
        .with_start(start)
        .with_frames(len)
        .open(reader, pools, cancel)?;
    loop {
        match loader.step(reader)? {
            Progress::Ready(clip) => return Ok(clip),
            Progress::Pending(next) => {
                std::thread::yield_now();
                loader = next;
            }
        }
    }
}
