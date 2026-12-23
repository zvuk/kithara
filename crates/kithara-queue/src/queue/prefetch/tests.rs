use std::{
    num::{NonZeroU16, NonZeroUsize},
    sync::atomic::AtomicU64,
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{FutureExt, StreamExt, future, stream};
use http::{Request, Response, StatusCode};
use kithara_assets::{AcquisitionResult, AssetStore, StorageBackend};
use kithara_download::{Downloader, DownloaderConfig};
use kithara_file::{File, FileConfig, FileSrc};
use kithara_net::{HttpBody, HttpClient, HttpTransport, NetError, NetOptions};
use kithara_platform::{
    time::{Duration, sleep, timeout},
    tokio::{runtime::Handle, sync::watch},
};
use kithara_stream::StreamType;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};

use super::*;
use crate::queue::{WorkerOwner, worker_owner};

const PREFIX: &[u8] = b"prefetched-prefix";
const TAIL: &[u8] = b"playback-tail";

#[derive(Clone, Copy)]
enum EndpointMode {
    Stalled,
    Unknown,
    UnknownExact,
    UnknownClean,
    Complete,
    ChunkedFull,
    Gated,
}

#[derive(Clone)]
struct Endpoint {
    mode: EndpointMode,
    requests: Arc<Mutex<Vec<(String, u64)>>>,
    received: Arc<Notify>,
    headers: watch::Sender<bool>,
}

#[async_trait]
impl HttpTransport for Endpoint {
    async fn open(&self, request: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        let from = request
            .headers()
            .get("range")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("bytes="))
            .and_then(|value| value.split_once('-'))
            .map_or(0, |(start, _)| start.parse().expect("numeric HTTP range"));
        self.requests
            .lock()
            .push((request.uri().path().to_owned(), from));
        if matches!(self.mode, EndpointMode::Gated) && request.uri().path() == "/gated.mp3" {
            self.received.notify_one();
            self.headers
                .subscribe()
                .wait_for(|released| *released)
                .await
                .expect("the endpoint holds the header gate");
        }
        if request.uri().path() == "/stalled.mp3" {
            return future::pending().await;
        }
        let prefix_len = PREFIX.len() as u64;
        let total = prefix_len + TAIL.len() as u64;
        if (matches!(
            self.mode,
            EndpointMode::Unknown | EndpointMode::UnknownClean
        ) && from == total)
            || (matches!(self.mode, EndpointMode::UnknownExact) && from == prefix_len)
        {
            return Err(NetError::Status {
                status: NonZeroU16::new(416).expect("nonzero status"),
                url: None,
                body: None,
                retry_after_secs: None,
            });
        }
        let bytes = if from == 0 { PREFIX } else { TAIL };
        let body: HttpBody = if from == 0 && matches!(self.mode, EndpointMode::Stalled) {
            Box::pin(
                stream::once(async { Ok(Bytes::from_static(PREFIX)) }).chain(stream::pending()),
            )
        } else if matches!(self.mode, EndpointMode::ChunkedFull) {
            Box::pin(stream::iter([
                Ok(Bytes::from_static(PREFIX)),
                Ok(Bytes::from_static(TAIL)),
            ]))
        } else if matches!(self.mode, EndpointMode::Complete | EndpointMode::Gated) {
            Box::pin(stream::once(async { Ok(Bytes::from_static(PREFIX)) }))
        } else if from == 0 && matches!(self.mode, EndpointMode::Unknown) {
            Box::pin(
                stream::once(async { Ok(Bytes::from_static(PREFIX)) }).chain(stream::once(async {
                    Err(NetError::Network("body disconnected".into()))
                })),
            )
        } else {
            Box::pin(stream::once(async move { Ok(Bytes::from_static(bytes)) }))
        };
        let mut response = Response::builder();
        if !matches!(
            self.mode,
            EndpointMode::Unknown
                | EndpointMode::UnknownExact
                | EndpointMode::UnknownClean
                | EndpointMode::ChunkedFull
        ) {
            let length = if matches!(self.mode, EndpointMode::Complete | EndpointMode::Gated) {
                prefix_len
            } else {
                total - from
            };
            response = response.header("content-length", length);
        }
        if matches!(self.mode, EndpointMode::ChunkedFull) {
            response = response.header("transfer-encoding", "chunked");
        }
        if matches!(self.mode, EndpointMode::Stalled) {
            response = response.header("accept-ranges", "bytes");
        }
        response = response.header("content-type", "audio/mpeg");
        if from > 0 && !matches!(self.mode, EndpointMode::ChunkedFull) {
            response = response.status(StatusCode::PARTIAL_CONTENT).header(
                "content-range",
                format!(
                    "bytes {from}-{}/{}",
                    total - 1,
                    if matches!(
                        self.mode,
                        EndpointMode::Unknown
                            | EndpointMode::UnknownExact
                            | EndpointMode::UnknownClean
                    ) {
                        "*".to_owned()
                    } else {
                        total.to_string()
                    }
                ),
            );
        }
        Ok(response.body(body).expect("mock HTTP response"))
    }
}

