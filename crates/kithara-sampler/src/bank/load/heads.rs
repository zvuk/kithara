use std::{num::NonZeroUsize, ops::Range};

use kithara_audio::{AudioControl, AudioRead, AudioSession};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::{CancelToken, time::Duration};
use kithara_signal::AudioSpec;

use super::{
    DfdClip, DfdLoader, LoadError,
    resident::{check_cancel, frame_index},
};
use crate::{Clip, DfdError, DfdSlice};

/// Off-RT request to preload a [`DfdClip`]'s resident attack and loop heads.
/// Start is an absolute PCM timestamp. It defaults to the first visible frame.
#[derive(Clone, Debug, PartialEq, Eq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
#[non_exhaustive]
pub struct DfdLoad {
    #[field(with, option_set_some)]
    start: Option<Duration>,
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
            start: None,
            frames: None,
            loop_span: None,
        }
    }

    /// Opens one nonblocking DFD head load.
    ///
    /// # Errors
    /// Returns [`LoadError`] for invalid bounds, unknown length, or a head open failure.
    pub fn open<'reader, R: AudioRead + AudioControl + AudioSession + ?Sized, S: HasPool<f32>>(
        &self,
        reader: &'reader mut R,
        pools: &PoolRegion<S>,
        cancel: &CancelToken,
    ) -> Result<DfdLoader<'reader, R, S>, LoadError> {
        let budget = self.head_frames.saturating_add(self.head_frames.get());
        Self::open_many(std::slice::from_ref(self), budget, reader, pools, cancel)
    }

    /// Opens slots in request order from one reader. Overlapping heads share PCM.
    /// The budget counts distinct resident source frames across all slots.
    ///
    /// # Errors
    /// Returns [`LoadError`] on invalid ranges, budget overflow, cancellation, or open failure.
    pub fn open_many<
        'reader,
        R: AudioRead + AudioControl + AudioSession + ?Sized,
        S: HasPool<f32>,
    >(
        requests: &[Self],
        budget: NonZeroUsize,
        reader: &'reader mut R,
        pools: &PoolRegion<S>,
        cancel: &CancelToken,
    ) -> Result<DfdLoader<'reader, R, S>, LoadError> {
        check_cancel(cancel)?;
        let duration = reader.duration();
        if duration.is_none() && requests.iter().any(|request| request.frames.is_none()) {
            return Err(LoadError::UnknownDuration);
        }
        let origin = reader.visible_origin();
        DfdLoader::start(
            requests,
            budget,
            origin,
            duration,
            reader,
            pools.clone(),
            cancel.clone(),
        )
    }

    pub(super) const fn explicit(&self) -> bool {
        self.start.is_some() && self.frames.is_some()
    }

    pub(super) fn layout(
        requests: &[Self],
        budget: NonZeroUsize,
        spec: AudioSpec,
        origin: Duration,
        duration: Option<Duration>,
        cancel: &CancelToken,
    ) -> Result<Layout, LoadError> {
        let stream_end = duration
            .map(|duration| origin.checked_add(duration).ok_or(DfdError::SourceOverflow))
            .transpose()?;
        let mut plans: Vec<Plan> = Vec::with_capacity(requests.len());
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for request in requests {
            check_cancel(cancel)?;
            let plan = request.plan(spec, origin, stream_end)?;
            ranges.push(plan.attack.clone());
            ranges.extend(plan.loop_head.clone());
            plans.push(plan);
        }
        let ranges = merge(ranges, budget.get())?;
        Ok(Layout { plans, ranges })
    }

    /// Loads one clip off-RT and waits for reader progress.
    ///
    /// # Errors
    /// Returns [`LoadError`] for invalid bounds, unknown length, cancellation, or a head load failure.
    pub async fn load<R: AudioRead + AudioControl + AudioSession + ?Sized, S: HasPool<f32>>(
        &self,
        reader: &mut R,
        pools: &PoolRegion<S>,
        cancel: &CancelToken,
    ) -> Result<DfdClip, LoadError> {
        self.open(reader, pools, cancel)?.finish().await
    }

    fn plan(
        &self,
        spec: AudioSpec,
        origin: Duration,
        stream_end: Option<Duration>,
    ) -> Result<Plan, LoadError> {
        let start = frame_index(spec, self.start.unwrap_or(origin))?;
        if start < frame_index(spec, origin)? {
            return Err(LoadError::Landing);
        }
        let frames = self.slice_frames(spec, start, stream_end)?;
        let attack = start..start + self.head_frames.get().min(frames);
        let loop_head = self.loop_head(start, frames)?;
        Ok(Plan {
            attack,
            loop_head,
            frames,
        })
    }

    fn slice_frames(
        &self,
        spec: AudioSpec,
        start: usize,
        stream_end: Option<Duration>,
    ) -> Result<usize, LoadError> {
        let frames = if let Some(frames) = self.frames {
            frames.get()
        } else {
            let duration = stream_end.ok_or(LoadError::UnknownDuration)?;
            frame_index(spec, duration)?
                .checked_sub(start)
                .filter(|&n| n != 0)
                .ok_or(LoadError::PastEnd { duration })?
        };
        let end = start.checked_add(frames).ok_or(DfdError::SourceOverflow)?;
        if let Some(duration) = stream_end
            && end > frame_index(spec, duration)?
        {
            return Err(LoadError::PastEnd { duration });
        }
        i64::try_from(frames).map_err(|_| DfdError::SourceOverflow)?;
        Ok(frames)
    }

    fn loop_head(&self, start: usize, frames: usize) -> Result<Option<Range<usize>>, LoadError> {
        let Some(span) = &self.loop_span else {
            return Ok(None);
        };
        if span.is_empty() || span.end > frames {
            return Err(DfdError::LoopBounds {
                loop_start: span.start,
                total_frames: frames,
            }
            .into());
        }
        if span.len() > self.head_frames.get() {
            return Err(LoadError::LoopHead {
                frames: span.len(),
                head_frames: self.head_frames.get(),
            });
        }
        Ok(Some(start + span.start..start + span.end))
    }
}

