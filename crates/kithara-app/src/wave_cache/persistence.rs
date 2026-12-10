use std::num::{NonZeroU64, NonZeroUsize};

use kithara::{
    analysis::{
        AnalysisFile, AnalysisFileError, AnalysisFileSpec, AnalysisFileUpdate, AnalysisProgress,
    },
    assets::{
        AcquisitionResult, AssetReader, AssetWriter, AssetsError, ReadSide, ResourceKey, WriteSide,
    },
    bufpool::ByteBuffer,
    platform::{
        CancelGroup,
        sync::Arc,
        time::Duration,
        tokio::{
            self,
            runtime::Handle,
            sync::{mpsc, oneshot},
            task::{JoinError, JoinHandle, spawn_blocking_on, spawn_on},
        },
    },
    worker::{
        Dispatcher, DispatcherConfig, Task, TaskConfig, TaskContext, TaskError, TaskHandle,
        TickResult, Worker,
    },
};
use kithara_config::Config;
use kithara_test_utils::kithara as probe;

use super::AnalysisTarget;
use crate::pools::{AppPools, AppStore, Pools};

/// Complete configuration for the app-owned analysis persistence actor.
#[derive(Config)]
#[config(construction)]
pub(crate) struct AnalysisPersistenceConfig {
    dispatcher: DispatcherConfig,
    chunk_duration: Duration,
    queue_capacity: NonZeroUsize,
    pools: Pools,
    task: TaskConfig,
    worker: Worker,
}

/// Cloneable handle to one ordered, bounded analysis persistence actor.
#[derive(Clone)]
pub(crate) struct AnalysisPersistence {
    inner: Arc<AnalysisPersistenceInner>,
}

impl AnalysisPersistence {
    /// Start one persistence task on the configured base worker.
    pub(crate) fn new(config: AnalysisPersistenceConfig) -> Result<Self, AnalysisPersistenceError> {
        let AnalysisPersistenceConfig {
            worker,
            pools,
            queue_capacity,
            chunk_duration,
            dispatcher: dispatcher_config,
            task: task_config,
        } = config;
        let dispatcher = worker.dispatcher(dispatcher_config);
        let pending = dispatcher.reserve(task_config)?;
        let runtime = pending
            .context()
            .runtime()
            .cloned()
            .ok_or(AnalysisPersistenceError::RuntimeUnavailable)?;
        let (tx, rx) = mpsc::channel(queue_capacity.get());
        let task = pending.start(move |context| {
            PersistenceTask::new(&context, &runtime, rx, pools, chunk_duration)
        })?;

        Ok(Self {
            inner: Arc::new(AnalysisPersistenceInner {
                tx,
                _owner: PersistenceOwner {
                    task,
                    dispatcher,
                    _worker: worker,
                },
            }),
        })
    }

    /// Enqueue a final publication and wait until its commit is acknowledged.
    pub(crate) async fn store(
        &self,
        target: AnalysisTarget,
        progress: AnalysisProgress,
    ) -> Result<(), AnalysisPersistenceError> {
        let (ack, done) = oneshot::channel();
        self.inner
            .tx
            .send(StoreRequest {
                progress,
                target,
                ack,
            })
            .await
            .map_err(|_| AnalysisPersistenceError::QueueClosed)?;
        done.await
            .map_err(|_| AnalysisPersistenceError::AcknowledgementClosed)?
    }

    /// Try to enqueue an intermediate publication without waiting or blocking.
    #[must_use]
    pub(crate) fn try_store(&self, target: AnalysisTarget, progress: AnalysisProgress) -> bool {
        let (ack, done) = oneshot::channel();
        drop(done);
        self.inner
            .tx
            .try_send(StoreRequest {
                progress,
                target,
                ack,
            })
            .is_ok()
    }
}

struct AnalysisPersistenceInner {
    _owner: PersistenceOwner,
    tx: mpsc::Sender<StoreRequest>,
}

