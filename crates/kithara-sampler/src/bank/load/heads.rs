use std::{num::NonZeroUsize, ops::Range};

use kithara_audio::{AudioControl, AudioRead, AudioSession};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::{CancelToken, thread, time::Duration};
use kithara_signal::AudioSpec;

use super::{Load, LoadError, Progress, check_cancel, check_reader, frame_index};
use crate::{Clip, DfdError, DfdSlice};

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

    /// Loads one slice off the audio thread.
    ///
    /// # Errors
    /// Returns [`LoadError`] for invalid bounds, unknown length, or a head load failure.
    pub fn materialize<R: AudioRead + AudioControl + AudioSession + ?Sized, S: HasPool<f32>>(
        &self,
        reader: &mut R,
        pools: &PoolRegion<S>,
        cancel: &CancelToken,
    ) -> Result<DfdSlice, LoadError> {
        let budget = self.head_frames.saturating_add(self.head_frames.get());
        let mut slices =
            Self::materialize_many(std::slice::from_ref(self), budget, reader, pools, cancel)?;
        Ok(slices.pop().expect("invariant: one slice per request"))
    }

    /// Loads slots in request order from one reader. Overlapping heads share PCM.
    /// The budget counts distinct resident source frames across all slots.
    ///
    /// # Errors
    /// Returns [`LoadError`] on invalid ranges, budget overflow, cancellation, or read failure.
    pub fn materialize_many<
        R: AudioRead + AudioControl + AudioSession + ?Sized,
        S: HasPool<f32>,
    >(
        requests: &[Self],
        budget: NonZeroUsize,
        reader: &mut R,
        pools: &PoolRegion<S>,
        cancel: &CancelToken,
    ) -> Result<Vec<DfdSlice>, LoadError> {
        check_cancel(cancel)?;
        let spec = reader.spec();
        let duration = reader.duration();
        let mut plans: Vec<Plan> = Vec::with_capacity(requests.len());
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for request in requests {
            check_cancel(cancel)?;
            let plan = request.plan(spec, duration)?;
            ranges.push(plan.attack.clone());
            ranges.extend(plan.loop_head.clone());
            plans.push(plan);
        }
        let ranges = merge(ranges, budget.get())?;
        let mut clips: Vec<(usize, Clip)> = Vec::with_capacity(ranges.len());
        for range in ranges {
            check_reader(cancel, spec, reader.spec())?;
            let clip = read_head(range.clone(), spec, reader, pools, cancel)?;
            clips.push((range.start, clip));
        }
        plans
            .into_iter()
            .map(|plan| {
                check_cancel(cancel)?;
                plan.bind(&clips)
            })
            .collect()
    }

    fn plan(&self, spec: AudioSpec, duration: Option<Duration>) -> Result<Plan, LoadError> {
        let start = frame_index(spec, self.start)?;
        let frames = if let Some(frames) = self.frames {
            frames.get()
        } else {
            let duration = duration.ok_or(LoadError::UnknownDuration)?;
            frame_index(spec, duration)?
                .checked_sub(start)
                .filter(|&n| n != 0)
                .ok_or(LoadError::PastEnd { duration })?
        };
        let end = start.checked_add(frames).ok_or(DfdError::SourceOverflow)?;
        if let Some(duration) = duration
            && end > frame_index(spec, duration)?
        {
            return Err(LoadError::PastEnd { duration });
        }
        i64::try_from(frames).map_err(|_| DfdError::SourceOverflow)?;
        let limit = self.head_frames.get();
        let loop_head = if let Some(span) = &self.loop_span {
            if span.is_empty() || span.end > frames {
                return Err(DfdError::LoopBounds {
                    loop_start: span.start,
                    total_frames: frames,
                }
                .into());
            }
            let at = start + span.start;
            Some(at..at + limit.min(span.len()))
        } else {
            None
        };
        Ok(Plan {
            attack: start..start + limit.min(frames),
            loop_head,
            frames,
        })
    }
}

struct Plan {
    attack: Range<usize>,
    loop_head: Option<Range<usize>>,
    frames: usize,
}

impl Plan {
    fn bind(self, clips: &[(usize, Clip)]) -> Result<DfdSlice, LoadError> {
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

fn read_head<R: AudioRead + AudioControl + ?Sized, S: HasPool<f32>>(
    range: Range<usize>,
    spec: AudioSpec,
    reader: &mut R,
    pools: &PoolRegion<S>,
    cancel: &CancelToken,
) -> Result<Clip, LoadError> {
    let frame = u64::try_from(range.start).map_err(|_| DfdError::SourceOverflow)?;
    let len = NonZeroUsize::new(range.len()).expect("invariant: nonempty head");
    let request = Load::new(len)
        .with_start(spec.duration_for(frame)?)
        .with_frames(len);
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
}