struct Fixture {
    endpoint: Endpoint,
    downloader: Downloader,
    store: AssetStore<TestPools>,
    cancel: CancelToken,
}

impl Fixture {
    fn new(mode: EndpointMode) -> Self {
        let cancel = CancelToken::never().child();
        let endpoint = Endpoint {
            mode,
            requests: Arc::new(Mutex::new(Vec::new())),
            received: Arc::new(Notify::default()),
            headers: watch::channel(false).0,
        };
        let client =
            HttpClient::new_with_transport(NetOptions::default(), endpoint.clone(), cancel.child());
        let downloader = Downloader::new(
            DownloaderConfig::for_client(client)
                .runtime(Handle::current())
                .build(),
        );
        let store = AssetStore::builder(pools())
            .backend(StorageBackend::Memory)
            .cancel(cancel.child())
            .build();
        Self {
            endpoint,
            downloader,
            store,
            cancel,
        }
    }

    fn source(path: &str) -> kithara_play::ResourceSrc {
        kithara_play::ResourceSrc::parse(format!("https://prefetch.invalid/{path}.mp3"))
            .expect("test URL")
    }

    fn resource(&self, path: &str) -> ResourceConfig<TestPools> {
        ResourceConfig::for_src(Self::source(path))
            .store(self.store.clone())
            .downloader(self.downloader.clone())
            .cancel(self.cancel.child())
            .build()
    }

    /// The file transport playback opens once the source's protocol is known.
    fn playback(&self, path: &str) -> FileConfig<TestPools> {
        let kithara_play::ResourceSrc::Url(url) = Self::source(path) else {
            panic!("test URL");
        };
        FileConfig::for_src(FileSrc::Remote(url))
            .store(self.store.clone())
            .maybe_downloader(Some(self.downloader.clone()))
            .maybe_cancel(Some(self.cancel.child()))
            .build()
    }

    fn target(&self, path: &str) -> PrefetchTarget<TestPools> {
        let config = self.resource(path);
        let key = config
            .prefetch_key()
            .expect("remote file transport identity");
        assert_eq!(
            self.playback(path)
                .resource_key()
                .expect("playback storage identity"),
            key,
            "playback and prefetch share one storage identity"
        );
        PrefetchTarget {
            key,
            store: self.store.clone(),
            config,
        }
    }

    fn coordinator(&self) -> PrefetchCoordinator<TestPools> {
        PrefetchCoordinator::new(Some(self.cancel.child()), Some(Handle::current()))
    }

