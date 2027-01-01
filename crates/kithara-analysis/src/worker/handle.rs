use std::num::{NonZeroU32, NonZeroU64};

use kithara_audio::AudioReader;
use kithara_bufpool::{HasPool, PoolError};
use kithara_platform::{
    CancelGroup, CancelScope, CancelToken,
    sync::{Mutex, mpsc},
    tokio::sync::{oneshot, watch},
};
use kithara_resampler::ResamplerBackend;
use kithara_worker::{
    Dispatcher, DispatcherConfig, OwnedPoolConfig, TaskConfig, TaskError, TaskHandle, Wake, Worker,
    WorkerConfig,
};
use tracing::warn;

use super::{
    AnalysisCompletion, AnalysisError, AnalysisNode, AnalysisObserver, AnalysisWorkerConfig, Job,
};
use crate::{
    AnalysisFileError, AnalysisProgress,
    analyzer::{AnalysisDemand, AnalysisFingerprint, AnalysisToken},
    producer::{AnalysisProducer, ring},
    progress::ResumeShape,
};

pub struct AnalysisWorker {
    resume_shape: ResumeShape,
    fingerprint: AnalysisFingerprint,
    scope: CancelScope,
    dispatcher: Dispatcher,
    tasks: Mutex<Vec<ActiveTask>>,
    chunk_seconds: NonZeroU32,
    start_job: StartJob,
    open_ring: OpenRing,
    _base: Worker,
    active: bool,
}

type OpenRing = Box<
    dyn Fn(NonZeroU32) -> Result<(ring::Writer, ring::Reader), PoolError> + Send + Sync + 'static,
>;

type StartJob =
    Box<dyn Fn(Job, mpsc::Sender<()>) -> Result<TaskHandle, TaskError> + Send + Sync + 'static>;

struct ActiveTask {
    completion: mpsc::Receiver<()>,
    _handle: TaskHandle,
}

/// An analysis pass opened before either decoder starts.
///
/// Opening creates the bounded producer transport synchronously. The app can
/// so attach the producer to playback before it asynchronously opens
/// the pass's fallback reader, then hand this value back to [`AnalysisWorker::start`].
pub struct AnalysisPass {
    demand: AnalysisDemand,
    token: AnalysisToken,
    cancel: CancelToken,
    rate: NonZeroU32,
    resume: Option<AnalysisProgress>,
    ingest: ring::Reader,
    tx: watch::Sender<Option<AnalysisProgress>>,
    revision: u64,
}

/// Output of opening an analysis pass before its fallback reader starts.
pub type AnalysisOpen = (
    watch::Receiver<Option<AnalysisProgress>>,
    AnalysisProducer,
    AnalysisPass,
);

type AnalysisRun = (
    watch::Receiver<Option<AnalysisProgress>>,
    AnalysisProducer,
    AnalysisCompletion,
);

impl AnalysisPass {
    #[must_use]
    pub const fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }
}

