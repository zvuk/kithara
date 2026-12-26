use std::num::NonZeroUsize;

use kithara_audio::{AudioControl, AudioRead, AudioSession, ReadOutcome, SeekOutcome};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::{
    CancelToken,
    time::{Duration, sleep},
    tokio::select,
};
use kithara_signal::AudioSpec;

use super::{
    DfdClip, DfdLoad, Load, LoadError, Loader, Progress,
    heads::Layout,
    resident::{block_start, check_cancel, check_reader},
};
use crate::{Clip, DfdError, DfdSlice};

/// Result of one [`DfdLoader::step`] call.
#[non_exhaustive]
pub enum DfdProgress {
    Pending,
    Ready(DfdClip),
}

struct Discovery {
    requests: Vec<DfdLoad>,
    budget: NonZeroUsize,
    frame: Vec<f32>,
}

/// In-progress DFD head load. [`Self::step`] returns without blocking.
#[non_exhaustive]
pub struct DfdLoader<'reader, R: ?Sized, S> {
    reader: &'reader mut R,
    cancel: CancelToken,
    pools: PoolRegion<S>,
    spec: AudioSpec,
    media_origin: Option<Duration>,
    layout: Layout,
    discovery: Option<Discovery>,
    clips: Vec<(usize, Clip)>,
    head: Option<Loader>,
    probing_end: bool,
    finished: bool,
}

impl<'reader, R: AudioRead + AudioControl + AudioSession + ?Sized, S: HasPool<f32>>
    DfdLoader<'reader, R, S>
{
    const PENDING_WAIT: Duration = Duration::from_millis(1);

    pub(crate) fn start(
        requests: &[DfdLoad],
        budget: NonZeroUsize,
        origin: Option<Duration>,
        duration: Option<Duration>,
        reader: &'reader mut R,
        pools: PoolRegion<S>,
        cancel: CancelToken,
    ) -> Result<Self, LoadError> {
        let spec = reader.spec();
        let media_origin = reader.media_origin();
        let mut loader = Self {
            reader,
            cancel,
            pools,
            spec,
            media_origin,
            layout: Layout::default(),
            discovery: None,
            clips: Vec::new(),
            head: None,
            probing_end: false,
            finished: false,
        };
        if let Some(origin) = origin {
            loader.layout =
                DfdLoad::layout(requests, budget, spec, origin, duration, &loader.cancel)?;
            loader.open_head()?;
        } else if requests.iter().all(DfdLoad::explicit) {
            loader.layout =
                DfdLoad::layout(requests, budget, spec, Duration::ZERO, None, &loader.cancel)?;
            if let Some(last) = loader.layout.endpoint_probe(spec, duration)? {
                loader.probing_end = true;
                loader.open_range(last, NonZeroUsize::MIN)?;
            } else {
                loader.open_head()?;
            }
        } else {
            if let SeekOutcome::PastEof { duration, .. } = loader.reader.seek(Duration::ZERO)? {
                return Err(LoadError::PastEnd { duration });
            }
            loader.discovery = Some(Discovery {
                requests: requests.to_vec(),
                budget,
                frame: vec![0.0; usize::from(spec.channels())],
            });
            if duration.is_some() {
                loader.discover()?;
            }
        }
        Ok(loader)
    }

    // Some decoders publish the first visible timestamp only after priming.
    fn discover(&mut self) -> Result<(), LoadError> {
        let Some(probe) = &mut self.discovery else {
            return Ok(());
        };
        check_reader(&self.cancel, self.spec, self.reader.spec())?;
        let outcome = read_dfd(self.reader, &mut probe.frame, self.media_origin)?;
        check_reader(&self.cancel, self.spec, self.reader.spec())?;
        let start = match outcome {
            ReadOutcome::Pending { .. } => return Ok(()),
            ReadOutcome::Eof { position } => return Err(LoadError::PastEnd { duration: position }),
            ReadOutcome::Frames {
                count,
                position,
                source_span,
            } => {
                if count.get() != probe.frame.len() {
                    return Err(LoadError::Landing);
                }
                block_start(self.spec, position, source_span, 1)?
            }
        };
        let frame = u64::try_from(start).map_err(|_| DfdError::SourceOverflow)?;
        self.layout = DfdLoad::layout(
            &probe.requests,
            probe.budget,
            self.spec,
            self.spec.duration_for(frame)?,
            self.reader.duration(),
            &self.cancel,
        )?;
        self.discovery = None;
        self.open_head()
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
        self.discover()?;
        if self.discovery.is_some() {
            self.finished = false;
            return Ok(DfdProgress::Pending);
        }
        loop {
            check_reader(&self.cancel, self.spec, self.reader.spec())?;
            let Some(head) = self.head.take() else {
                return self.complete();
            };
            let origin = self.media_origin;
            match head.step_with(self.reader, |reader, samples| {
                read_dfd(reader, samples, origin)
            })? {
                Progress::Pending(next) => {
                    self.head = Some(next);
                    self.finished = false;
                    return Ok(DfdProgress::Pending);
                }
                Progress::Ready(_) if self.probing_end => {
                    self.probing_end = false;
                    self.open_head()?;
                }
                Progress::Ready(clip) => {
                    let start = self.layout.ranges[self.clips.len()].start;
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
        let Some(range) = self.layout.ranges.get(self.clips.len()).cloned() else {
            return Ok(());
        };
        let len = NonZeroUsize::new(range.len()).expect("invariant: nonempty head");
        self.open_range(range.start, len)
    }

    fn open_range(&mut self, start: usize, len: NonZeroUsize) -> Result<(), LoadError> {
        check_reader(&self.cancel, self.spec, self.reader.spec())?;
        let frame = u64::try_from(start).map_err(|_| DfdError::SourceOverflow)?;
        let request = Load::new(len)
            .with_start(self.spec.duration_for(frame)?)
            .with_frames(len);
        self.head = Some(request.open(self.reader, &self.pools, self.cancel.clone())?);
        Ok(())
    }

    fn complete(&mut self) -> Result<DfdProgress, LoadError> {
        check_cancel(&self.cancel)?;
        let mut slices: Vec<DfdSlice> = Vec::with_capacity(self.layout.plans.len());
        let origin = self.media_origin.unwrap_or_default();
        for plan in self.layout.plans.drain(..) {
            check_cancel(&self.cancel)?;
            slices.push(plan.bind(&self.clips)?.with_media_origin(origin));
        }
        Ok(DfdProgress::Ready(DfdClip { slices }))
    }
}

fn read_dfd<R: AudioRead + AudioSession + ?Sized>(
    reader: &mut R,
    samples: &mut [f32],
    expected: Option<Duration>,
) -> Result<ReadOutcome, LoadError> {
    let check = |actual| {
        if actual != expected {
            return Err(LoadError::OriginChanged { expected, actual });
        }
        Ok(())
    };
    check(reader.media_origin())?;
    let outcome = reader.read(samples)?;
    check(reader.media_origin())?;
    Ok(outcome)
}

async fn wait_pending(cancel: &CancelToken, wait: Duration) -> Result<(), LoadError> {
    select! {
        () = cancel.cancelled() => Err(LoadError::Cancelled),
        () = sleep(wait) => Ok(()),
    }
}
