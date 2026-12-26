use std::{num::NonZeroUsize, ops::Range};

use kithara_audio::{AudioControl, AudioRead};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::{
    CancelToken,
    time::{Duration, sleep},
    tokio::select,
};
use kithara_signal::AudioSpec;

use super::{
    Clip, DfdClip, Load, LoadError, Loader, Progress, check_cancel, check_reader, heads::Plan,
};
use crate::{DfdError, DfdSlice};

/// Result of one [`DfdLoader::step`] call.
#[non_exhaustive]
pub enum DfdProgress {
    Pending,
    Ready(DfdClip),
}

/// In-progress DFD head load. [`Self::step`] returns without blocking.
#[non_exhaustive]
pub struct DfdLoader<'reader, R: ?Sized, S> {
    reader: &'reader mut R,
    cancel: CancelToken,
    pools: PoolRegion<S>,
    spec: AudioSpec,
    plans: Vec<Plan>,
    ranges: Vec<Range<usize>>,
    clips: Vec<(usize, Clip)>,
    head: Option<Loader>,
    finished: bool,
}

impl<'reader, R: AudioRead + AudioControl + ?Sized, S: HasPool<f32>> DfdLoader<'reader, R, S> {
    const PENDING_WAIT: Duration = Duration::from_millis(1);

    pub(crate) fn start(
        plans: Vec<Plan>,
        ranges: Vec<Range<usize>>,
        spec: AudioSpec,
        reader: &'reader mut R,
        pools: PoolRegion<S>,
        cancel: CancelToken,
    ) -> Result<Self, LoadError> {
        let mut loader = Self {
            cancel,
            pools,
            spec,
            plans,
            ranges,
            clips: Vec::new(),
            reader,
            head: None,
            finished: false,
        };
        loader.open_head()?;
        Ok(loader)
    }

    /// Reads until the clip completes or the reader needs more input.
    ///
    /// # Errors
    /// Returns [`LoadError`] for cancellation, invalid PCM, reader failure, or budget exhaustion.
    pub fn step(&mut self) -> Result<DfdProgress, LoadError> {
        if self.finished {
            return Err(LoadError::Finished);
        }
        self.finished = true;
        loop {
            check_reader(&self.cancel, self.spec, self.reader.spec())?;
            let Some(head) = self.head.take() else {
                return self.complete();
            };
            match head.step(self.reader)? {
                Progress::Pending(next) => {
                    self.head = Some(next);
                    self.finished = false;
                    return Ok(DfdProgress::Pending);
                }
                Progress::Ready(clip) => {
                    let start = self.ranges[self.clips.len()].start;
                    self.clips.push((start, clip));
                    self.open_head()?;
                }
            }
        }
    }

    /// Waits until every resident head is ready.
    ///
    /// # Errors
    /// Returns [`LoadError`] for cancellation, invalid PCM, reader failure, or budget exhaustion.
    pub async fn finish(mut self) -> Result<DfdClip, LoadError> {
        loop {
            match self.step()? {
                DfdProgress::Ready(clip) => return Ok(clip),
                DfdProgress::Pending => wait_pending(&self.cancel, Self::PENDING_WAIT).await?,
            }
        }
    }

    fn open_head(&mut self) -> Result<(), LoadError> {
        let Some(range) = self.ranges.get(self.clips.len()).cloned() else {
            return Ok(());
        };
        check_reader(&self.cancel, self.spec, self.reader.spec())?;
        let frame = u64::try_from(range.start).map_err(|_| DfdError::SourceOverflow)?;
        let len = NonZeroUsize::new(range.len()).expect("invariant: nonempty head");
        let request = Load::new(len)
            .with_start(self.spec.duration_for(frame)?)
            .with_frames(len);
        self.head = Some(request.open(self.reader, &self.pools, self.cancel.clone())?);
        Ok(())
    }

    fn complete(&mut self) -> Result<DfdProgress, LoadError> {
        check_cancel(&self.cancel)?;
        let mut slices: Vec<DfdSlice> = Vec::with_capacity(self.plans.len());
        for plan in self.plans.drain(..) {
            check_cancel(&self.cancel)?;
            slices.push(plan.bind(&self.clips)?);
        }
        Ok(DfdProgress::Ready(DfdClip { slices }))
    }
}

async fn wait_pending(cancel: &CancelToken, wait: Duration) -> Result<(), LoadError> {
    select! {
        () = cancel.cancelled() => Err(LoadError::Cancelled),
        () = sleep(wait) => Ok(()),
    }
}