impl AnalysisWorker {
    /// Open a dispatcher over `config` after proving the beat detector builds.
    ///
    /// The detector is constructed before any worker or dispatcher thread
    /// starts, so a backend the caller cannot run is refused at the door
    /// instead of silently narrowing the pass to no beat analysis.
    ///
    /// # Errors
    ///
    /// Returns [`kithara_beat::BeatDetectError`] when the configured beat
    /// detector cannot be built.
    pub fn try_new<B, S>(
        config: AnalysisWorkerConfig<B, S>,
    ) -> Result<Self, kithara_beat::BeatDetectError>
    where
        B: ResamplerBackend,
        S: HasPool<f32> + Send + Sync + 'static,
    {
        let AnalysisWorkerConfig {
            mut builder,
            cancel,
            capacity,
            chunk_seconds,
            fairness_yield_interval,
            idle_timeout,
            max_compute_tasks,
            priority,
            producer_drain_limit,
            publish_seconds,
            slow_tick_threshold,
            task_burst,
            wait_timeout,
            worker,
        } = config;
        builder.take_detector()?;
        let scope = CancelScope::new(cancel.clone());
        let (base, dispatcher_cancel) = if let Some(worker) = worker {
            (worker, cancel.clone().map(CancelGroup::from))
        } else {
            let worker_config = cancel
                .map_or_else(WorkerConfig::new, |cancel| {
                    WorkerConfig::new().with_cancel(cancel)
                })
                .with_max_compute_tasks(max_compute_tasks)
                .with_owned_pool(OwnedPoolConfig::new(
                    max_compute_tasks,
                    "kithara-analysis-compute",
                ));
            (Worker::new(worker_config), None)
        };
        let dispatcher_config = DispatcherConfig::builder()
            .name("kithara-analysis")
            .capacity(capacity)
            .fairness_yield_interval(fairness_yield_interval)
            .idle_timeout(idle_timeout)
            .observer(AnalysisObserver::default())
            .slow_tick_threshold(slow_tick_threshold)
            .task_burst(task_burst)
            .wait_timeout(wait_timeout)
            .maybe_cancel(dispatcher_cancel)
            .build();
        let dispatcher = base.dispatcher(dispatcher_config);
        let fingerprint = builder.fingerprint();
        let active = !builder.is_empty();
        let resume_shape = builder.resume_shape();
        let task_config = TaskConfig::new()
            .with_max_compute_tasks(max_compute_tasks)
            .with_priority(priority);
        let pools = builder.pools().clone();
        let open_ring: OpenRing = Box::new(move |rate| ring::open_for(&pools, rate));
        let job_dispatcher = dispatcher.clone();
        let start_job: StartJob = Box::new(move |mut job, completion| {
            let pending = match job_dispatcher.reserve(task_config.clone()) {
                Ok(pending) => pending,
                Err(error) => {
                    if let Some(report) = job.report.take() {
                        report.send(Err(AnalysisError::Rejected(error))).ok();
                    }
                    return Err(error);
                }
            };
            let (jobs, receiver) = mpsc::channel();
            if jobs.send(job).is_err() {
                return Err(TaskError::Stopped);
            }
            let job_builder = builder.clone();
            pending.start(move |context| {
                AnalysisNode::with_completion(
                    job_builder,
                    receiver,
                    context,
                    chunk_seconds,
                    producer_drain_limit,
                    publish_seconds,
                    Some(completion),
                )
            })
        });

        Ok(Self {
            active,
            chunk_seconds,
            dispatcher,
            fingerprint,
            open_ring,
            resume_shape,
            scope,
            start_job,
            tasks: Mutex::new(Vec::new()),
            _base: base,
        })
    }

    /// Open a dispatcher over `config`, treating a detector that cannot be
    /// built as a configuration fault.
    ///
    /// # Panics
    ///
    /// Panics when the configured beat detector cannot be built. Use
    /// [`Self::try_new`] to handle that refusal.
    pub fn new<B, S>(config: AnalysisWorkerConfig<B, S>) -> Self
    where
        B: ResamplerBackend,
        S: HasPool<f32> + Send + Sync + 'static,
    {
        Self::try_new(config).expect("beat detector initialization failed")
    }

    /// Open a pass on `rate`, the axis its ranges are measured on; a chunk on
    /// another axis is refused. Returns progressive snapshots, the producer
    /// for decoded ranges, and the pass's terminal completion handle.
    ///
    /// # Errors
    ///
    /// Returns an error when the playback ingress cannot be got under
    /// the pool budget.
    pub fn analyze(
        &self,
        reader: Box<dyn AudioReader>,
        token: AnalysisToken,
        rate: NonZeroU32,
        revision: u64,
        demand: AnalysisDemand,
    ) -> Result<AnalysisRun, PoolError> {
        let (rx, producer, pass) = self.open(token, rate, revision, demand)?;
        let completion = self.start(pass, reader);
        Ok((rx, producer, completion))
    }

    /// Identity of the analyzers that survived worker initialization.
    #[must_use]
    pub const fn fingerprint(&self) -> &AnalysisFingerprint {
        &self.fingerprint
    }

    /// Whether detector initialization left at least one effective analyzer.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Open a pass and its bounded playback producer without waiting for the
    /// fallback reader to open or preload. `revision` is the one the caller
    /// already holds for `token`; every publication outranks it.
    ///
    /// # Errors
    ///
    /// Returns an error when the playback ingress cannot be got under
    /// the pool budget.
    pub fn open(
        &self,
        token: AnalysisToken,
        rate: NonZeroU32,
        revision: u64,
        demand: AnalysisDemand,
    ) -> Result<AnalysisOpen, PoolError> {
        let (writer, ingest) = (self.open_ring)(rate)?;
        let (tx, rx) = watch::channel(None);
        let producer = AnalysisProducer::new(writer, rate, token.clone());
        let pass = AnalysisPass {
            ingest,
            rate,
            token,
            revision,
            demand,
            tx,
            cancel: self.scope.token().child(),
            resume: None,
        };
        Ok((rx, producer, pass))
    }