#[derive(Default)]
pub(super) struct Layout {
    pub(super) plans: Vec<Plan>,
    pub(super) ranges: Vec<Range<usize>>,
}

impl Layout {
    // A visible duration alone gives only a lower bound for the raw endpoint.
    pub(super) fn endpoint_probe(
        &self,
        spec: AudioSpec,
        duration: Option<Duration>,
    ) -> Result<Option<usize>, LoadError> {
        let Some(duration) = duration else {
            return Ok(None);
        };
        let bound = frame_index(spec, duration)?;
        let end = self
            .plans
            .iter()
            .map(|plan| plan.attack.start + plan.frames)
            .max();
        Ok(end
            .filter(|&end| end > bound && self.ranges.last().is_some_and(|range| range.end < end))
            .map(|end| end - 1))
    }
}

pub(crate) struct Plan {
    attack: Range<usize>,
    loop_head: Option<Range<usize>>,
    frames: usize,
}

impl Plan {
    pub(crate) fn bind(self, clips: &[(usize, Clip)]) -> Result<DfdSlice, LoadError> {
        let view = |range: Range<usize>| {
            let end = clips.partition_point(|(start, _)| *start <= range.start);
            let (base, clip) = &clips[end - 1];
            clip.slice(range.start - *base..range.end - *base)
                .expect("invariant: each head lies in one merged clip")
        };
        let start = self.attack.start;
        let attack = view(self.attack);
        let loop_head = self.loop_head.map(|span| (span.start - start, view(span)));
        Ok(DfdSlice::try_bind(attack, start, self.frames, loop_head)?)
    }
}

fn merge(mut ranges: Vec<Range<usize>>, budget: usize) -> Result<Vec<Range<usize>>, LoadError> {
    ranges.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    if merged.iter().map(ExactSizeIterator::len).sum::<usize>() > budget {
        return Err(LoadError::Budget { budget });
    }
    Ok(merged)
}