struct PersistenceOwner {
    dispatcher: Dispatcher,
    task: TaskHandle,
    _worker: Worker,
}

impl Drop for PersistenceOwner {
    fn drop(&mut self) {
        self.task.cancel();
        self.dispatcher.shutdown();
    }
}

struct StoreRequest {
    progress: AnalysisProgress,
    target: AnalysisTarget,
    ack: oneshot::Sender<Result<(), AnalysisPersistenceError>>,
}

struct PersistenceTask {
    actor: Option<JoinHandle<()>>,
}

impl PersistenceTask {
    fn new(
        context: &TaskContext,
        runtime: &Handle,
        rx: mpsc::Receiver<StoreRequest>,
        pools: Pools,
        chunk_duration: Duration,
    ) -> Self {
        let cancel = context.cancel_group().clone();
        let actor = spawn_on(
            runtime,
            run_actor(rx, runtime.clone(), pools, chunk_duration, cancel),
        );
        Self { actor: Some(actor) }
    }

    fn abort(&mut self) {
        let Some(actor) = self.actor.take() else {
            return;
        };
        platform::abort_join(&actor);
    }
}

impl Task for PersistenceTask {
    fn on_cancel(&mut self) {
        self.abort();
    }

    fn tick(&mut self) -> TickResult {
        TickResult::Waiting
    }
}

impl Drop for PersistenceTask {
    fn drop(&mut self) {
        self.abort();
    }
}

async fn run_actor(
    mut rx: mpsc::Receiver<StoreRequest>,
    runtime: Handle,
    pools: Pools,
    chunk_duration: Duration,
    cancel: CancelGroup,
) {
    let mut bytes = pools.get::<u8>();
    loop {
        let request = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            request = rx.recv() => match request {
                Some(request) => request,
                None => return,
            },
        };
        let revision = request.progress.analysis().revision();
        let key = request.target.key.clone();
        let (returned_bytes, result) = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            result = persist(
                request.target,
                request.progress,
                runtime.clone(),
                bytes,
                chunk_duration,
                cancel.clone(),
            ) => result,
        };
        bytes = returned_bytes.unwrap_or_else(|| pools.get::<u8>());
        bytes.normalize();

        let ack = match result {
            Ok(WriteOutcome::Committed { final_len }) => {
                probe::probe_event!(analysis_persistence_committed, revision, bytes = final_len);
                Ok(())
            }
            Ok(WriteOutcome::AlreadyCommitted) => Ok(()),
            Err(error) => {
                tracing::warn!(?key, %error, "analysis persistence failed");
                Err(error)
            }
        };
        drop(request.ack.send(ack));
    }
}

async fn persist(
    target: AnalysisTarget,
    progress: AnalysisProgress,
    runtime: Handle,
    mut bytes: ByteBuffer,
    chunk_duration: Duration,
    cancel: CancelGroup,
) -> (
    Option<ByteBuffer>,
    Result<WriteOutcome, AnalysisPersistenceError>,
) {
    let store = target.store;
    let key = target.key;
    let operation_store = store.clone();
    let operation_key = key.clone();
    let result = store
        .with_resource_transaction(&key, move || {
            let job = spawn_blocking_on(&runtime, move || {
                let result = write_request(
                    &operation_store,
                    &operation_key,
                    &progress,
                    &mut bytes,
                    chunk_duration,
                    &cancel,
                );
                (bytes, result)
            });
            AbortOnDrop::new(job).join()
        })
        .await;
    match result {
        Ok((bytes, result)) => (Some(bytes), result),
        Err(error) => (None, Err(error)),
    }
}