    /// Open a validated partial publication before its fallback reader is
    /// available, returning the producer synchronously for playback ingress.
    ///
    /// # Errors
    ///
    /// Rejects settled or malformed checkpoints, analyzer or config drift,
    /// unknown extent, or mismatched chunk size. Also fails if playback ingress
    /// cannot be got under the pool budget.
    pub fn open_resume(
        &self,
        progress: AnalysisProgress,
    ) -> Result<AnalysisOpen, AnalysisFileError> {
        progress.validate_resume()?;
        let analysis = progress.analysis();
        let rate = analysis.source_sample_rate();
        let extent = analysis.extent().ok_or(AnalysisFileError::UnknownExtent)?;
        let (chunk_frames, shape) = progress.resume_meta().ok_or(AnalysisFileError::Config)?;
        let expected_chunk = NonZeroU64::new(
            u64::from(rate.get()).saturating_mul(u64::from(self.chunk_seconds.get())),
        )
        .ok_or(AnalysisFileError::Config)?;
        if analysis.is_settled()
            || analysis.fingerprint() != &self.fingerprint
            || chunk_frames != expected_chunk
            || shape != self.resume_shape
            || analysis.coverage().iter().any(|range| range.end > extent)
        {
            return Err(AnalysisFileError::Config);
        }

        let token = analysis.token().clone();
        let revision = analysis.revision();
        let (writer, ingest) = (self.open_ring)(rate)?;
        let (tx, rx) = watch::channel(Some(progress.clone()));
        let producer = AnalysisProducer::new(writer, rate, token.clone());
        let pass = AnalysisPass {
            ingest,
            rate,
            token,
            revision,
            tx,
            demand: AnalysisDemand::ALL,
            cancel: self.scope.token().child(),
            resume: Some(progress),
        };
        Ok((rx, producer, pass))
    }

    /// Start an already-open pass, fresh or resumed, with its fallback
    /// reader. A resumed pass re-proves what the reader claims past the
    /// checkpoint's extent the way a fresh pass proves it. Returns the pass's
    /// terminal completion handle.
    pub fn start(&self, pass: AnalysisPass, reader: Box<dyn AudioReader>) -> AnalysisCompletion {
        let AnalysisPass {
            cancel,
            ingest,
            rate,
            token,
            revision,
            demand,
            tx,
            resume,
        } = pass;
        let (report, reported) = oneshot::channel();
        let completion = AnalysisCompletion::new(reported, tx.subscribe(), cancel.clone());
        self.submit(Job {
            demand,
            token,
            reader,
            cancel,
            rate,
            resume,
            ingest,
            tx,
            revision,
            report: Some(report),
        });
        completion
    }

    fn submit(&self, job: Job) {
        self.tasks.lock().retain(|task| {
            !matches!(
                task.completion.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            )
        });
        let (completion, completed) = mpsc::channel();
        match (self.start_job)(job, completion) {
            Ok(handle) => self.tasks.lock().push(ActiveTask {
                completion: completed,
                _handle: handle,
            }),
            Err(error) => {
                warn!(?error, "analysis job was not admitted");
            }
        }
    }

    /// Wakes the dispatcher that pulls each analysis pass's reader.
    #[must_use]
    pub fn wake_handle(&self) -> Wake {
        self.dispatcher.wake_handle()
    }
}

impl Drop for AnalysisWorker {
    fn drop(&mut self) {
        self.scope.cancel();
        self.dispatcher.shutdown();
    }
}

#[cfg(all(test, feature = "analysis-beat", not(feature = "beat-backend")))]
mod tests {
    use kithara_platform::CancelToken;
    use kithara_resampler::NoResamplerBackend;
    use kithara_test_utils::{bufpool::pools, kithara};

    use super::{AnalysisWorker, AnalysisWorkerConfig};
    use crate::AnalyzerBuilder;

    #[kithara::test(native)]
    fn beat_without_a_detector_is_not_an_effective_analyzer() {
        let cancel = CancelToken::never();
        let worker = AnalysisWorker::new(
            AnalysisWorkerConfig::for_builder(
                AnalyzerBuilder::<NoResamplerBackend, _>::new(pools()).with_beat(),
            )
            .cancel(cancel)
            .build(),
        );

        assert!(!worker.is_active());
        assert_eq!(worker.fingerprint().beat(), None);
        assert_eq!(worker.fingerprint().waveform(), None);
    }
}
