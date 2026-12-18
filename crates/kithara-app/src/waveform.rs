use std::num::NonZeroU32;

pub use kithara::analysis::TrackAnalysis;
use kithara::{
    analysis::{
        AnalysisDemand, AnalysisFileError, AnalysisFingerprint, AnalysisPass, AnalysisProducer,
        AnalysisProgress, AnalysisToken, AnalysisWorker, AnalysisWorkerConfig, AnalyzerBuilder,
        BeatAnalysisConfig,
    },
    audio::AudioReader,
    bufpool::PoolError,
    platform::{
        CancelToken,
        sync::Arc,
        tokio::{
            sync::watch,
            task::{self, JoinHandle},
        },
    },
    play::{PlaybackResamplerBackend, Resource, ResourceOpenError},
    worker::{Wake, Worker},
};
use tracing::warn;

use crate::pools::{AppPools, AppResourceConfig, Pools};

type AppBeatAnalysisConfig = BeatAnalysisConfig<PlaybackResamplerBackend>;
type AppAnalyzerBuilder = AnalyzerBuilder<PlaybackResamplerBackend, AppPools>;

#[cfg(feature = "analysis-waveform")]
fn with_waveform(builder: AppAnalyzerBuilder, fold: NonZeroU32) -> AppAnalyzerBuilder {
    builder.with_waveform(fold)
}

#[cfg(not(feature = "analysis-waveform"))]
fn with_waveform(builder: AppAnalyzerBuilder, _fold: NonZeroU32) -> AppAnalyzerBuilder {
    builder
}

/// App-side handle over the shared [`AnalysisWorker`]: opens the resource
/// off the player runtime, hands the opened reader to the worker thread,
/// and keeps at most one run in flight. Dropping it cancels the run and
/// stops the worker.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct TrackAnalysisRunner {
    fingerprint: AnalysisFingerprint,
    worker: Arc<AnalysisWorker>,
    pools: Pools,
    current: Option<RunHandle>,
    #[field(get = is_active)]
    active: bool,
}

struct RunHandle {
    cancel: CancelToken,
    task: JoinHandle<()>,
}

impl TrackAnalysisRunner {
    /// `master` must be a child of the app master cancel; the worker thread
    /// and every run scope live under it. `fold` sets the native analysis
    /// windows per waveform bucket.
    #[must_use]
    pub fn new(
        master: &CancelToken,
        base_worker: Option<Worker>,
        chunk_seconds: NonZeroU32,
        fold: NonZeroU32,
        beat_config: AppBeatAnalysisConfig,
        pools: Pools,
    ) -> Self {
        let builder = AnalyzerBuilder::new(pools.clone()).with_beat_config(beat_config);
        let builder = with_waveform(builder, fold).with_beat().with_key();
        let worker = Arc::new(AnalysisWorker::new(
            AnalysisWorkerConfig::for_builder(builder)
                .cancel(master.clone())
                .chunk_seconds(chunk_seconds)
                .maybe_worker(base_worker)
                .build(),
        ));
        let active = worker.is_active();
        let fingerprint = worker.fingerprint().clone();
        Self {
            fingerprint,
            worker,
            pools,
            active,
            current: None,
        }
    }

    /// Cancels the prior run and opens analysis on `rate`, shared by its reader
    /// and playback producer. Publications outrank the caller's `revision` for
    /// `token`; the result receiver closes at completion, failure or cancellation,
    /// with no value published on failure or cancellation.
    /// `deliver` receives the producer synchronously before the reader opens;
    /// attaching it to playback belongs to the caller. `demand` selects the missing
    /// artifacts, and the result fingerprints what this pass actually produced.
    ///
    /// # Errors
    /// Returns an error if playback ingress does not fit the pool budget.
    pub fn analyze<D>(
        &mut self,
        config: AppResourceConfig,
        token: AnalysisToken,
        rate: NonZeroU32,
        revision: u64,
        demand: AnalysisDemand,
        deliver: D,
    ) -> Result<watch::Receiver<Option<AnalysisProgress>>, PoolError>
    where
        D: FnOnce(AnalysisProducer),
    {
        self.clear();
        let opened = self.worker.open(token, rate, revision, demand)?;
        Ok(self.mount_opened(config, rate, opened, deliver))
    }

    /// Cancel the in-flight run.
    pub fn clear(&mut self) {
        if let Some(prev) = self.current.take() {
            prev.cancel.cancel();
            prev.task.abort();
        }
    }

    /// What the active configuration produces, per artifact.
    #[must_use]
    pub const fn fingerprint(&self) -> &AnalysisFingerprint {
        &self.fingerprint
    }

    /// Resume a validated checkpoint, preserving the same synchronous
    /// playback-producer handoff as a fresh pass.
    ///
    /// # Errors
    ///
    /// Returns an archive error when the checkpoint no longer matches the
    /// current analyzer configuration.
    pub fn resume<D>(
        &mut self,
        config: AppResourceConfig,
        progress: AnalysisProgress,
        deliver: D,
    ) -> Result<watch::Receiver<Option<AnalysisProgress>>, AnalysisFileError>
    where
        D: FnOnce(AnalysisProducer),
    {
        self.clear();
        let rate = progress.analysis().source_sample_rate();
        let opened = self.worker.open_resume(progress)?;
        Ok(self.mount_opened(config, rate, opened, deliver))
    }

    fn mount_opened<D>(
        &mut self,
        config: AppResourceConfig,
        rate: NonZeroU32,
        opened: kithara::analysis::AnalysisOpen,
        deliver: D,
    ) -> watch::Receiver<Option<AnalysisProgress>>
    where
        D: FnOnce(AnalysisProducer),
    {
        let (rx, producer, pass) = opened;
        let run = pass.cancel_token().clone();
        deliver(producer);
        let task = task::spawn(run_analysis(
            Arc::clone(&self.worker),
            config,
            run.clone(),
            rate,
            pass,
            self.pools.clone(),
        ));
        self.current = Some(RunHandle { task, cancel: run });
        rx
    }
}

impl Drop for TrackAnalysisRunner {
    fn drop(&mut self) {
        self.clear();
    }
}

async fn run_analysis(
    worker: Arc<AnalysisWorker>,
    config: AppResourceConfig,
    cancel: CancelToken,
    rate: NonZeroU32,
    pass: AnalysisPass,
    pools: Pools,
) {
    let Some(reader) = open_reader(config, &cancel, rate, worker.wake_handle(), pools).await else {
        return;
    };
    let _completion = worker.start(pass, reader);
}

async fn open_reader(
    mut config: AppResourceConfig,
    cancel: &CancelToken,
    rate: NonZeroU32,
    wake: Wake,
    pools: Pools,
) -> Option<Box<dyn AudioReader>> {
    config.set_host_sample_rate(rate);
    match Resource::open_preloaded(config, cancel, wake, pools).await {
        Ok(resource) => Some(resource.into()),
        Err(ResourceOpenError::Cancelled) => None,
        Err(ResourceOpenError::Open(error)) => {
            warn!(?error, "analysis: resource open failed");
            None
        }
        Err(ResourceOpenError::Preload(error)) => {
            warn!(?error, "analysis: preload failed");
            None
        }
        Err(error) => {
            warn!(?error, "analysis: resource open error");
            None
        }
    }
}
