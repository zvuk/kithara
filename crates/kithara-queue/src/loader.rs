use std::error::Error as StdError;

use kithara_play::{LoadRefusal, SourceFailureKind, find_net_cause};

#[cfg(feature = "sources")]
mod sources {
    use kithara_assets::AssetStore;
    use kithara_audio::AudioObserver;
    use kithara_bufpool::HasPool;
    use kithara_download::{Downloader, DownloaderEvent};
    use kithara_events::{Envelope, EventBus, EventReceiver, RecvError, ScopeLabel, TrackId};
    use kithara_platform::{
        CancelToken,
        sync::Arc,
        tokio,
        tokio::{runtime::Handle as RuntimeHandle, sync::watch, task::spawn_on},
    };
    use kithara_play::{
        ArtifactLoadError, Cover, OutputSnapshot, ResourceConfig, ResourceLoad, ResourcePrep,
        ResourceSrc, SourceProtocol,
    };
    use tracing::{debug, warn};

    use crate::{
        error::QueueError,
        loading::{AnalysisRead, BeatGridRead, LoadReport, TrackLoad},
        queue::{QueueCommand, QueuePostbox},
        track::TrackSource,
    };

    struct CoverRead<S>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        config: ResourceConfig<S>,
        cover: ResourceSrc,
        id: TrackId,
        token: CancelToken,
    }

    enum LoadJob<S>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        Analysis(Box<AnalysisRead<S>>),
        BeatGrid(Box<BeatGridRead<S>>),
        Cover(Box<CoverRead<S>>),
        Protocol {
            id: TrackId,
            protocol: watch::Receiver<Option<SourceProtocol>>,
            watch: CancelToken,
        },
        Slow {
            events: EventReceiver<DownloaderEvent>,
            id: TrackId,
            watch: CancelToken,
        },
    }

    pub(crate) struct Loader<S>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        pub(crate) prefetch: crate::queue::prefetch::PrefetchCoordinator<S>,
        pub(super) prep: ResourcePrep<S>,
        pub(super) store: AssetStore<S>,
        downloader: Option<Downloader>,
        runtime: Option<RuntimeHandle>,
        postbox: QueuePostbox<S>,
    }

    impl<S> Loader<S>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        pub(crate) fn new(
            prep: ResourcePrep<S>,
            store: AssetStore<S>,
            downloader: Option<Downloader>,
            runtime: Option<RuntimeHandle>,
            postbox: QueuePostbox<S>,
        ) -> Self {
            let prefetch = crate::queue::prefetch::PrefetchCoordinator::new(
                prep.cancel.clone(),
                runtime.clone(),
            );
            Self {
                prefetch,
                prep,
                store,
                downloader,
                runtime,
                postbox,
            }
        }

        /// Read a track's analysis document beside everything the queue does
        /// with the track, under the read's own token, and report the answer to
        /// the queue. No load or play waits for it, and a failed read is logged
        /// and reported as failed: nothing is read in its place.
        ///
        /// # Errors
        /// [`QueueError::NoRuntime`] when the loader has no runtime to read on.
        pub(crate) fn read_analysis(&self, read: AnalysisRead<S>) -> Result<(), QueueError> {
            let runtime = self.runtime.as_ref().ok_or(QueueError::NoRuntime)?;
            self.spawn_job(runtime, LoadJob::Analysis(Box::new(read)));
            Ok(())
        }

        pub(crate) fn read_beat_grid(&self, read: BeatGridRead<S>) -> Result<(), QueueError> {
            let runtime = self.runtime.as_ref().ok_or(QueueError::NoRuntime)?;
            self.spawn_job(runtime, LoadJob::BeatGrid(Box::new(read)));
            Ok(())
        }

        fn spawn_job(&self, runtime: &RuntimeHandle, job: LoadJob<S>) {
            drop(spawn_on(runtime, run_job(job, self.postbox.clone())));
        }
    }

    impl<S> Loader<S>
    where
        S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    {
        pub(crate) fn prefetch_target(
            &self,
            id: TrackId,
            source: TrackSource<S>,
        ) -> Option<crate::queue::prefetch::PrefetchTarget<S>> {
            if matches!(source, TrackSource::Opener { .. }) {
                return None;
            }
            let config = self.source_config(id, source).ok()?;
            let store = config.store().clone();
            let key = config.prefetch_key()?;
            Some(crate::queue::prefetch::PrefetchTarget { key, store, config })
        }

        /// Scope each load under the supplied bus or the queue bus.
        pub(crate) fn prepare_source(
            &self,
            id: TrackId,
            source: TrackSource<S>,
            output: &OutputSnapshot,
            observer: Box<dyn AudioObserver>,
        ) -> Result<(ResourceConfig<S>, ResourceLoad), QueueError> {
            let config = self.source_config(id, source)?;
            self.prep
                .prepare(config, output, observer)
                .map_err(QueueError::from)
        }

        fn read_cover(
            &self,
            runtime: &RuntimeHandle,
            id: TrackId,
            config: &ResourceConfig<S>,
            load: &TrackLoad,
        ) {
            let Some(cover) = config.artwork().cloned() else {
                return;
            };
            self.spawn_job(
                runtime,
                LoadJob::Cover(Box::new(CoverRead {
                    config: config.clone(),
                    cover,
                    id,
                    token: load.token().clone(),
                })),
            );
        }

        pub(crate) fn source_config(
            &self,
            id: TrackId,
            source: TrackSource<S>,
        ) -> Result<ResourceConfig<S>, QueueError> {
            let mut config = match source {
                TrackSource::Uri(url) => {
                    let src = ResourceSrc::parse(&url)
                        .map_err(|e| QueueError::InvalidUrl(format!("{url}: {e}")))?;
                    ResourceConfig::for_src(src)
                        .store(self.store.clone())
                        .maybe_downloader(self.downloader.clone())
                        .build()
                }
                TrackSource::Config(boxed) => *boxed,
                TrackSource::Opener { .. } => {
                    return Err(QueueError::Resource(
                        "caller opener has no URL config".into(),
                    ));
                }
            };
            let bus = config
                .bus()
                .unwrap_or(&self.prep.bus)
                .scoped_labeled(ScopeLabel {
                    track: Some(id),
                    ..ScopeLabel::default()
                });
            config.set_bus(bus);
            Ok(config)
        }

        pub(crate) fn start(
            &self,
            id: TrackId,
            source: TrackSource<S>,
            observer: Box<dyn AudioObserver>,
            output: &OutputSnapshot,
        ) -> Result<(ResourceLoad, TrackLoad, u64), QueueError> {
            let (config, item) = self.prepare_source(id, source, output, observer)?;
            let load = TrackLoad::new(&config)?;
            let bus = config.bus().ok_or_else(|| {
                QueueError::Resource("resource config missing per-track bus".to_owned())
            })?;
            let runtime = self.runtime.as_ref().ok_or(QueueError::NoRuntime)?;
            self.read_cover(runtime, id, &config, &load);
            self.watch_for_slow_transfer(runtime, id, bus, &load);
            self.watch_for_protocol(runtime, id, item.protocol(), &load);
            Ok((item, load, bus.id()))
        }

        fn watch_for_protocol(
            &self,
            runtime: &RuntimeHandle,
            id: TrackId,
            protocol: watch::Receiver<Option<SourceProtocol>>,
            load: &TrackLoad,
        ) {
            if protocol.borrow().is_some() {
                return;
            }
            self.spawn_job(
                runtime,
                LoadJob::Protocol {
                    id,
                    protocol,
                    watch: load.watch().clone(),
                },
            );
        }

        /// Watch the load's bus for its first slow transfer. The watch
        /// subscribes here, before the load is sent, so no `LoadSlow` slips past
        /// it, and ends with the load.
        fn watch_for_slow_transfer(
            &self,
            runtime: &RuntimeHandle,
            id: TrackId,
            bus: &EventBus,
            load: &TrackLoad,
        ) {
            self.spawn_job(
                runtime,
                LoadJob::Slow {
                    events: bus.subscribe(),
                    id,
                    watch: load.watch().clone(),
                },
            );
        }
    }

    async fn run_job<S>(job: LoadJob<S>, postbox: QueuePostbox<S>)
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        match job {
            LoadJob::Analysis(read) => run_analysis(*read, postbox).await,
            LoadJob::BeatGrid(read) => run_beat_grid(*read, postbox).await,
            LoadJob::Cover(read) => run_cover(*read, postbox).await,
            LoadJob::Protocol {
                id,
                protocol,
                watch,
            } => protocol_resolution(id, watch, protocol, postbox).await,
            LoadJob::Slow { events, id, watch } => slow_transfer(id, watch, events, postbox).await,
        }
    }

    async fn run_analysis<S>(read: AnalysisRead<S>, postbox: QueuePostbox<S>)
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let AnalysisRead {
            id,
            number,
            token,
            config,
        } = read;
        let analysis = match config
            .artifact_fetch()
            .read_configured_analysis(&token)
            .await
        {
            Ok(Some(analysis)) => Some(Arc::new(analysis)),
            Ok(None) => None,
            Err(error @ ArtifactLoadError::Cancelled { .. }) => {
                debug!(?id, %error, "the track's analysis read was cancelled");
                None
            }
            Err(error) => {
                warn!(?id, %error, "the track's analysis document was not read");
                None
            }
        };
        report(
            &postbox,
            LoadReport::Analysis {
                id,
                read: number,
                analysis,
            },
        );
    }

    async fn run_beat_grid<S>(read: BeatGridRead<S>, postbox: QueuePostbox<S>)
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let grid = read
            .config
            .artifact_fetch()
            .beat_grid(&read.source, &read.token)
            .await
            .map_err(|error| error.to_string());
        if read.token.is_cancelled() {
            return;
        }
        report(
            &postbox,
            LoadReport::BeatGrid {
                id: read.id,
                read: read.number,
                grid: grid.map(Arc::new),
            },
        );
    }

    async fn run_cover<S>(read: CoverRead<S>, postbox: QueuePostbox<S>)
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let CoverRead {
            config,
            cover,
            id,
            token,
        } = read;
        match config.artifact_fetch().load::<Cover>(&cover).await {
            Ok(cover) => report(
                &postbox,
                LoadReport::Cover {
                    id,
                    load: token,
                    cover: Arc::new(cover.into()),
                },
            ),
            Err(ArtifactLoadError::Cancelled { .. }) => {}
            Err(error) => warn!(?id, %error, "the track's cover never arrived"),
        }
    }

    fn report<S>(postbox: &QueuePostbox<S>, report: LoadReport)
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        if postbox.post(QueueCommand::Load(report)).is_err() {
            debug!("the queue is gone: dropping a load's report");
        }
    }

    async fn protocol_resolution<S>(
        id: TrackId,
        watch: CancelToken,
        mut protocol: watch::Receiver<Option<SourceProtocol>>,
        postbox: QueuePostbox<S>,
    ) where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let resolved = async {
            loop {
                if let Some(resolved) = *protocol.borrow_and_update() {
                    report(
                        &postbox,
                        LoadReport::Protocol {
                            id,
                            watch: watch.clone(),
                            protocol: resolved,
                        },
                    );
                    return;
                }
                if protocol.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            () = watch.cancelled() => {}
            () = resolved => {}
        }
    }

    /// Report the first [`DownloaderEvent::LoadSlow`] `events` delivers to the
    /// queue, which turns the track [`TrackStatus::Slow`](crate::TrackStatus::Slow),
    /// unless `watch` ends first. A quiet bus is a load still in flight, so the
    /// watch waits as long as the load lives. A `Lagged` bus dropped the oldest
    /// envelopes and keeps delivering, so the watch survives the gap; only
    /// `Closed` ends it.
    pub(super) async fn slow_transfer<S>(
        id: TrackId,
        watch: CancelToken,
        mut events: EventReceiver<DownloaderEvent>,
        postbox: QueuePostbox<S>,
    ) where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let slow = async {
            let mut reported = false;
            loop {
                match events.recv().await {
                    Ok(Envelope {
                        event: DownloaderEvent::LoadSlow { .. },
                        ..
                    }) => {
                        if !reported {
                            report(
                                &postbox,
                                LoadReport::Slow {
                                    id,
                                    watch: watch.clone(),
                                },
                            );
                            reported = true;
                        }
                    }
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                }
            }
        };
        tokio::select! {
            biased;
            () = watch.cancelled() => {}
            () = slow => {},
        }
    }
}