fn write_request(
    store: &AppStore,
    key: &ResourceKey,
    progress: &AnalysisProgress,
    bytes: &mut ByteBuffer,
    chunk_duration: Duration,
    cancel: &CancelGroup,
) -> Result<WriteOutcome, AnalysisPersistenceError> {
    ensure_active(cancel)?;
    let spec = file_spec(progress, chunk_duration)?;
    match store.acquire_resource(key, None)? {
        AcquisitionResult::Pending(writer) => {
            let update = AnalysisFile::create(&spec, progress)?;
            commit_generation(writer, &update, None, cancel)
        }
        AcquisitionResult::Ready(reader) => {
            write_existing(reader, &spec, progress, bytes, chunk_duration, cancel)
        }
        _ => Err(AnalysisPersistenceError::InvalidResourceState),
    }
}

fn write_existing(
    reader: AssetReader<AppPools>,
    spec: &AnalysisFileSpec,
    progress: &AnalysisProgress,
    bytes: &mut ByteBuffer,
    chunk_duration: Duration,
    cancel: &CancelGroup,
) -> Result<WriteOutcome, AnalysisPersistenceError> {
    reader.read_into(bytes).map_err(AssetsError::from)?;
    ensure_active(cancel)?;

    let update = match AnalysisFile::parse(bytes, progress.analysis().fingerprint()) {
        Ok(file) if file_matches(&file, spec, chunk_duration) => {
            let stored = file.latest().analysis().revision();
            let incoming = progress.analysis().revision();
            if stored == incoming {
                return Ok(WriteOutcome::AlreadyCommitted);
            }
            file.update(progress)?
        }
        Ok(_) | Err(_) => AnalysisFile::create(spec, progress)?,
    };
    let prefix_len = usize::try_from(update.payload().offset())
        .map_err(|_| AnalysisPersistenceError::InvalidWritePlan)?;
    let prefix = if update.initial_bytes().is_none() {
        Some(
            bytes
                .get(..prefix_len)
                .ok_or(AnalysisPersistenceError::InvalidWritePlan)?,
        )
    } else {
        None
    };
    ensure_active(cancel)?;
    let writer = reader.reactivate().map_err(AssetsError::from)?;
    commit_generation(writer, &update, prefix, cancel)
}

fn file_spec(
    progress: &AnalysisProgress,
    chunk_duration: Duration,
) -> Result<AnalysisFileSpec, AnalysisPersistenceError> {
    const NANOS_PER_SECOND: u128 = 1_000_000_000;

    let rate = progress.analysis().source_sample_rate();
    let scaled = u128::from(rate.get())
        .checked_mul(chunk_duration.as_nanos())
        .ok_or(AnalysisPersistenceError::InvalidChunkDuration)?;
    if scaled % NANOS_PER_SECOND != 0 {
        return Err(AnalysisPersistenceError::InvalidChunkDuration);
    }
    let frames = u64::try_from(scaled / NANOS_PER_SECOND)
        .ok()
        .and_then(NonZeroU64::new)
        .ok_or(AnalysisPersistenceError::InvalidChunkDuration)?;
    Ok(AnalysisFileSpec::for_analysis(progress.analysis(), frames)?)
}

fn file_matches(file: &AnalysisFile, spec: &AnalysisFileSpec, chunk_duration: Duration) -> bool {
    file.spec().source_sample_rate() == spec.source_sample_rate()
        && file.spec().extent() == spec.extent()
        && file.spec().fingerprint() == spec.fingerprint()
        && file.spec().matches_chunk_duration(chunk_duration)
}

fn commit_generation(
    writer: AssetWriter<AppPools>,
    update: &AnalysisFileUpdate,
    prior_prefix: Option<&[u8]>,
    cancel: &CancelGroup,
) -> Result<WriteOutcome, AnalysisPersistenceError> {
    ensure_active(cancel)?;
    match update.initial_bytes() {
        Some(initial) => writer.write_at(0, initial).map_err(AssetsError::from)?,
        None => writer
            .write_at(
                0,
                prior_prefix.ok_or(AnalysisPersistenceError::InvalidWritePlan)?,
            )
            .map_err(AssetsError::from)?,
    }
    ensure_active(cancel)?;
    writer
        .write_at(update.payload().offset(), update.payload().bytes())
        .map_err(AssetsError::from)?;
    for patch in update.patches() {
        ensure_active(cancel)?;
        writer
            .write_at(patch.offset(), patch.bytes())
            .map_err(AssetsError::from)?;
    }
    ensure_active(cancel)?;
    drop(
        writer
            .commit(Some(update.final_len()))
            .map_err(AssetsError::from)?,
    );
    Ok(WriteOutcome::Committed {
        final_len: update.final_len(),
    })
}