    #[kithara::hang_watchdog]
    async fn complete(&self, key: &ResourceKey) {
        timeout(Duration::from_secs(1), async {
            while self.store.final_len(key).is_none() {
                hang_tick!();
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("handoff completes without upstream timeout");
    }

    #[kithara::hang_watchdog]
    async fn prefix(&self, key: &ResourceKey) {
        timeout(Duration::from_secs(2), async {
            while !self.store.contains_range(key, 0..PREFIX.len() as u64) {
                hang_tick!();
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("prefetch writes prefix");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[kithara::test(tokio)]
async fn stalled_prefetch_hands_off_without_duplicate_prefix_bytes() {
    let fixture = Fixture::new(EndpointMode::Stalled);
    let coordinator = fixture.coordinator();
    let target = fixture.target("handoff");
    let key = target.key.clone();
    let playback = fixture.playback("handoff");
    coordinator.update(vec![target]);
    fixture.prefix(&key).await;
    coordinator.take_over(&key);
    let source = File::<TestPools>::create(playback)
        .await
        .expect("playback attaches to the same asset");
    fixture.complete(&key).await;
    drop(source);
    assert_eq!(
        *fixture.endpoint.requests.lock(),
        vec![
            ("/handoff.mp3".into(), 0),
            ("/handoff.mp3".into(), PREFIX.len() as u64)
        ]
    );
    assert_eq!(
        fixture.store.final_len(&key),
        Some((PREFIX.len() + TAIL.len()) as u64)
    );
}

#[kithara::test(tokio)]
async fn next_prefetch_cannot_discard_the_prefix_waiting_for_playback() {
    let fixture = Fixture::new(EndpointMode::Stalled);
    let coordinator = fixture.coordinator();
    let first = fixture.target("first");
    let key = first.key.clone();
    let playback = fixture.playback("first");
    let second_key = fixture.target("second").key;
    coordinator.update(vec![first, fixture.target("second")]);
    fixture.prefix(&key).await;
    coordinator.take_over(&key);
    fixture.prefix(&second_key).await;
    assert!(fixture.store.contains_range(&key, 0..PREFIX.len() as u64));
    let source = File::<TestPools>::create(playback)
        .await
        .expect("delayed playback attaches");
    fixture.complete(&key).await;
    let offsets: Vec<_> = fixture
        .endpoint
        .requests
        .lock()
        .iter()
        .filter(|(path, _)| path == "/first.mp3")
        .map(|(_, from)| *from)
        .collect();
    assert_eq!(offsets, vec![0, PREFIX.len() as u64]);
    coordinator.release(&[]);
    drop(source);
}

#[kithara::test(tokio)]
async fn non_range_chunked_200_commits_without_a_second_request() {
    let fixture = Fixture::new(EndpointMode::ChunkedFull);
    let target = fixture.target("chunked");
    let key = target.key;
    let retained = timeout(
        Duration::from_secs(1),
        File::prefetch(fixture.playback("chunked"), fixture.cancel.child()),
    )
    .await
    .expect("chunked response completes")
    .expect("full body commits");
    assert!(retained.is_none());
    assert_eq!(
        fixture.store.final_len(&key),
        Some((PREFIX.len() + TAIL.len()) as u64)
    );
    assert_eq!(
        *fixture.endpoint.requests.lock(),
        vec![("/chunked.mp3".into(), 0)]
    );
}

#[kithara::test(tokio)]
#[case(EndpointMode::Unknown)]
#[case(EndpointMode::UnknownExact)]
#[case(EndpointMode::UnknownClean)]
async fn unknown_body_eof_continues_and_416_seals_exact_length(#[case] mode: EndpointMode) {
    let exact = matches!(mode, EndpointMode::UnknownExact);
    let fixture = Fixture::new(mode);
    let target = fixture.target("unknown");
    let key = target.key;
    if matches!(
        mode,
        EndpointMode::UnknownExact | EndpointMode::UnknownClean
    ) {
        let AcquisitionResult::Pending(attachment) = fixture
            .store
            .attach_pending_resource(&key, Arc::new(AtomicU64::new(0)), None)
            .expect("attach retained prefix")
        else {
            panic!("fresh resource must be pending");
        };
        let (_, lease, writer) = attachment.into();
        // The earlier writer saw the origin serve byte ranges, so the prefetch
        // resumes at the retained prefix instead of reading from zero.
        lease.note_serves_ranges();
        let writer = writer.expect("prefix writer");
        writer
            .epoch()
            .write_at(0, PREFIX, None)
            .current()
            .expect("current writer")
            .expect("write prefix");
        assert!(
            writer
                .epoch()
                .leave(PREFIX.len() as u64)
                .current()
                .is_some()
        );
        drop((writer, lease));
    }
    let retained = timeout(
        Duration::from_secs(1),
        File::prefetch(fixture.playback("unknown"), fixture.cancel.child()),
    )
    .await
    .expect("bounded unknown continuation")
    .expect("exact EOF");
    assert!(retained.is_none());
    let offsets: Vec<_> = fixture
        .endpoint
        .requests
        .lock()
        .iter()
        .map(|(_, from)| *from)
        .collect();
    let mut expected = if matches!(mode, EndpointMode::Unknown) {
        vec![0, PREFIX.len() as u64]
    } else {
        vec![PREFIX.len() as u64]
    };
    if !exact {
        expected.push((PREFIX.len() + TAIL.len()) as u64);
    }
    assert_eq!(offsets, expected);
    assert_eq!(
        fixture.store.final_len(&key),
        Some((PREFIX.len() + if exact { 0 } else { TAIL.len() }) as u64)
    );
}

#[kithara::test(tokio)]
async fn reordering_keeps_the_same_transfer_and_removal_cancels_it() {
    let fixture = Fixture::new(EndpointMode::Stalled);
    let coordinator = fixture.coordinator();
    let key = fixture.target("first").key;
    coordinator.update(vec![fixture.target("first"), fixture.target("second")]);
    fixture.prefix(&key).await;
    let token = coordinator
        .worker
        .state
        .lock()
        .active_job
        .as_ref()
        .expect("active prefetch")
        .cancel
        .clone();
    coordinator.update(vec![fixture.target("second"), fixture.target("first")]);
    assert!(!token.is_cancelled());
    assert_eq!(fixture.endpoint.requests.lock().len(), 1);
    coordinator.update(Vec::new());
    assert!(token.is_cancelled());
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog]
async fn eviction_does_not_retry_until_the_target_leaves_the_window() {
    let fixture = Fixture::new(EndpointMode::Complete);
    let coordinator = fixture.coordinator();
    let key = fixture.target("evicted").key;
    coordinator.update(vec![fixture.target("evicted")]);
    timeout(Duration::from_secs(2), async {
        while fixture.store.final_len(&key).is_none()
            || coordinator.worker.state.lock().active_job.is_some()
        {
            hang_tick!();
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("prefetch commits");
    fixture
        .store
        .remove_resource(&key)
        .expect("evict cached resource");
    coordinator.update(vec![fixture.target("evicted")]);
    assert!(coordinator.worker.candidate().is_none());
    assert_eq!(fixture.endpoint.requests.lock().len(), 1);
    coordinator.update(Vec::new());
    coordinator.update(vec![fixture.target("evicted")]);
    fixture.prefix(&key).await;
    assert_eq!(fixture.endpoint.requests.lock().len(), 2);
}

#[kithara::test(tokio)]
#[case::uri(false)]
#[case::configured(true)]
async fn uncached_sources_enter_loading_before_cache_completion(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] configured: bool,
) {
    use kithara_events::TrackId;
    use kithara_play::{Player, Position};

    use crate::{QueueCommand, TrackSource, TrackStatus, Transition, queue::mock};

    let fixture = Fixture::new(EndpointMode::Stalled);
    let (mut queue, mut rig, directory) = mock::queue_with_load_settings(
        &worker_owner.0,
        NonZeroUsize::new(1).expect("one background load"),
        false,
    );
    let first = TrackId::allocate();
    let second = TrackId::allocate();
    let distant = TrackId::allocate();
    for (id, path) in [(first, "first"), (second, "second"), (distant, "distant")] {
        let source = if configured {
            TrackSource::Config(Box::new(fixture.resource(path)))
        } else {
            TrackSource::Uri(format!("https://prefetch.invalid/{path}.mp3"))
        };
        let target = queue
            .loader
            .as_ref()
            .expect("loader")
            .prefetch_target(id, source.clone())
            .expect("remote prefetch target");
        assert_eq!(target.store.final_len(&target.key), None);
        mock::with_outbox(&mut queue, &mut rig, |queue, out| {
            Player::apply(
                queue,
                QueueCommand::Append {
                    id,
                    position: Position::ZERO,
                    source,
                },
                out,
            )
            .expect("append uncached source");
        });
        assert_eq!(target.store.final_len(&target.key), None);
    }
    for id in [first, second] {
        assert_eq!(
            queue.track(id).expect("queued track").status,
            TrackStatus::Loading
        );
    }
    assert_eq!(queue.active.parked_len(), 1);
    assert_eq!(
        queue.track(distant).expect("distant track").status,
        TrackStatus::Pending
    );
    mock::with_outbox(&mut queue, &mut rig, |queue, out| {
        Player::apply(
            queue,
            QueueCommand::Select {
                id: distant,
                transition: Transition::None,
            },
            out,
        )
        .expect("selection bypasses saturated background admission");
    });
    assert_eq!(
        queue.track(distant).expect("selected track").status,
        TrackStatus::Loading
    );
    drop((queue, rig));
    directory.finish().await;
}

#[kithara::test(tokio)]
#[case(false)]
#[case(true)]
async fn next_and_select_cancel_inflight_prefetch_and_preserve_its_prefix(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] select: bool,
) {
    use kithara_command::When;
    use kithara_events::TrackId;
    use kithara_play::Player;

    use crate::{QueueCommand, TrackSource, Transition, queue::mock};

    let fixture = Fixture::new(EndpointMode::Stalled);
    let (mut queue, first, _second, mut rig, directory) =
        mock::selected(&worker_owner.0, mock::FixtureSource::Synthetic).await;
    queue.config.max_concurrent_loads = NonZeroUsize::new(1).expect("one background load");
    assert_eq!(queue.active.parked_len(), 1);
    let selected = TrackId::allocate();
    mock::with_outbox(&mut queue, &mut rig, |queue, out| {
        Player::apply(
            queue,
            QueueCommand::Insert {
                id: selected,
                after: Some(first),
                source: TrackSource::Config(Box::new(fixture.resource("selected"))),
            },
            out,
        )
        .expect("insert remote target behind the current track");
    });
    let target = fixture.target("selected");
    fixture.prefix(&target.key).await;
    let cancel = queue
        .loader
        .as_ref()
        .expect("loader")
        .prefetch
        .worker
        .state
        .lock()
        .active_job
        .as_ref()
        .expect("inflight prefetch")
        .cancel
        .clone();
    let command = if select {
        QueueCommand::Select {
            id: selected,
            transition: Transition::None,
        }
    } else {
        QueueCommand::Next {
            transition: Transition::None,
            at: When::Next,
        }
    };
    mock::with_outbox(&mut queue, &mut rig, |queue, out| {
        Player::apply(queue, command, out).expect("select prefetched target");
    });
    assert!(cancel.is_cancelled(), "selection cancels I/O synchronously");
    let source = File::<TestPools>::create(fixture.playback("selected"))
        .await
        .expect("selected file attaches");
    fixture.complete(&target.key).await;
    assert_eq!(
        *fixture.endpoint.requests.lock(),
        vec![
            ("/selected.mp3".into(), 0),
            ("/selected.mp3".into(), PREFIX.len() as u64)
        ]
    );
    drop((source, queue, rig));
    directory.finish().await;
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog]
async fn parent_shutdown_settles_a_stalled_job_and_empty_targets_never_spawn() {
    let fixture = Fixture::new(EndpointMode::Stalled);
    let coordinator = fixture.coordinator();
    coordinator.update(Vec::new());
    assert!(!coordinator.worker.state.lock().started);
    let key = fixture.target("shutdown").key;
    coordinator.update(vec![fixture.target("shutdown")]);
    fixture.prefix(&key).await;
    fixture.cancel.cancel();
    timeout(Duration::from_secs(1), async {
        while coordinator.worker.state.lock().active_job.is_some() {
            hang_tick!();
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("parent cancellation releases the stalled job");
}

/// The worker starts one speculative prefetch at a time.
/// A takeover moves a stalled probe out of the worker until release.
#[kithara::test(tokio)]
#[kithara::hang_watchdog]
async fn a_stalled_probe_does_not_hold_the_prefetch_worker() {
    let fixture = Fixture::new(EndpointMode::Complete);
    let coordinator = fixture.coordinator();
    coordinator.update(vec![fixture.target("stalled")]);
    timeout(Duration::from_secs(1), async {
        while fixture.endpoint.requests.lock().is_empty() {
            hang_tick!();
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the stalled target is probed");
    let cancel = coordinator
        .worker
        .state
        .lock()
        .active_job
        .as_ref()
        .expect("the unanswered probe is active")
        .cancel
        .clone();
    coordinator.take_over(&fixture.target("stalled").key);
    assert!(!cancel.is_cancelled(), "the transferred probe stays live");
    timeout(Duration::from_secs(1), async {
        while coordinator.worker.state.lock().active_job.is_some() {
            hang_tick!();
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("transferring a stalled probe releases the worker");
    let complete = fixture.target("complete");
    let key = complete.key.clone();
    coordinator.update(vec![complete]);
    fixture.complete(&key).await;
    coordinator.release(&[]);
    assert!(
        cancel.is_cancelled(),
        "release cancels the transferred probe"
    );
}

#[kithara::test(tokio)]
async fn takeover_during_unlocked_probe_rejects_the_stale_generation() {
    let fixture = Fixture::new(EndpointMode::Complete);
    let coordinator = PrefetchCoordinator::new(Some(fixture.cancel.child()), None);
    let key = fixture.target("racing").key;
    coordinator.update(vec![fixture.target("racing")]);
    let candidate = coordinator
        .worker
        .candidate()
        .expect("candidate before probe");
    coordinator.take_over(&key);
    assert!(
        coordinator
            .worker
            .claim(&key, candidate.generation, false, &fixture.store)
            .is_none()
    );
    assert!(fixture.endpoint.requests.lock().is_empty());
    assert!(coordinator.worker.state.lock().active_job.is_none());
}

#[kithara::test(tokio)]
async fn unchanged_prefetch_targets_do_not_notify_the_worker() {
    let fixture = Fixture::new(EndpointMode::Complete);
    let coordinator = PrefetchCoordinator::new(Some(fixture.cancel.child()), None);
    coordinator.update(vec![fixture.target("quiet")]);
    coordinator.worker.wake.notified().await;
    coordinator.update(vec![fixture.target("quiet")]);
    assert!(coordinator.worker.wake.notified().now_or_never().is_none());
}

#[kithara::test(tokio)]
async fn releasing_a_taken_target_keeps_identical_updates_live() {
    let fixture = Fixture::new(EndpointMode::Complete);
    let coordinator = PrefetchCoordinator::new(Some(fixture.cancel.child()), None);
    let key = fixture.target("released").key;
    coordinator.update(vec![fixture.target("released")]);
    coordinator.worker.wake.notified().await;
    coordinator.take_over(&key);
    coordinator.worker.wake.notified().await;
    assert!(coordinator.worker.candidate().is_none());
    coordinator.release(&[]);
    coordinator.update(vec![fixture.target("released")]);
    assert!(coordinator.worker.wake.notified().now_or_never().is_some());
    assert_eq!(
        coordinator
            .worker
            .candidate()
            .expect("released candidate")
            .target
            .key,
        key
    );
}

/// Selection after the request reaches the server must keep the unanswered
/// probe alive. Playback joins that request instead of issuing another GET.
#[kithara::test(tokio)]
async fn takeover_before_headers_preserves_the_initial_request() {
    let fixture = Fixture::new(EndpointMode::Gated);
    let coordinator = fixture.coordinator();
    let target = fixture.target("gated");
    let key = target.key.clone();
    coordinator.update(vec![target]);
    fixture.endpoint.received.notified().await;
    coordinator.take_over(&key);
    fixture.endpoint.headers.send_replace(true);
    let lease = fixture
        .resource("gated")
        .prefetch(fixture.cancel.child())
        .await
        .expect("playback joins the in-flight probe");
    assert_eq!(
        *fixture.endpoint.requests.lock(),
        vec![("/gated.mp3".into(), 0)]
    );
    drop(lease);
}

/// A released transfer can finish after a later handoff of the same key.
/// Its empty result must not discard the later handoff's retained lease.
#[kithara::test(tokio)]
async fn a_retired_transfer_cannot_replace_a_later_handoff_lease() {
    let fixture = Fixture::new(EndpointMode::Complete);
    let coordinator = fixture.coordinator();
    let key = fixture.target("retired").key;
    let AcquisitionResult::Pending(attachment) = fixture
        .store
        .attach_pending_resource(&key, Arc::new(AtomicU64::new(0)), None)
        .expect("a pending handoff")
    else {
        panic!("the fresh resource is pending");
    };
    let (_, lease, writer) = attachment.into();
    coordinator.worker.state.lock().taken_set.push_back(Taken {
        key: key.clone(),
        lease: Some(lease),
        generation: Some(2),
        cancel: None,
    });
    coordinator
        .worker
        .prefetch(key, 1, fixture.resource("retired"), fixture.cancel.child())
        .await;
    assert!(coordinator.worker.state.lock().taken_set[0].lease.is_some());
    assert!(fixture.endpoint.requests.lock().is_empty());
    drop(writer);
}

#[kithara::test(tokio)]
async fn prefetched_download_events_reach_the_queue_bus(#[by_ref] worker_owner: &WorkerOwner) {
    use kithara_download::DownloaderEvent;
    use kithara_events::TrackId;

    use crate::{TrackSource, queue::mock};

    let fixture = Fixture::new(EndpointMode::Complete);
    let (queue, rig, directory) = mock::queue_with_load_settings(
        &worker_owner.0,
        NonZeroUsize::new(1).expect("one background load"),
        false,
    );
    let mut rx = queue.subscribe::<DownloaderEvent>();
    let id = TrackId::allocate();
    let target = queue
        .loader
        .as_ref()
        .expect("loader")
        .prefetch_target(
            id,
            TrackSource::Config(Box::new(fixture.resource("observed"))),
        )
        .expect("remote prefetch target");
    let lease = target
        .config
        .prefetch(fixture.cancel.child())
        .await
        .expect("prefetch completes");
    assert!(lease.is_some());
    timeout(Duration::from_secs(2), async {
        let mut first_byte = false;
        let mut completed_bytes = 0;
        while !first_byte || completed_bytes == 0 {
            let envelope = rx.recv().await.expect("queue bus remains open");
            assert_eq!(envelope.meta.track, Some(id));
            match envelope.event {
                DownloaderEvent::FirstByte { status: 200, .. } => first_byte = true,
                DownloaderEvent::RequestCompleted {
                    bytes_transferred,
                    ..
                } => completed_bytes = bytes_transferred,
                _ => {}
            }
        }
        assert_eq!(completed_bytes, PREFIX.len() as u64);
    })
    .await
    .expect("prefetch download events reach the queue subscriber");
    assert_eq!(fixture.endpoint.requests.lock().len(), 1);
    drop((lease, queue, rig));
    directory.finish().await;
}