#[cfg(feature = "sources")]
pub(crate) use sources::Loader;

/// Whether to retry a refused open as it stands.
/// Returns `true` only for a network cause that a later ask can answer.
pub(crate) fn asks_again(refusal: &LoadRefusal) -> bool {
    match refusal {
        LoadRefusal::Open(error) => can_answer_later(error),
        LoadRefusal::Capacity { .. }
        | LoadRefusal::Cancelled
        | LoadRefusal::NoRuntime
        | LoadRefusal::Pool(_)
        | LoadRefusal::Source(_) => false,
    }
}

/// Retry only for a typed network cause that can answer later, excluding rate limits.
/// A 429 is an answer, not an outage; retrying ignores `Retry-After`.
/// The settled failure carries that hint for later callers.
/// Error chains, not messages or async bus events, decide the verdict.
/// Parser, codec, and stalled-transfer failures are never connectivity retries.
fn can_answer_later(error: &(dyn StdError + 'static)) -> bool {
    find_net_cause(error).is_some_and(|net| {
        net.can_answer_later()
            && !matches!(
                SourceFailureKind::classify(net),
                SourceFailureKind::RateLimited { .. }
            )
    })
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        io::Error,
        num::{NonZeroU16, NonZeroU64},
        pin::pin,
        task::{Context, Waker},
    };

    use kithara_assets::{AssetStore, StorageBackend};
    use kithara_audio::{AudioObserver, AudioObserverSlot};
    use kithara_command::{ChannelConfig, answering_mailbox, channel};
    use kithara_download::{DownloaderEvent, RequestId};
    use kithara_events::{EventBus, TrackId};
    use kithara_net::{Headers, NetError};
    use kithara_platform::{
        CancelToken,
        time::{Duration, WallInstant, sleep, timeout},
        tokio::runtime::Handle as RuntimeHandle,
    };
    use kithara_play::{
        AnalysisFormat, AnalysisSource, PlayWorker, PlayWorkerConfig, ResourceConfig, ResourceLoad,
        ResourcePrep, ResourceSrc, mock,
    };
    use kithara_render::{LaneProtocol, LaneStart, Open};
    use kithara_test_utils::{TestTempDir, kithara, temp_dir};
    use kithara_worker::Worker;

    use super::{LoadRefusal, Loader, asks_again, can_answer_later, sources::slow_transfer};
    use crate::{
        QueueEvent, TrackStatus,
        error::QueueError,
        loading::TrackLoad,
        queue::{QueueCommand, QueueMailbox, WorkerOwner, worker_owner},
        test_pools::{TestPools, pools},
        track::{TrackRecord, TrackSource, Tracks},
    };

    fn fixture(worker: &Worker) -> (Loader<TestPools>, QueueMailbox<TestPools>) {
        let (postbox, mailbox) = answering_mailbox();
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(
                PlayWorkerConfig::builder(pools())
                    .worker(worker.clone())
                    .build(),
            ))
            .build();
        let store = AssetStore::builder(pools())
            .backend(StorageBackend::Memory)
            .build();
        (
            Loader::new(
                prep,
                store,
                None,
                RuntimeHandle::try_current().ok(),
                postbox,
            ),
            mailbox,
        )
    }

    #[kithara::test(tokio)]
    async fn build_config_preserves_caller_supplied_config(#[by_ref] worker_owner: &WorkerOwner) {
        let (loader, _mailbox) = fixture(&worker_owner.0);
        let bus = EventBus::default();
        let mut events = bus.subscribe::<QueueEvent>();
        let supplied_store = AssetStore::builder(pools())
            .backend(StorageBackend::Memory)
            .build();
        let given = ResourceConfig::for_src(
            ResourceSrc::parse("https://example.com/a.mp3").expect("valid url"),
        )
        .store(supplied_store.clone())
        .events(bus)
        .discriminator("caller-source")
        .build();
        let source = TrackSource::Config(Box::new(given));
        let previous = loader
            .source_config(TrackId(1), source.clone())
            .expect("valid caller config");
        let (returned, _load) = loader
            .prepare_source(
                TrackId(1),
                source,
                &mock::output(None).get(),
                Box::new(AudioObserverSlot::default().relay()),
            )
            .expect("build_config should succeed");
        assert_eq!(returned.discriminator(), Some("caller-source"));
        assert!(returned.store().is_same(&supplied_store));
        assert!(!returned.store().is_same(&loader.store));
        let current = returned.bus().expect("prepared bus");
        current.publish(QueueEvent::QueueEnded);
        let meta = events.try_recv().expect("caller receives load events").meta;
        assert_eq!(meta.track, Some(TrackId(1)));
        assert_eq!(meta.origin, current.id());
        assert_ne!(meta.origin, previous.bus().expect("previous bus").id());
    }

    #[kithara::test(tokio)]
    async fn build_config_forwards_an_analysis_request(#[by_ref] worker_owner: &WorkerOwner) {
        let (loader, _mailbox) = fixture(&worker_owner.0);
        let src = ResourceSrc::parse("https://example.com/a.mp3").expect("valid url");
        let mut headers = Headers::default();
        headers.insert("X-Analysis", "token");
        let ResourceSrc::Url(url) =
            ResourceSrc::parse("https://analysis.example/a").expect("valid request url")
        else {
            panic!("expected URL source");
        };
        let request = AnalysisSource::Url {
            url,
            format: AnalysisFormat::Binary,
            headers: Some(headers),
        };
        let given = ResourceConfig::for_src(src)
            .store(AssetStore::builder(pools()).build())
            .analysis(request.clone())
            .build();
        let (returned, _load) = loader
            .prepare_source(
                TrackId(7),
                TrackSource::Config(Box::new(given)),
                &mock::output(None).get(),
                Box::new(AudioObserverSlot::default().relay()),
            )
            .expect("build_config should succeed");
        assert_eq!(
            returned.analysis(),
            Some(&request),
            "the analysis request must reach the resource untouched"
        );
    }

    #[kithara::test(tokio)]
    async fn build_config_labels_default_bus_with_track_id(#[by_ref] worker_owner: &WorkerOwner) {
        let (loader, _mailbox) = fixture(&worker_owner.0);
        let mut rx = loader.prep.bus.subscribe::<QueueEvent>();
        let (config, _load) = loader
            .prepare_source(
                TrackId(42),
                TrackSource::Uri("https://example.com/a.mp3".into()),
                &mock::output(None).get(),
                Box::new(AudioObserverSlot::default().relay()),
            )
            .expect("build_config should succeed");
        let bus = config
            .bus()
            .expect("build_config must inject a per-track bus");
        assert!(config.store().is_same(&loader.store));
        bus.publish(QueueEvent::QueueEnded);
        let envelope = rx
            .try_recv()
            .expect("scoped publish must reach the root subscriber");
        assert_eq!(envelope.meta.track, Some(TrackId(42)));
    }

    #[kithara::test(tokio)]
    async fn build_config_invalid_uri_errors(#[by_ref] worker_owner: &WorkerOwner) {
        let (loader, _mailbox) = fixture(&worker_owner.0);
        let Err(err) = loader.prepare_source(
            TrackId(1),
            TrackSource::Uri("not-a-url".into()),
            &mock::output(None).get(),
            Box::new(AudioObserverSlot::default().relay()),
        ) else {
            panic!("should reject relative path");
        };
        assert!(matches!(err, QueueError::InvalidUrl(_)));
    }

    #[kithara::test(tokio)]
    async fn cancellation_wakes_an_attempt_waiting_for_admission(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let (loader, _mailbox) = fixture(&worker_owner.0);
        let id = TrackId::allocate();
        let source: TrackSource<TestPools> = "https://example.com/pending.mp3".into();
        let mut tracks: Tracks<TestPools> = Tracks::default();
        tracks.records_mut().push(TrackRecord::new(
            id,
            "pending".into(),
            source.clone(),
            kithara_play::Position::ZERO,
        ));
        let (item, load, _) = loader
            .start(
                id,
                source,
                Box::new(AudioObserverSlot::default().relay()),
                &mock::output(None).get(),
            )
            .expect("fresh track prepares one unadmitted open");
        tracks.begin_load(id, load);
        assert!(
            tracks
                .records()
                .iter()
                .any(|record| record.id == id && record.load.is_some())
        );
        tracks.cancel_loads();
        let result = open(item).await;
        assert!(matches!(result, Err(LoadRefusal::Cancelled)));
        assert_eq!(tracks.records()[0].id, id);
        assert_eq!(tracks.records()[0].status, TrackStatus::Cancelled);
    }

    #[kithara::test(tokio)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
    async fn a_slow_watch_survives_a_bus_that_dropped_a_burst() {
        hang_tick!();
        let capacity = 4;
        let bus = EventBus::new(capacity);
        let (postbox, mut mailbox): (_, QueueMailbox<TestPools>) = answering_mailbox();
        let id = TrackId::allocate();
        let mut tracks: Tracks<TestPools> = Tracks::default();
        tracks.records_mut().push(TrackRecord::new(
            id,
            "slow".into(),
            TrackSource::Uri("https://example.com/slow.mp3".into()),
            kithara_play::Position::ZERO,
        ));
        let cancel = CancelToken::never().child();
        let config = ResourceConfig::for_src(
            ResourceSrc::parse("https://example.com/slow.mp3").expect("valid URL"),
        )
        .store(AssetStore::builder(pools()).build())
        .cancel(cancel)
        .build();
        let load = TrackLoad::new(&config).expect("track token");
        let mut watch = pin!(slow_transfer(
            id,
            load.watch().clone(),
            bus.subscribe(),
            postbox
        ));
        tracks.begin_load(id, load);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(
            watch.as_mut().poll(&mut cx).is_pending(),
            "the watch must subscribe before the burst it has to survive"
        );
        let request_id = RequestId::new(NonZeroU64::MIN);
        for _ in 0..=capacity {
            hang_tick!();
            bus.publish(DownloaderEvent::RequestStarted {
                request_id,
                wait_in_queue: Duration::ZERO,
            });
            hang_reset!();
        }
        bus.publish(DownloaderEvent::LoadSlow {
            request_id,
            elapsed: Duration::ZERO,
        });
        assert!(
            watch.as_mut().poll(&mut cx).is_pending(),
            "the watch never completes: it ends only with the resource it races"
        );
        for post in mailbox.drain() {
            hang_tick!();
            let QueueCommand::Load(report) = post.command else {
                panic!("a slow watch reports a load");
            };
            tracks.apply_report(report);
            hang_reset!();
        }
        assert_eq!(
            tracks.records()[0].status,
            TrackStatus::Slow,
            "a dropped burst must not deafen the watch to the `LoadSlow` behind it"
        );
    }

    #[kithara::test(tokio)]
    async fn a_slow_watch_waits_out_a_quiet_bus() {
        let _budget = kithara_test_utils::hang::override_timeout(Duration::from_millis(20));
        let bus = EventBus::new(4);
        let (postbox, _mailbox): (_, QueueMailbox<TestPools>) = answering_mailbox();
        let load = CancelToken::never().child();
        let mut watch = pin!(slow_transfer(
            TrackId::allocate(),
            load.clone(),
            bus.subscribe(),
            postbox
        ));
        bus.publish(DownloaderEvent::LoadSlow {
            request_id: RequestId::new(NonZeroU64::MIN),
            elapsed: Duration::ZERO,
        });
        assert!(
            timeout(Duration::from_millis(60), watch.as_mut())
                .await
                .is_err(),
            "a quiet bus is a load still in flight"
        );
        load.cancel();
        watch.await;
    }

    #[kithara::flash(io)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
    async fn open(item: ResourceLoad) -> Result<(), LoadRefusal> {
        let (_sender, inbox) = channel::<LaneProtocol>(ChannelConfig::builder().build());
        let mut opened = pin!(item.open(Duration::ZERO, LaneStart::default(), inbox,));
        loop {
            hang_tick!();
            if let Ok(result) = timeout(Duration::from_millis(10), opened.as_mut()).await {
                hang_reset!();
                return result.map(|_| ());
            }
        }
    }

    #[kithara::flash(io)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
    async fn cover_report(
        mailbox: &mut QueueMailbox<TestPools>,
        tracks: &mut Tracks<TestPools>,
        bus: &EventBus,
    ) -> TrackId {
        let deadline = WallInstant::now() + Duration::from_secs(2);
        loop {
            hang_tick!();
            for post in mailbox.drain() {
                let QueueCommand::Load(report) = post.command else {
                    panic!("cover task reports a load");
                };
                tracks.apply_report(report);
                for event in tracks.drain_events() {
                    hang_tick!();
                    let changed = match &event {
                        QueueEvent::TrackMetadataChanged { id } => Some(*id),
                        _ => None,
                    };
                    bus.publish(event);
                    hang_reset!();
                    if let Some(id) = changed {
                        hang_reset!();
                        return id;
                    }
                }
            }
            assert!(
                WallInstant::now() < deadline,
                "the current attempt's cover lands"
            );
            sleep(Duration::from_millis(1)).await;
        }
    }

    #[kithara::test(native, tokio)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
    async fn only_the_current_attempt_places_its_cover(
        #[by_ref] worker_owner: &WorkerOwner,
        temp_dir: TestTempDir,
    ) {
        let (loader, mut mailbox) = fixture(&worker_owner.0);
        let id = TrackId::allocate();
        let audio = ResourceSrc::Path(temp_dir.path().join("missing.mp3"));
        let covered = |name: &str, cover: &[u8]| -> TrackSource<TestPools> {
            ResourceConfig::for_src(audio.clone())
                .store(loader.store.clone())
                .artwork(ResourceSrc::Path(temp_dir.write(name, cover)))
                .build()
                .into()
        };
        let superseded = covered("superseded.jpg", b"superseded cover");
        let current = covered("current.jpg", b"current cover");
        let mut tracks = Tracks::default();
        tracks.records_mut().push(TrackRecord::new(
            id,
            "covered".into(),
            current.clone(),
            kithara_play::Position::ZERO,
        ));
        let bus = loader.prep.bus.clone();
        let mut events = bus.subscribe::<QueueEvent>();
        let output = mock::output(None).get();
        let observer = || Box::new(AudioObserverSlot::default().relay()) as Box<dyn AudioObserver>;
        let (first, load, _) = loader
            .start(id, superseded, observer(), &output)
            .expect("fresh load");
        tracks.begin_load(id, load);
        tracks.set_status(id, TrackStatus::Cancelled);
        assert!(matches!(open(first).await, Err(LoadRefusal::Cancelled)));
        let (second, load, _) = loader
            .start(id, current, observer(), &output)
            .expect("replacement load");
        tracks.begin_load(id, load);
        drop(tracks.drain_events());
        let changed = cover_report(&mut mailbox, &mut tracks, &bus).await;
        assert_eq!(changed, id);
        assert!(open(second).await.is_err(), "the audio is missing");
        let entry = tracks.records()[0].entry();
        assert_eq!(
            entry.metadata().artwork.as_deref().map(Vec::as_slice),
            Some(b"current cover".as_slice())
        );
        let changed = events
            .try_recv()
            .expect("the current attempt's cover lands");
        assert!(
            matches!(changed.event, QueueEvent::TrackMetadataChanged { id: changed } if changed == id)
        );
        for post in mailbox.drain() {
            if let QueueCommand::Load(report) = post.command {
                tracks.apply_report(report);
            }
        }
        for event in tracks.drain_events() {
            hang_tick!();
            bus.publish(event);
            hang_reset!();
        }
        while let Ok(envelope) = events.try_recv() {
            hang_tick!();
            assert!(
                !matches!(envelope.event, QueueEvent::TrackMetadataChanged { .. }),
                "the superseded attempt's cover landed"
            );
            hang_reset!();
        }
    }

    #[kithara::test]
    fn a_refused_host_can_answer_later() {
        let refused = NetError::RetryExhausted {
            max_retries: 3,
            source: Box::new(NetError::Status {
                status: NonZeroU16::new(503).expect("503 is not zero"),
                url: None,
                body: Some("network offline".to_string()),
                retry_after_secs: None,
            }),
        };
        assert!(can_answer_later(&Error::other(refused)));
    }

    #[kithara::test]
    fn a_rate_limit_is_not_asked_again() {
        let limited = |retry_after_secs| NetError::Status {
            status: NonZeroU16::new(429).expect("429 is not zero"),
            url: None,
            body: None,
            retry_after_secs,
        };
        assert!(!can_answer_later(&Error::other(limited(Some(30)))));
        assert!(!can_answer_later(&Error::other(limited(None))));
        let exhausted = NetError::RetryExhausted {
            max_retries: 3,
            source: Box::new(limited(Some(30))),
        };
        assert!(!can_answer_later(&Error::other(exhausted)));
    }

    #[kithara::test]
    fn a_vanished_host_can_answer_later() {
        let gone = NetError::Network("connection closed".to_string());
        assert!(can_answer_later(&Error::other(gone)));
    }

    #[kithara::test]
    fn a_stalled_transfer_is_not_asked_again() {
        let stalled = NetError::RetryExhausted {
            max_retries: 1,
            source: Box::new(NetError::Timeout),
        };
        assert!(!can_answer_later(&Error::other(stalled)));
    }

    #[kithara::test]
    fn a_missing_resource_is_not_asked_again() {
        let missing = NetError::Status {
            status: NonZeroU16::new(404).expect("404 is not zero"),
            url: None,
            body: None,
            retry_after_secs: None,
        };
        assert!(!can_answer_later(&Error::other(missing)));
    }

    #[kithara::test]
    fn a_failure_with_no_network_cause_is_not_asked_again() {
        let local = Error::other("unsupported container");
        assert!(!can_answer_later(&local));
    }

    #[kithara::test]
    fn a_cancelled_open_is_not_asked_again() {
        assert!(!asks_again(&LoadRefusal::Cancelled));
    }

    #[kithara::test]
    fn a_terminal_source_failure_is_not_asked_again() {
        use kithara_audio::{DecodeErrorKind, TrackFailureKind};

        for failure in [
            TrackFailureKind::Decode {
                kind: DecodeErrorKind::Io,
            },
            TrackFailureKind::RecreateFailed { offset: 91 },
            TrackFailureKind::SourceCancelled,
            TrackFailureKind::ChannelClosed,
            TrackFailureKind::Render,
        ] {
            assert!(!asks_again(&LoadRefusal::Source(failure)));
        }
    }
}