fn ensure_active(cancel: &CancelGroup) -> Result<(), AnalysisPersistenceError> {
    if cancel.is_cancelled() {
        Err(AnalysisPersistenceError::Cancelled)
    } else {
        Ok(())
    }
}

enum WriteOutcome {
    Committed { final_len: u64 },
    AlreadyCommitted,
}

struct AbortOnDrop<T> {
    handle: JoinHandle<T>,
}

impl<T> AbortOnDrop<T> {
    const fn new(handle: JoinHandle<T>) -> Self {
        Self { handle }
    }

    async fn join(mut self) -> Result<T, AnalysisPersistenceError> {
        (&mut self.handle)
            .await
            .map_err(AnalysisPersistenceError::Join)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        platform::abort_handle(&self.handle);
    }
}

mod platform {
    use kithara::platform::tokio::task::JoinHandle;

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn abort_handle<T>(handle: &JoinHandle<T>) {
        handle.abort();
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn abort_handle<T>(_handle: &JoinHandle<T>) {}

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn abort_join<T>(handle: &JoinHandle<T>) {
        handle.abort();
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn abort_join<T>(_handle: &JoinHandle<T>) {}
}

/// Analysis persistence startup, queue, storage, or archive failure.
#[derive(Debug, derive_more::Display, derive_more::Error, derive_more::From)]
#[error(ignore)]
pub(crate) enum AnalysisPersistenceError {
    #[display("persistence worker has no runtime")]
    RuntimeUnavailable,
    #[display("persistence queue is closed")]
    QueueClosed,
    #[display("persistence acknowledgement closed")]
    AcknowledgementClosed,
    #[display("persistence task was cancelled")]
    Cancelled,
    #[display("analysis chunk duration does not map to whole source frames")]
    InvalidChunkDuration,
    #[display("asset store returned an unsupported resource state")]
    InvalidResourceState,
    #[display("analysis file write plan is invalid")]
    InvalidWritePlan,
    #[from]
    #[display("persistence task failed: {_0}")]
    Task(#[error(source)] TaskError),
    #[from]
    #[display("analysis file failed: {_0}")]
    Analysis(#[error(source)] AnalysisFileError),
    #[from]
    #[display("analysis asset failed: {_0}")]
    Assets(#[error(source)] AssetsError),
    #[display("persistence job failed: {_0}")]
    Join(#[error(source)] JoinError),
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use ::kithara::{
        analysis::{AnalysisFingerprint, FrameCoverage, RangeSet, TrackAnalysis},
        assets::{ReadSide, StorageBackend},
        bufpool::{OverallBudget, PoolConfig},
        platform::{
            time::Duration,
            tokio::{
                runtime::{Builder as RuntimeBuilder, Handle},
                task::spawn_sync,
            },
        },
        play::ResourceSrc,
        worker::{DispatcherConfig, TaskConfig, WorkerConfig},
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::pools::{self, AppResourceConfig};

    mod consts {
        pub(super) const CHUNK_FRAMES: u64 = 16;
        pub(super) const EXTENT: u64 = 64;
    }

    fn analysis(revision: u64, ranges: &[(u64, u64)]) -> TrackAnalysis {
        let mut coverage = RangeSet::new();
        for &(start, frames) in ranges {
            coverage.insert(start..start + frames);
        }
        TrackAnalysis::builder()
            .media_origin(Duration::ZERO)
            .token("persistence-test".into())
            .revision(revision)
            .source_sample_rate(NonZeroU32::MIN)
            .extent(consts::EXTENT)
            .settled(true)
            .coverage(coverage)
            .fingerprint(fingerprint())
            .build()
    }

    fn fingerprint() -> AnalysisFingerprint {
        AnalysisFingerprint::builder().key("key:test:v1").build()
    }

    async fn round_trip(backend: StorageBackend) {
        let pools = pools::build(&pools::PoolsSection::default()).expect("valid app pool policy");
        let store = AppStore::builder(pools.clone()).backend(backend).build();
        let resource = AppResourceConfig::for_src(
            ResourceSrc::parse("https://analysis.test.invalid/persistence.mp3")
                .expect("fixture source is valid"),
        )
        .store(store.clone())
        .discriminator("persistence-test")
        .build();
        let target = AnalysisTarget::for_config(&resource).expect("fixture target is valid");
        let legacy = 0x4b41_4605u32.to_le_bytes();
        assert!(matches!(
            AnalysisFile::parse(&legacy, &fingerprint()),
            Err(AnalysisFileError::Version {
                found: 0x4b41_4605,
                expected: 1
            })
        ));
        let AcquisitionResult::Pending(writer) =
            store.acquire_resource(target.key(), None).unwrap()
        else {
            panic!("a new cache owns its writer");
        };
        writer.write_at(0, &legacy).unwrap();
        drop(writer.commit(Some(legacy.len() as u64)).unwrap());
        let worker = Worker::new(WorkerConfig::new().with_runtime(Handle::current()));
        let persistence = AnalysisPersistence::new(
            AnalysisPersistenceConfig::builder()
                .worker(worker)
                .pools(pools.clone())
                .queue_capacity(NonZeroUsize::MIN)
                .chunk_duration(Duration::from_secs(consts::CHUNK_FRAMES))
                .dispatcher(
                    DispatcherConfig::builder()
                        .name("analysis-persistence-test")
                        .build(),
                )
                .task(TaskConfig::new())
                .build(),
        )
        .expect("persistence actor starts");
        let first = AnalysisProgress::try_from(analysis(
            1,
            &[
                (0, consts::CHUNK_FRAMES),
                (2 * consts::CHUNK_FRAMES, consts::CHUNK_FRAMES),
            ],
        ))
        .expect("settled progress is persistable");
        let second = AnalysisProgress::try_from(analysis(2, &[(0, 3 * consts::CHUNK_FRAMES)]))
            .expect("settled progress is persistable");

        persistence
            .store(target.clone(), first.clone())
            .await
            .expect("first generation commits");
        persistence
            .store(target.clone(), first)
            .await
            .expect("equal revision is idempotent");
        persistence
            .store(target.clone(), second)
            .await
            .expect("replacement generation commits");

        let reader = store
            .open_resource(target.key(), None)
            .expect("committed analysis opens");
        let mut bytes = pools.get::<u8>();
        reader
            .read_into(&mut bytes)
            .expect("committed analysis reads");
        assert_eq!(&bytes[..6], b"KAF\0\x01\0");
        let file = AnalysisFile::parse(&bytes, &fingerprint())
            .expect("replacement prefix and payload form a valid file");
        assert_eq!(file.latest().analysis().revision(), 2);
        assert_eq!(
            file.latest().analysis().coverage().frames(),
            3 * consts::CHUNK_FRAMES
        );
    }

    #[kithara::test(tokio, native)]
    async fn repeated_existing_generation_writes_reuse_actor_scratch() {
        const RETAINED_BYTES: usize = 2 * 1024 * 1024;

        let pools = pools::tests::build_with(
            OverallBudget(4 * 1024 * 1024),
            PoolConfig::builder()
                .max_buffers(256)
                .max_retained_capacity(RETAINED_BYTES)
                .build(),
            PoolConfig::builder().max_buffers(8).build(),
        )
        .expect("valid retained-scratch pool policy");
        let directory = tempfile::tempdir().expect("temporary disk store");
        let store = AppStore::builder(pools.clone())
            .backend(StorageBackend::Disk {
                root: directory.path().into(),
            })
            .build();
        let resource = AppResourceConfig::for_src(
            ResourceSrc::parse("https://analysis.test.invalid/repeated-persistence.mp3")
                .expect("fixture source is valid"),
        )
        .store(store)
        .discriminator("repeated-persistence-test")
        .build();
        let target = AnalysisTarget::for_config(&resource).expect("fixture target is valid");

        let mut runtime_builder = RuntimeBuilder::new_multi_thread();
        runtime_builder
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all();
        let runtime = runtime_builder
            .build()
            .expect("dedicated persistence runtime");
        let runtime_handle = runtime.handle().clone();

        let result = spawn_on(&runtime_handle.clone(), async move {
            let worker = Worker::new(WorkerConfig::new().with_runtime(runtime_handle.clone()));
            let persistence = AnalysisPersistence::new(
                AnalysisPersistenceConfig::builder()
                    .worker(worker)
                    .pools(pools.clone())
                    .queue_capacity(NonZeroUsize::MIN)
                    .chunk_duration(Duration::from_secs(consts::CHUNK_FRAMES))
                    .dispatcher(
                        DispatcherConfig::builder()
                            .name("analysis-persistence-reuse-test")
                            .build(),
                    )
                    .task(TaskConfig::new())
                    .build(),
            )
            .expect("persistence actor starts");
            let progress = |revision| {
                AnalysisProgress::try_from(analysis(revision, &[(0, 3 * consts::CHUNK_FRAMES)]))
                    .expect("settled progress is persistable")
            };
            let initial_ranges = (0..3 * consts::CHUNK_FRAMES)
                .step_by(2)
                .map(|start| (start, 1))
                .collect::<Vec<_>>();
            let initial = AnalysisProgress::try_from(analysis(1, &initial_ranges))
                .expect("settled warm-up progress is persistable");
            let file_len = |value: &AnalysisProgress| {
                let spec = file_spec(value, Duration::from_secs(consts::CHUNK_FRAMES))
                    .expect("fixture file specification is valid");
                AnalysisFile::create(&spec, value)
                    .expect("fixture file encodes")
                    .final_len()
            };
            let initial_len = file_len(&initial);
            assert!(
                (2..=5).all(|revision| file_len(&progress(revision)) <= initial_len),
                "the warm-up read must cover every later generation's encoded size"
            );

            persistence
                .store(target.clone(), initial)
                .await
                .expect("initial generation commits");

            let priming_pools = pools.clone();
            spawn_blocking_on(&runtime_handle, move || {
                let primed = (0..3)
                    .map(|_| {
                        priming_pools
                            .get_with_len::<u8>(1)
                            .expect("small blocking-shard buffer is admitted")
                    })
                    .collect::<Vec<_>>();
                drop(primed);
            })
            .await
            .expect("blocking-shard priming completes");
            let baseline = pools.stats().allocated_bytes;

            persistence
                .store(target.clone(), progress(2))
                .await
                .expect("first replacement generation commits");
            let after_first = pools.stats().allocated_bytes;
            assert!(
                after_first > baseline,
                "the first existing-generation read must grow actor scratch"
            );

            for revision in 3..=5 {
                persistence
                    .store(target.clone(), progress(revision))
                    .await
                    .expect("later replacement generation commits");
                assert_eq!(
                    pools.stats().allocated_bytes,
                    after_first,
                    "one actor must reuse its byte buffer after revision {revision}"
                );
            }
        })
        .await;
        spawn_sync(move || drop(runtime))
            .await
            .expect("dedicated persistence runtime shuts down");
        result.expect("persistence reuse assertions complete");
    }

    #[kithara::test(native, tokio)]
    async fn ordered_replacement_round_trips_on_memory_and_disk() {
        round_trip(StorageBackend::Memory).await;
        let directory = tempfile::tempdir().expect("temporary disk store");
        round_trip(StorageBackend::Disk {
            root: directory.path().into(),
        })
        .await;
    }
}
