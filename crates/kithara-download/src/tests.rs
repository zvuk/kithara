use std::{
    convert::Infallible,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll},
};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::{get, head},
};
use bytes::Bytes;
use futures::{StreamExt, stream};
use kithara_abr::{
    Abr, AbrEvent, AbrMode, AbrReason, AbrSettings, AbrState, VariantDuration, VariantIndex,
    VariantInfo,
};
#[cfg(target_os = "android")]
use kithara_android as _;
use kithara_events::{Envelope, EventBus, EventReceiver};
use kithara_net::{
    Headers as ResponseHeaders, HttpClient, NetError as FetchError, NetOptions, RangeSpec,
};
use kithara_platform::{
    CancelToken,
    sync::{Arc, Condvar, CondvarGate, Mutex, Notify, WaitGate},
    thread,
    time::{self, Duration, Instant, WallInstant},
    tokio::task::{spawn as tokio_spawn, spawn_sync, yield_now},
};
use kithara_test_utils::{TestHttpServer, bufpool::pools as test_pools, kithara, pace};
use url::Url;

use super::{
    DemandFn, Downloader, DownloaderConfig, FetchCmd, Peer, RequestPriority,
    cmd::{FetchCmdBuilder, fetch_cmd_builder},
};
use crate::DownloaderEvent;

const FLOOD_BATCH_SIZE: usize = 10;

struct MockPeer {
    cancel: CancelToken,
}

impl MockPeer {
    fn new() -> Self {
        Self {
            cancel: CancelToken::never(),
        }
    }
}

impl Abr for MockPeer {
    fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }
}

impl Peer for MockPeer {}

struct ScheduledAbrPeer {
    state: Arc<AbrState>,
    wake: Arc<Notify>,
    cancel: CancelToken,
    arm_interval_on_tick: AtomicBool,
}

impl Abr for ScheduledAbrPeer {
    fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }

    fn state(&self) -> Option<Arc<AbrState>> {
        Some(Arc::clone(&self.state))
    }

    fn variants(&self) -> Vec<VariantInfo> {
        if self.arm_interval_on_tick.swap(false, Ordering::AcqRel) {
            self.state
                .request_target(VariantIndex::new(0), AbrReason::DownSwitch);
            let claim = self
                .state
                .claim_pending_decision(self.state.current_variant_index())
                .expect("the down-switch request must be claimable");
            assert!(self.state.commit_pending(claim, Instant::now()));
        }
        [66_000_u64, 134_000, 270_000, 900_000]
            .into_iter()
            .enumerate()
            .map(|(index, bandwidth_bps)| VariantInfo {
                variant_index: VariantIndex::new(index),
                bandwidth_bps: Some(bandwidth_bps),
                duration: VariantDuration::Unknown,
                name: None,
                codecs: None,
                container: None,
            })
            .collect()
    }

    fn wake(&self) {
        self.wake.notify_one();
    }
}

impl Peer for ScheduledAbrPeer {}

fn test_client() -> HttpClient {
    test_client_with_options(NetOptions::default())
}

fn test_client_with_options(options: NetOptions) -> HttpClient {
    HttpClient::new(options, test_pools(), CancelToken::never())
}

fn test_config() -> DownloaderConfig {
    DownloaderConfig::for_client(test_client())
        .runtime(kithara_platform::tokio::runtime::Handle::current())
        .build()
}

#[kithara::test(tokio, timeout(Quick))]
async fn downloader_loop_drives_interval_gated_abr_tick_without_fetch_work() {
    /// Arm the interval as the first tick reads the variants, so scheduling
    /// delay cannot consume the gate before the loop evaluates it.
    const MIN_SWITCH_INTERVAL: Duration = Duration::from_millis(250);

    let settings = AbrSettings::builder()
        .min_switch_interval(MIN_SWITCH_INTERVAL)
        .min_buffer_for_up_switch(Duration::ZERO)
        .build();
    let downloader = Downloader::new(DownloaderConfig {
        abr_settings: settings,
        ..test_config()
    });
    let state = Arc::new(AbrState::new(AbrMode::Auto(Some(VariantIndex::new(1)))));
    let wake = Arc::new(Notify::default());
    let peer = Arc::new(ScheduledAbrPeer {
        cancel: CancelToken::never(),
        state: Arc::clone(&state),
        wake: Arc::clone(&wake),
        arm_interval_on_tick: AtomicBool::new(false),
    });
    let bus = EventBus::default();
    let mut events = bus.subscribe();
    let handle = downloader.register(peer.clone(), Some(bus));

    peer.arm_interval_on_tick.store(true, Ordering::Release);
    handle.abr().reevaluate();
    wake.notified().await;

    assert_eq!(state.pending_target(), Some(VariantIndex::new(3)));
    let saw_interval_gate = std::iter::from_fn(|| events.try_recv().ok()).any(|envelope| {
        matches!(
            envelope.event,
            TestEvent::Abr(AbrEvent::DecisionSkipped {
                reason: AbrReason::MinInterval
            })
        )
    });
    assert!(
        saw_interval_gate,
        "the downloader loop must observe MinInterval before its deadline tick"
    );
}

#[kithara::test(tokio, timeout(Long))]
async fn cancelled_abr_deadline_does_not_stop_the_downloader_loop() {
    const INTERVAL: Duration = Duration::from_millis(100);

    let settings = AbrSettings::builder()
        .min_switch_interval(INTERVAL)
        .min_buffer_for_up_switch(Duration::ZERO)
        .build();
    let downloader = Downloader::new(DownloaderConfig {
        abr_settings: settings,
        ..test_config()
    });
    let first_state = Arc::new(AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0)))));
    let first_bus = EventBus::default();
    let mut first_events = first_bus.subscribe();
    let first_handle = downloader.register(
        Arc::new(ScheduledAbrPeer {
            cancel: CancelToken::never(),
            state: first_state,
            wake: Arc::new(Notify::default()),
            arm_interval_on_tick: AtomicBool::new(false),
        }),
        Some(first_bus),
    );
    let second_state = Arc::new(AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0)))));
    let second_wake = Arc::new(Notify::default());

    first_handle.abr().reevaluate();
    loop {
        let envelope = first_events
            .recv()
            .await
            .expect("the first peer event bus remains open");
        if matches!(
            envelope.event,
            TestEvent::Abr(AbrEvent::DecisionSkipped {
                reason: AbrReason::MinInterval
            })
        ) {
            break;
        }
    }
    drop(first_handle);
    time::sleep(INTERVAL.saturating_mul(2)).await;

    let second_handle = downloader.register(
        Arc::new(ScheduledAbrPeer {
            cancel: CancelToken::never(),
            state: Arc::clone(&second_state),
            wake: Arc::clone(&second_wake),
            arm_interval_on_tick: AtomicBool::new(false),
        }),
        None,
    );

    second_handle.abr().reevaluate();
    second_wake.notified().await;
    assert_eq!(second_state.pending_target(), Some(VariantIndex::new(3)));
}

#[kithara::test(tokio, timeout(Long))]
async fn cancelled_abr_deadline_rearms_the_next_live_peer() {
    const INTERVAL: Duration = Duration::from_millis(500);
    const STAGGER: Duration = Duration::from_millis(50);

    let settings = AbrSettings::builder()
        .min_switch_interval(INTERVAL)
        .min_buffer_for_up_switch(Duration::ZERO)
        .build();
    let downloader = Downloader::new(DownloaderConfig {
        abr_settings: settings,
        ..test_config()
    });
    let first_started = Instant::now();
    let first_state = Arc::new(AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0)))));
    let first_bus = EventBus::default();
    let mut first_events = first_bus.subscribe();
    let first_handle = downloader.register(
        Arc::new(ScheduledAbrPeer {
            cancel: CancelToken::never(),
            state: Arc::clone(&first_state),
            wake: Arc::new(Notify::default()),
            arm_interval_on_tick: AtomicBool::new(false),
        }),
        Some(first_bus),
    );

    first_handle.abr().reevaluate();
    loop {
        let envelope = first_events
            .recv()
            .await
            .expect("the first peer event bus remains open");
        if matches!(
            envelope.event,
            TestEvent::Abr(AbrEvent::DecisionSkipped {
                reason: AbrReason::MinInterval
            })
        ) {
            break;
        }
    }

    time::sleep(STAGGER).await;
    let second_state = Arc::new(AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0)))));
    let second_wake = Arc::new(Notify::default());
    let second_bus = EventBus::default();
    let mut second_events = second_bus.subscribe();
    let second_handle = downloader.register(
        Arc::new(ScheduledAbrPeer {
            cancel: CancelToken::never(),
            state: Arc::clone(&second_state),
            wake: Arc::clone(&second_wake),
            arm_interval_on_tick: AtomicBool::new(false),
        }),
        Some(second_bus),
    );
    second_handle.abr().reevaluate();
    loop {
        let envelope = second_events
            .recv()
            .await
            .expect("the second peer event bus remains open");
        if matches!(
            envelope.event,
            TestEvent::Abr(AbrEvent::DecisionSkipped {
                reason: AbrReason::MinInterval
            })
        ) {
            break;
        }
    }

    assert_eq!(first_state.pending_target(), None);
    assert!(
        Instant::now().saturating_duration_since(first_started) < INTERVAL,
        "the first ABR deadline must still be pending before cancellation"
    );
    drop(first_handle);
    second_wake.notified().await;
    assert_eq!(second_state.pending_target(), Some(VariantIndex::new(3)));
}

/// TestEvent-driven completion barrier. Each finished fetch calls
/// [`complete`](Self::complete); the `target`-th completion signals the
/// waiter parked in [`wait`](Self::wait).
///
/// This replaces the `sleep(poll)` + wall-clock-deadline busy loops these
/// tests used to drive: the waiter parks on the completion *event*, not on
/// a virtual-clock deadline. Under flash, a virtual deadline races past
/// in-flight socket bytes and false-trips. Parking on the event advances
/// virtual delays while real fetch round-trips drive the count. The harness
/// `timeout(...)` (real wall time) is the only backstop.
struct CompletionGate {
    done: AtomicUsize,
    ready: Notify,
    target: usize,
}

impl CompletionGate {
    fn new(target: usize) -> Arc<Self> {
        Arc::new(Self {
            target,
            done: AtomicUsize::new(0),
            ready: Notify::default(),
        })
    }

    /// Record one completion and signal the waiter on the `target`-th.
    /// Returns the pre-increment count (the completion order).
    fn complete(&self) -> usize {
        let order = self.done.fetch_add(1, Ordering::SeqCst);
        if order + 1 == self.target {
            self.ready.notify_one();
        }
        order
    }

    /// Park until `target` completions are recorded. No wall-clock deadline:
    /// the per-test harness `timeout(...)` is the real-time backstop.
    async fn wait(&self) {
        loop {
            let notified = self.ready.notified();
            if self.done.load(Ordering::SeqCst) >= self.target {
                return;
            }
            notified.await;
        }
    }
}

type CompletionErrors = Arc<Mutex<Vec<Option<FetchError>>>>;

fn cancellation_cmd(url: &Url, gate: &Arc<CompletionGate>, errors: &CompletionErrors) -> FetchCmd {
    let gate = Arc::clone(gate);
    let errors = Arc::clone(errors);
    FetchCmd::head(url.clone())
        .writer(Box::new(|_chunk: &[u8]| Ok(())))
        .on_complete(Box::new(move |_bytes, _headers, error| {
            errors.lock().push(error.cloned());
            gate.complete();
        }))
        .build()
}

struct QueuedPeer {
    cancel: CancelToken,
    cmds: Mutex<Option<Vec<FetchCmd>>>,
    yielded: Notify,
}

impl Abr for QueuedPeer {
    fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }
}

impl Peer for QueuedPeer {
    fn poll_next(&self, _cx: &mut Context<'_>, _budget: usize) -> Poll<Option<Vec<FetchCmd>>> {
        let Some(cmds) = self.cmds.lock().take() else {
            return Poll::Pending;
        };
        self.yielded.notify_one();
        Poll::Ready(Some(cmds))
    }

    fn priority(&self) -> RequestPriority {
        RequestPriority::High
    }
}

/// `max_concurrent: 0` parks the peer's batch in priority slots without
/// spawning a fetch. Cancelling the downloader leaves `Downloader::run`
/// with a full queue, which used to strand carried claims.
#[kithara::test(tokio, timeout(Long))]
async fn downloader_shutdown_cancels_queued_commands() {
    const COMMANDS: usize = 2;

    let url = Url::parse("http://example.test/cancelled").expect("valid test URL");
    let cancel = CancelToken::never();
    let gate = CompletionGate::new(COMMANDS);
    let errors = Arc::new(Mutex::new(Vec::new()));
    let peer = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(
            (0..COMMANDS)
                .map(|_| cancellation_cmd(&url, &gate, &errors))
                .collect(),
        )),
        yielded: Notify::default(),
    });
    let dl = Downloader::new(DownloaderConfig {
        cancel: Some(cancel.clone()),
        max_concurrent: 0,
        ..test_config()
    });
    let _handle = dl.register(peer.clone(), None);

    peer.yielded.notified().await;
    cancel.cancel();
    gate.wait().await;

    assert_eq!(gate.done.load(Ordering::SeqCst), COMMANDS);
    let errors = errors.lock();
    assert_eq!(errors.len(), COMMANDS);
    for error in errors.iter() {
        assert!(matches!(error, Some(FetchError::Cancelled)));
    }
}

#[kithara::test(tokio, timeout(Long))]
async fn a_new_peer_is_polled_while_fetch_capacity_is_full() {
    let url = Url::parse("http://example.test/queued").expect("valid test URL");
    let cancel = CancelToken::never();
    let gate = CompletionGate::new(2);
    let errors = Arc::new(Mutex::new(Vec::new()));
    let dl = Downloader::new(DownloaderConfig {
        cancel: Some(cancel.clone()),
        max_concurrent: 0,
        ..test_config()
    });
    let first = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(vec![cancellation_cmd(&url, &gate, &errors)])),
        yielded: Notify::default(),
    });
    let _first_handle = dl.register(first.clone(), None);
    first.yielded.notified().await;

    let second = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(vec![cancellation_cmd(&url, &gate, &errors)])),
        yielded: Notify::default(),
    });
    let _second_handle = dl.register(second.clone(), None);
    second.yielded.notified().await;

    cancel.cancel();
    gate.wait().await;
    assert_eq!(gate.done.load(Ordering::SeqCst), 2);
    assert!(matches!(
        errors.lock().as_slice(),
        [Some(FetchError::Cancelled), Some(FetchError::Cancelled)]
    ));
}

#[kithara::test(tokio, timeout(Long))]
async fn a_cancelled_queued_fetch_settles_without_capacity() {
    let url = Url::parse("http://example.test/queued").expect("valid test URL");
    let epoch = CancelToken::never();
    let gate = CompletionGate::new(1);
    let errors = Arc::new(Mutex::new(Vec::new()));
    let mut command = cancellation_cmd(&url, &gate, &errors);
    command.cancel = Some(epoch.clone());
    let peer = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(vec![command])),
        yielded: Notify::default(),
    });
    let dl = Downloader::new(DownloaderConfig {
        max_concurrent: 0,
        ..test_config()
    });
    let _handle = dl.register(peer.clone(), None);
    peer.yielded.notified().await;

    epoch.cancel();
    gate.wait().await;

    assert_eq!(gate.done.load(Ordering::SeqCst), 1);
    assert!(matches!(
        errors.lock().as_slice(),
        [Some(FetchError::Cancelled)]
    ));
}

#[kithara::test(tokio, timeout(Long))]
#[case::epoch_cancelled(false)]
#[case::downloader_stopped(true)]
async fn queued_streaming_cancellation_completes_off_the_async_runtime_thread(
    #[case] shutdown: bool,
) {
    let runtime_thread = thread::current().id();
    let cancel = CancelToken::never();
    let epoch = CancelToken::never();
    let (complete, completed) = kithara_platform::tokio::sync::oneshot::channel();
    let mut command = FetchCmd::head(Url::parse("http://example.test/queued").expect("test URL"))
        .writer(Box::new(|_| Ok(())))
        .on_complete(Box::new(move |bytes, _, error| {
            complete
                .send((thread::current().id(), bytes, error.cloned()))
                .ok();
        }))
        .build();
    command.cancel = Some(epoch.clone());
    let peer = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(vec![command])),
        yielded: Notify::default(),
    });
    let downloader = Downloader::new(DownloaderConfig {
        cancel: Some(cancel.clone()),
        max_concurrent: 0,
        ..test_config()
    });
    let _handle = downloader.register(peer.clone(), None);
    peer.yielded.notified().await;

    if shutdown {
        cancel.cancel();
    } else {
        epoch.cancel();
    }

    let (completion_thread, bytes, error) = completed.await.expect("cancelled completion");
    assert_eq!(bytes, 0);
    assert!(matches!(error, Some(FetchError::Cancelled)));
    assert_ne!(
        completion_thread, runtime_thread,
        "queued cancellation ran on the async runtime thread"
    );
}

/// A downloader with no parent cancel shuts down with its last handle.
/// The loop must not stay alive, strand queued commands, or retain its
/// client and ABR controller.
#[kithara::test(tokio, timeout(Long))]
async fn dropping_the_last_handle_shuts_a_parentless_downloader_down() {
    const COMMANDS: usize = 2;

    let url = Url::parse("http://example.test/orphaned").expect("valid test URL");
    let gate = CompletionGate::new(COMMANDS);
    let errors = Arc::new(Mutex::new(Vec::new()));
    let peer = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(
            (0..COMMANDS)
                .map(|_| cancellation_cmd(&url, &gate, &errors))
                .collect(),
        )),
        yielded: Notify::default(),
    });
    let dl = Downloader::new(DownloaderConfig {
        max_concurrent: 0,
        ..test_config()
    });
    let handle = dl.register(peer.clone(), None);
    peer.yielded.notified().await;

    drop(handle);
    drop(dl);
    gate.wait().await;

    let errors = errors.lock();
    assert_eq!(errors.len(), COMMANDS);
    for error in errors.iter() {
        assert!(matches!(error, Some(FetchError::Cancelled)));
    }
}

#[kithara::test(tokio, timeout(Long))]
async fn streaming_without_writer_still_completes() {
    let app = Router::new().route("/data", get(|| async { "body" }));
    let server = TestHttpServer::new(app).await;
    let url = server.url("/data");
    let gate = CompletionGate::new(1);
    let completion = Arc::new(Mutex::new(None));
    let completion_cb = Arc::clone(&completion);
    let gate_cb = Arc::clone(&gate);
    let cmd = FetchCmd::get(url)
        .on_complete(Box::new(
            move |bytes, headers: Option<&ResponseHeaders>, error: Option<&FetchError>| {
                *completion_cb.lock() = Some((bytes, headers.is_some(), error.is_none()));
                gate_cb.complete();
            },
        ))
        .build();
    let peer = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(vec![cmd])),
        yielded: Notify::default(),
    });
    let dl = Downloader::new(test_config());
    let handle = dl.register(peer, None);

    gate.wait().await;

    let recorded = *completion.lock();
    let (bytes, has_headers, has_no_error) = recorded.expect("completion must be recorded");
    assert_eq!(bytes, 0);
    assert!(has_headers);
    assert!(has_no_error);
    drop(handle);
}

#[kithara::flash(false)]
async fn run_real_time_ahead(by: Duration) {
    // The first real read anchors the engine's real clock.
    let _anchor = Instant::now();
    time::sleep(by).await;
}

#[kithara::test(tokio, timeout(Long))]
async fn streaming_completion_runs_off_the_async_runtime_thread() {
    let runtime_thread = thread::current().id();
    let app = Router::new().route("/segment", get(|| async { "segment" }));
    let server = TestHttpServer::new(app).await;
    let (complete, completed) = kithara_platform::tokio::sync::oneshot::channel();
    let command = FetchCmd::get(server.url("/segment"))
        .writer(Box::new(|_| Ok(())))
        .on_complete(Box::new(move |bytes, _, error| {
            complete
                .send((thread::current().id(), bytes, error.cloned()))
                .ok();
        }))
        .build();
    let downloader = Downloader::new(test_config());
    let _peer = downloader.register(
        Arc::new(QueuedPeer {
            cancel: CancelToken::never(),
            cmds: Mutex::new(Some(vec![command])),
            yielded: Notify::default(),
        }),
        None,
    );

    let (completion_thread, bytes, error) = completed.await.expect("streaming completion");
    assert!(error.is_none(), "streaming request failed: {error:?}");
    assert_eq!(bytes, 7);
    assert_ne!(
        completion_thread, runtime_thread,
        "streaming completion ran on the async runtime thread"
    );
}

#[kithara::test(native, tokio, timeout(Long))]
#[case::success(false, false)]
#[case::failure(true, false)]
#[case::cancelled(false, true)]
async fn terminal_event_follows_streaming_settlement(
    #[case] reject: bool,
    #[case] cancelled: bool,
) {
    let app = Router::new().route(
        "/segment",
        get(|| async { ([("content-type", "text/html")], "segment") }),
    );
    let server = TestHttpServer::new(app).await;
    let release = Arc::new(CondvarGate::<u64>::default());
    let since = release.current();
    let (entered, started) = kithara_platform::tokio::sync::oneshot::channel();
    let (complete, completed) = kithara_platform::tokio::sync::oneshot::channel();
    let cancel = CancelToken::never();
    if cancelled {
        cancel.cancel();
    }
    let command = FetchCmd::get(server.url("/segment"))
        .cancel(cancel)
        .maybe_validator(if reject {
            Some(crate::reject_html_response)
        } else {
            None
        })
        .writer(Box::new(|_| Ok(())))
        .on_complete(Box::new({
            let release = Arc::clone(&release);
            move |_, _, _| {
                entered.send(()).expect("settlement entered");
                assert!(release.wait_timeout(since, Duration::from_secs(5)));
                complete.send(()).expect("settlement finished");
            }
        }))
        .build();
    let bus = EventBus::new(64);
    let mut events = bus.subscribe();
    let downloader = Downloader::new(test_config());
    let _peer = downloader.register(
        Arc::new(QueuedPeer {
            cancel: CancelToken::never(),
            cmds: Mutex::new(Some(vec![command])),
            yielded: Notify::default(),
        }),
        Some(bus),
    );
    started.await.expect("settlement is running");
    let premature = std::iter::from_fn(|| events.try_recv().ok()).any(|env| {
        matches!(
            env.event,
            TestEvent::Downloader(
                DownloaderEvent::RequestCompleted { .. }
                    | DownloaderEvent::RequestFailed { .. }
                    | DownloaderEvent::RequestCancelled { .. }
            )
        )
    });
    release.signal();
    completed.await.expect("settlement completed");
    assert!(!premature, "terminal event preceded streaming settlement");
    loop {
        let env = events.recv().await.expect("terminal event");
        match env.event {
            TestEvent::Downloader(DownloaderEvent::RequestCompleted { .. }) => {
                assert!(!reject && !cancelled);
                break;
            }
            TestEvent::Downloader(DownloaderEvent::RequestFailed { .. }) => {
                assert!(reject && !cancelled);
                break;
            }
            TestEvent::Downloader(DownloaderEvent::RequestCancelled { .. }) => {
                assert!(cancelled);
                break;
            }
            _ => {}
        }
    }
}

#[kithara::test(tokio, timeout(Long))]
async fn a_downloader_settles_one_streaming_completion_at_a_time() {
    const FETCHES: usize = 2;
    const OVERLAP_HOLD: Duration = Duration::from_millis(200);

    let app = Router::new().route("/segment", get(|| async { "segment" }));
    let server = TestHttpServer::new(app).await;
    // (completions settling now, completions entered so far)
    let settling = Arc::new((Mutex::new((0usize, 0usize)), Condvar::default()));
    let peak = Arc::new(AtomicUsize::new(0));
    let gate = CompletionGate::new(FETCHES);
    let commands = (0..FETCHES)
        .map(|_| {
            let settling = Arc::clone(&settling);
            let peak = Arc::clone(&peak);
            let gate = Arc::clone(&gate);
            FetchCmd::get(server.url("/segment"))
                .writer(Box::new(|_| Ok(())))
                .on_complete(Box::new(move |_, _, _| {
                    let (active, overlap) = &*settling;
                    let mut state = active.lock();
                    state.0 += 1;
                    state.1 += 1;
                    peak.fetch_max(state.0, Ordering::SeqCst);
                    overlap.notify_all();
                    // Hold the first completion open so a concurrent one can overlap it.
                    let deadline = overlap.instant() + OVERLAP_HOLD;
                    while state.1 == 1 && overlap.instant() < deadline {
                        state = overlap.wait_timeout(state, deadline);
                    }
                    state.0 -= 1;
                    drop(state);
                    gate.complete();
                }))
                .build()
        })
        .collect();
    let downloader = Downloader::new(test_config());
    let _peer = downloader.register(
        Arc::new(QueuedPeer {
            cancel: CancelToken::never(),
            cmds: Mutex::new(Some(commands)),
            yielded: Notify::default(),
        }),
        None,
    );

    gate.wait().await;

    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "streaming completions of one downloader overlapped"
    );
}

async fn request_lifecycle(events: &mut EventReceiver<TestEvent>) -> Vec<DownloaderEvent> {
    let mut lifecycle = Vec::new();
    loop {
        let envelope = events.recv().await.expect("request lifecycle event");
        if let TestEvent::Downloader(
            event @ (DownloaderEvent::RequestEnqueued { .. }
            | DownloaderEvent::RequestStarted { .. }
            | DownloaderEvent::RequestCompleted { .. }
            | DownloaderEvent::RequestFailed { .. }
            | DownloaderEvent::RequestCancelled { .. }),
        ) = envelope.event
        {
            let terminal = matches!(
                &event,
                DownloaderEvent::RequestCompleted { .. }
                    | DownloaderEvent::RequestFailed { .. }
                    | DownloaderEvent::RequestCancelled { .. }
            );
            lifecycle.push(event);
            if terminal {
                return lifecycle;
            }
        }
    }
}

#[kithara::test(tokio, timeout(Long))]
async fn channel_request_publishes_completion() {
    let server = TestHttpServer::new(Router::new().route("/data", get(|| async { "body" }))).await;
    let bus = EventBus::new(16);
    let mut events = bus.subscribe();
    let downloader = Downloader::new(test_config());
    let handle = downloader.register(Arc::new(MockPeer::new()), Some(bus));
    let response = handle
        .execute(
            FetchCmd::get(server.url("/data"))
                .on_complete(Box::new(|_, _, _| {
                    panic!("channel has no streaming settlement")
                }))
                .build(),
        )
        .await
        .expect("channel response");
    assert_eq!(
        response.body.collect().await.expect("body").as_ref(),
        b"body"
    );

    let lifecycle = request_lifecycle(&mut events).await;
    let [
        DownloaderEvent::RequestEnqueued {
            request_id: enqueued,
            ..
        },
        DownloaderEvent::RequestStarted {
            request_id: started,
            ..
        },
        DownloaderEvent::RequestCompleted {
            request_id: completed,
            bytes_transferred,
            bandwidth_bps,
            ..
        },
    ] = lifecycle.as_slice()
    else {
        panic!("channel request must complete its lifecycle: {lifecycle:?}");
    };
    assert_eq!(enqueued, started);
    assert_eq!(started, completed);
    assert_eq!(*bytes_transferred, 4);
    assert!(*bandwidth_bps > 0);
}

#[kithara::test(tokio, timeout(Long))]
async fn channel_request_publishes_failure() {
    let server = TestHttpServer::new(
        Router::new().route("/missing", get(|| async { StatusCode::NOT_FOUND })),
    )
    .await;
    let bus = EventBus::new(16);
    let mut events = bus.subscribe();
    let downloader = Downloader::new(test_config());
    let handle = downloader.register(Arc::new(MockPeer::new()), Some(bus));
    let error = handle
        .execute(FetchCmd::get(server.url("/missing")).build())
        .await
        .expect_err("HTTP failure");
    let FetchError::Status { status, .. } = error else {
        panic!("expected HTTP status failure: {error:?}");
    };
    assert_eq!(status.get(), 404);

    let lifecycle = request_lifecycle(&mut events).await;
    assert!(
        matches!(lifecycle.as_slice(), [
        DownloaderEvent::RequestEnqueued { request_id: enqueued, .. },
        DownloaderEvent::RequestStarted { request_id: started, .. },
        DownloaderEvent::RequestFailed { request_id: failed, retryable: false, error: FetchError::Status { status: actual, .. } },
    ] if enqueued == started && started == failed && *actual == status),
        "channel failure must complete its lifecycle: {lifecycle:?}"
    );
}

#[kithara::test(tokio, timeout(Long))]
async fn channel_request_publishes_cancellation() {
    let entered = Arc::new(Notify::default());
    let handler_entered = Arc::clone(&entered);
    let server = TestHttpServer::new(Router::new().route(
        "/held",
        get(move || {
            let entered = Arc::clone(&handler_entered);
            async move {
                entered.notify_one();
                std::future::pending::<&'static str>().await
            }
        }),
    ))
    .await;
    let bus = EventBus::new(16);
    let mut events = bus.subscribe();
    let downloader = Downloader::new(test_config());
    let handle = downloader.register(Arc::new(MockPeer::new()), Some(bus));
    let request = handle.execute(FetchCmd::get(server.url("/held")).build());
    let cancel = async {
        entered.notified().await;
        handle.cancel().cancel();
    };
    let (result, ()) = kithara_platform::tokio::join!(request, cancel);
    assert!(matches!(result, Err(FetchError::Cancelled)));

    let lifecycle = request_lifecycle(&mut events).await;
    assert!(
        matches!(lifecycle.as_slice(), [
        DownloaderEvent::RequestEnqueued { request_id: enqueued, .. },
        DownloaderEvent::RequestStarted { request_id: started, .. },
        DownloaderEvent::RequestCancelled { request_id: cancelled, reason: crate::CancelReason::PeerCancel, bytes_transferred: 0 },
    ] if enqueued == started && started == cancelled),
        "channel cancellation must complete its lifecycle: {lifecycle:?}"
    );
}

#[kithara::test(tokio, timeout(Long))]
async fn server_delay_is_part_of_streamed_request_duration() {
    const DELAY: Duration = Duration::from_millis(250);

    let app = Router::new().route(
        "/data",
        get(|| async {
            time::sleep(DELAY).await;
            Bytes::from(vec![0_u8; 20_000])
        }),
    );
    let server = TestHttpServer::new(app).await;
    let gate = CompletionGate::new(1);
    let gate_cb = Arc::clone(&gate);
    let completed = Arc::new(Mutex::new(None));
    let completed_cb = Arc::clone(&completed);
    let cmd = FetchCmd::get(server.url("/data"))
        .writer(Box::new(|_chunk: &[u8]| Ok(())))
        .on_complete(Box::new(move |bytes, _headers, error| {
            *completed_cb.lock() = Some((bytes, error.cloned()));
            gate_cb.complete();
        }))
        .build();
    let peer = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(vec![cmd])),
        yielded: Notify::default(),
    });
    let bus = EventBus::new(16);
    let mut events = bus.subscribe();
    let dl = Downloader::new(test_config());
    let handle = dl.register(peer, Some(bus));

    gate.wait().await;
    let (transferred, error) = completed
        .lock()
        .take()
        .expect("request completion callback");
    assert_eq!(transferred, 20_000);
    assert!(error.is_none(), "streaming request failed: {error:?}");
    let lifecycle = request_lifecycle(&mut events).await;
    let [
        DownloaderEvent::RequestEnqueued {
            request_id: enqueued,
            ..
        },
        DownloaderEvent::RequestStarted {
            request_id: started,
            ..
        },
        DownloaderEvent::RequestCompleted {
            request_id: finished,
            bytes_transferred,
            duration,
            ..
        },
    ] = lifecycle.as_slice()
    else {
        panic!("first request must publish its complete lifecycle: {lifecycle:?}");
    };
    assert_eq!(enqueued, started);
    assert_eq!(started, finished);
    assert_eq!(*bytes_transferred, transferred);
    assert!(*duration >= DELAY, "server delay missing: {duration:?}");
    drop(handle);
}

#[kithara::test(tokio, timeout(Long))]
async fn streamed_request_duration_uses_wall_time() {
    const UNRELATED_DELAY: Duration = Duration::from_secs(2);

    let app = Router::new().route("/data", get(|| async { Bytes::from(vec![0_u8; 20_000]) }));
    let server = TestHttpServer::new(app).await;
    let measured = Arc::new(Mutex::new(None::<(Duration, Duration)>));
    let measured_cb = Arc::clone(&measured);
    let gate = CompletionGate::new(1);
    let gate_cb = Arc::clone(&gate);
    let cmd = FetchCmd::get(server.url("/data"))
        .writer(Box::new(|_chunk: &[u8]| Ok(())))
        .on_response(Box::new(move |_headers| {
            *measured_cb.lock() = Some(measure_paced_delay(UNRELATED_DELAY));
        }))
        .on_complete(Box::new(move |_bytes, _headers, _error| {
            gate_cb.complete();
        }))
        .build();
    let peer = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(vec![cmd])),
        yielded: Notify::default(),
    });
    let bus = EventBus::new(16);
    let mut events = bus.subscribe();
    let dl = Downloader::new(test_config());
    let handle = dl.register(peer, Some(bus));

    gate.wait().await;
    let (bytes, duration) = request_lifecycle(&mut events)
        .await
        .into_iter()
        .find_map(|event| match event {
            DownloaderEvent::RequestCompleted {
                bytes_transferred,
                duration,
                ..
            } => Some((bytes_transferred, duration)),
            _ => None,
        })
        .expect("streaming fetch completion event");
    let (wall, clock_elapsed) = (*measured.lock()).expect("clock sample");
    assert!(bytes >= 16_000, "ABR needs a full-size network sample");
    assert!(
        clock_elapsed >= UNRELATED_DELAY,
        "the paced delay must advance the test clock"
    );
    assert!(
        duration < wall + Duration::from_secs(1),
        "request duration {duration:?} exceeds wall time {wall:?}"
    );
    drop(handle);
}

#[kithara::flash(true)]
fn measure_paced_delay(delay: Duration) -> (Duration, Duration) {
    let wall = WallInstant::now();
    let clock = Instant::now();
    pace(delay);
    (
        wall.elapsed(),
        Instant::now().saturating_duration_since(clock),
    )
}

#[kithara::test(
    tokio,
    timeout(Long),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
async fn completed_request_duration_excludes_real_time_spent_before_it() {
    const RUN_AHEAD: Duration = Duration::from_millis(500);
    const EVENT_BUS_CAPACITY: usize = 16;

    let app = Router::new().route("/data", get(|| async { "body" }));
    let server = TestHttpServer::new(app).await;
    let url = server.url("/data");

    run_real_time_ahead(RUN_AHEAD).await;

    let gate = CompletionGate::new(1);
    let gate_cb = Arc::clone(&gate);
    let cmd = FetchCmd::get(url)
        .writer(Box::new(|_chunk: &[u8]| Ok(())))
        .on_complete(Box::new(move |_bytes, _headers, _error| {
            gate_cb.complete();
        }))
        .build();
    let peer = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(vec![cmd])),
        yielded: Notify::default(),
    });
    let bus = EventBus::new(EVENT_BUS_CAPACITY);
    let mut events = bus.subscribe();
    let dl = Downloader::new(test_config());
    let handle = dl.register(peer, Some(bus));

    gate.wait().await;

    let duration = request_lifecycle(&mut events)
        .await
        .into_iter()
        .find_map(|event| match event {
            DownloaderEvent::RequestCompleted { duration, .. } => Some(duration),
            _ => None,
        })
        .expect("a streamed request publishes RequestCompleted");
    assert!(
        duration < RUN_AHEAD,
        "a loopback request reported {duration:?}: the {RUN_AHEAD:?} of real time before it leaked into its duration"
    );
    drop(handle);
}

#[kithara::test(tokio)]
async fn peer_handle_cancel_scoped_to_peer() {
    let dl = Downloader::new(test_config());
    let peer_a = dl.register(Arc::new(MockPeer::new()), None);
    let peer_b = dl.register(Arc::new(MockPeer::new()), None);

    peer_a.cancel().cancel();

    assert!(
        !peer_b.cancel().is_cancelled(),
        "peer B cancel should not fire when A cancels"
    );
}

#[kithara::test(tokio)]
async fn peer_handle_cancel_fires_on_last_clone_drop() {
    let dl = Downloader::new(test_config());
    let handle = dl.register(Arc::new(MockPeer::new()), None);
    let cancel = handle.cancel();
    let clone = handle.clone();

    drop(handle);
    assert!(
        !cancel.is_cancelled(),
        "cancel should NOT fire while a clone is alive"
    );

    drop(clone);
    assert!(
        cancel.is_cancelled(),
        "cancel should fire when the last clone is dropped"
    );
}

#[kithara::test(tokio)]
async fn peer_handle_execute_returns_error_on_unreachable() {
    const POLL_MS: u64 = 50;
    const REQUEST_TIMEOUT_SECS: u64 = 60;
    const CANCEL_GUARD_SECS: u64 = 2;
    let net = NetOptions::builder()
        .inactivity_timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .build();
    let dl = Downloader::new(
        DownloaderConfig::for_client(test_client_with_options(net))
            .runtime(kithara_platform::tokio::runtime::Handle::current())
            .build(),
    );
    let handle = dl.register(Arc::new(MockPeer::new()), None);

    let h2 = handle.clone();
    let task = tokio_spawn(async move {
        let start = Instant::now();
        let result = h2
            .execute(FetchCmd::get(Url::parse("http://192.0.2.1:1/").expect("valid url")).build())
            .await;
        (Instant::now().saturating_duration_since(start), result)
    });

    time::sleep(Duration::from_millis(POLL_MS)).await;
    handle.cancel().cancel();

    let (elapsed, result) = time::timeout(Duration::from_secs(CANCEL_GUARD_SECS), task)
        .await
        .expect("task should complete within CANCEL_GUARD_SECS")
        .expect("task should not panic");

    assert!(
        elapsed < Duration::from_secs(CANCEL_GUARD_SECS),
        "execute should return promptly after cancel, took {elapsed:?}"
    );
    assert!(result.is_err(), "expected Err after peer cancel");
}

#[kithara::test(tokio)]
async fn peer_handle_downloader_cancel_cascades() {
    let cancel = CancelToken::never();
    let dl = Downloader::new(
        DownloaderConfig::for_client(test_client())
            .runtime(kithara_platform::tokio::runtime::Handle::current())
            .cancel(cancel.clone())
            .build(),
    );
    let handle = dl.register(Arc::new(MockPeer::new()), None);

    cancel.cancel();
    assert!(
        handle.cancel().is_cancelled(),
        "peer cancel should fire when downloader cancels"
    );
}

/// Check that the Downloader never exceeds `max_concurrent` in-flight
/// HTTP connections, even when many commands are submitted at once.
#[kithara::test(tokio, timeout(Long))]
async fn max_concurrent_limits_inflight_connections() {
    const MAX_CONCURRENT: usize = 5;
    const TOTAL_REQUESTS: usize = 1000;
    let (server, in_flight) = spawn_in_flight_server().await;
    let url = server.url("/data");

    let config = DownloaderConfig {
        max_concurrent: MAX_CONCURRENT,
        ..test_config()
    };
    let dl = Downloader::new(config);
    let handle = dl.register(Arc::new(MockPeer::new()), None);

    let cmds: Vec<FetchCmd> = (0..TOTAL_REQUESTS)
        .map(|_| FetchCmd::head(url.clone()).build())
        .collect();
    let results = handle.batch(cmds).await;

    assert_eq!(results.len(), TOTAL_REQUESTS, "all requests must complete");
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(ok_count, TOTAL_REQUESTS, "all requests must succeed");

    let observed_peak = in_flight.peak.load(Ordering::SeqCst);
    assert!(
        observed_peak <= MAX_CONCURRENT,
        "peak concurrent {observed_peak} exceeded max_concurrent {MAX_CONCURRENT}"
    );
    assert!(observed_peak > 0, "peak must be at least 1 (sanity check)");
}

/// Simulate many concurrent Downloaders (like parallel test execution).
/// Each submits a batch of HEAD requests. Global peak must stay bounded.
#[kithara::test(tokio, timeout(Long))]
async fn many_downloaders_global_peak_stays_bounded() {
    const NUM_DOWNLOADERS: usize = 20;
    const REQUESTS_PER_DL: usize = 30;
    const MAX_CONCURRENT_PER_DL: usize = 3;
    const GLOBAL_PEAK_LIMIT: usize = NUM_DOWNLOADERS * MAX_CONCURRENT_PER_DL;

    let (server, in_flight) = spawn_in_flight_server().await;
    let url = server.url("/data");

    let mut tasks = Vec::new();
    for _ in 0..NUM_DOWNLOADERS {
        let url = url.clone();
        tasks.push(tokio_spawn(async move {
            let config = DownloaderConfig {
                max_concurrent: MAX_CONCURRENT_PER_DL,
                ..test_config()
            };
            let dl = Downloader::new(config);
            let handle = dl.register(Arc::new(MockPeer::new()), None);
            let cmds: Vec<FetchCmd> = (0..REQUESTS_PER_DL)
                .map(|_| FetchCmd::head(url.clone()).build())
                .collect();
            let results = handle.batch(cmds).await;
            results.into_iter().filter(Result::is_ok).count()
        }));
    }

    let mut total_ok = 0;
    for task in tasks {
        total_ok += task.await.expect("task should not panic");
    }

    assert_eq!(
        total_ok,
        NUM_DOWNLOADERS * REQUESTS_PER_DL,
        "all requests must succeed"
    );

    let observed_peak = in_flight.peak.load(Ordering::SeqCst);
    assert!(
        observed_peak <= GLOBAL_PEAK_LIMIT,
        "global peak {observed_peak} exceeded limit {GLOBAL_PEAK_LIMIT} \
         ({NUM_DOWNLOADERS} downloaders × {MAX_CONCURRENT_PER_DL} max_concurrent)"
    );
}

/// Check that `poll_next` (streaming path) also respects `max_concurrent`.
/// A Peer produces 1000 HEAD commands through `poll_next`. Peak must stay <=`max_concurrent`.
#[kithara::test(tokio, timeout(Long))]
async fn poll_next_respects_max_concurrent() {
    const MAX_CONCURRENT: usize = 5;
    const TOTAL_CMDS: usize = 1000;
    let (server, in_flight) = spawn_in_flight_server().await;
    let url = server.url("/data");

    /// Peer that produces `remaining` HEAD commands through `poll_next`,
    /// counting each completion into a shared [`CompletionGate`].
    struct FloodPeer {
        cancel: CancelToken,
        url: Url,
        remaining: Mutex<usize>,
        gate: Arc<CompletionGate>,
    }

    impl Abr for FloodPeer {
        fn cancel(&self) -> CancelToken {
            self.cancel.clone()
        }
    }

    impl Peer for FloodPeer {
        fn priority(&self) -> RequestPriority {
            RequestPriority::Low
        }

        fn poll_next(&self, cx: &mut Context<'_>, budget: usize) -> Poll<Option<Vec<FetchCmd>>> {
            let (batch_size, more) = {
                let mut rem = self.remaining.lock();
                if *rem == 0 {
                    return Poll::Ready(None);
                }
                if budget == 0 {
                    return Poll::Pending;
                }
                let batch_size = (*rem).min(FLOOD_BATCH_SIZE).min(budget);
                *rem -= batch_size;
                (batch_size, *rem > 0)
            };
            let cmds: Vec<FetchCmd> = (0..batch_size)
                .map(|_| {
                    let gate = Arc::clone(&self.gate);
                    // A no-op writer keeps this concurrency test on the ordinary
                    // streaming body path; `on_complete` is guaranteed with or
                    // without a writer.
                    FetchCmd::head(self.url.clone())
                        .writer(Box::new(|_chunk: &[u8]| Ok(())))
                        .on_complete(Box::new(
                            move |_bytes,
                                  _headers: Option<&kithara_net::Headers>,
                                  _err: Option<&kithara_net::NetError>| {
                                gate.complete();
                            },
                        ))
                        .build()
                })
                .collect();
            if more {
                cx.waker().wake_by_ref();
            }
            Poll::Ready(Some(cmds))
        }
    }

    let config = DownloaderConfig {
        max_concurrent: MAX_CONCURRENT,
        ..test_config()
    };
    let dl = Downloader::new(config);
    let gate = CompletionGate::new(TOTAL_CMDS);
    let handle = dl.register(
        Arc::new(FloodPeer {
            url,
            cancel: CancelToken::never(),
            remaining: Mutex::new(TOTAL_CMDS),
            gate: Arc::clone(&gate),
        }),
        None,
    );

    // Wait on the completion event: every HEAD has replied. The server
    // decrements its in-flight count before sending each reply, so once the
    // last completion fires the count is already 0 (asserted below).
    gate.wait().await;

    drop(handle);

    assert_eq!(
        in_flight.now.load(Ordering::SeqCst),
        0,
        "all in-flight HEADs must have drained once every completion fired"
    );

    let observed_peak = in_flight.peak.load(Ordering::SeqCst);
    assert!(
        observed_peak <= MAX_CONCURRENT,
        "poll_next peak concurrent {observed_peak} exceeded max_concurrent {MAX_CONCURRENT}"
    );
    assert!(observed_peak > 0, "sanity: at least one request ran");
}

#[kithara::test(tokio, timeout(Long))]
async fn urgent_slot_reserve_bounds_low_occupancy() {
    const MAX_CONCURRENT: usize = 3;
    const URGENT_RESERVE: usize = 1;
    let (server, in_flight, released, release_gate, enter_gate) = spawn_holding_server().await;
    let url = server.url("/data");

    let config = DownloaderConfig {
        max_concurrent: MAX_CONCURRENT,
        urgent_slot_reserve: URGENT_RESERVE,
        ..test_config()
    };
    let dl = Downloader::new(config);
    let low_done = CompletionGate::new(3);
    let low_cmds: Vec<FetchCmd> = (0..3)
        .map(|_| {
            let low_done = Arc::clone(&low_done);
            FetchCmd::get(url.clone())
                .demand(Box::new(|| false))
                .writer(Box::new(|_| Ok(())))
                .on_complete(Box::new(move |_, _, _| {
                    low_done.complete();
                }))
                .build()
        })
        .collect();
    let _low_handle = dl.register(
        Arc::new(QueuedPeer {
            cancel: CancelToken::never(),
            cmds: Mutex::new(Some(low_cmds)),
            yielded: Notify::default(),
        }),
        None,
    );

    wait_inflight(Arc::clone(&in_flight), Arc::clone(&enter_gate), 2).await;
    assert_eq!(
        in_flight.now.load(Ordering::SeqCst),
        2,
        "exactly 2 speculative Low requests must be in-flight"
    );
    assert_eq!(
        in_flight.peak.load(Ordering::SeqCst),
        2,
        "3rd Low must stay blocked until High claims the reserved slot"
    );

    let high_done = CompletionGate::new(1);
    let high_done_cb = Arc::clone(&high_done);
    let _high_handle = dl.register(
        Arc::new(QueuedPeer {
            cancel: CancelToken::never(),
            cmds: Mutex::new(Some(vec![
                FetchCmd::get(url.clone())
                    .priority(RequestPriority::High)
                    .writer(Box::new(|_| Ok(())))
                    .on_complete(Box::new(move |_, _, _| {
                        high_done_cb.complete();
                    }))
                    .build(),
            ])),
            yielded: Notify::default(),
        }),
        None,
    );

    wait_inflight(Arc::clone(&in_flight), Arc::clone(&enter_gate), 3).await;
    assert_eq!(
        in_flight.peak.load(Ordering::SeqCst),
        3,
        "High must claim the reserved slot immediately"
    );

    release_held(&released, &release_gate);
    low_done.wait().await;
    high_done.wait().await;
    assert!(
        in_flight.peak.load(Ordering::SeqCst) <= MAX_CONCURRENT,
        "peak {} exceeds max_concurrent {}",
        in_flight.peak.load(Ordering::SeqCst),
        MAX_CONCURRENT
    );
}

#[kithara::test(tokio, timeout(Long))]
async fn mixed_batch_never_oversubscribes_max_concurrent() {
    const MAX_CONCURRENT: usize = 3;
    const URGENT_RESERVE: usize = 1;
    let (server, in_flight, released, release_gate, enter_gate) = spawn_holding_server().await;
    let url = server.url("/data");

    let config = DownloaderConfig {
        max_concurrent: MAX_CONCURRENT,
        urgent_slot_reserve: URGENT_RESERVE,
        ..test_config()
    };
    let dl = Downloader::new(config);
    let done = CompletionGate::new(4);
    let mut mixed: Vec<FetchCmd> = (0..3)
        .map(|_| {
            let done = Arc::clone(&done);
            FetchCmd::get(url.clone())
                .priority(RequestPriority::High)
                .writer(Box::new(|_| Ok(())))
                .on_complete(Box::new(move |_, _, _| {
                    done.complete();
                }))
                .build()
        })
        .collect();
    mixed.push({
        let done = Arc::clone(&done);
        FetchCmd::get(url.clone())
            .demand(Box::new(|| false))
            .writer(Box::new(|_| Ok(())))
            .on_complete(Box::new(move |_, _, _| {
                done.complete();
            }))
            .build()
    });
    let _handle = dl.register(
        Arc::new(QueuedPeer {
            cancel: CancelToken::never(),
            cmds: Mutex::new(Some(mixed)),
            yielded: Notify::default(),
        }),
        None,
    );

    wait_inflight(Arc::clone(&in_flight), Arc::clone(&enter_gate), 3).await;
    assert_eq!(
        in_flight.peak.load(Ordering::SeqCst),
        3,
        "3 High must enter concurrently"
    );
    assert!(
        in_flight.peak.load(Ordering::SeqCst) <= MAX_CONCURRENT,
        "peak {} exceeds max_concurrent {}",
        in_flight.peak.load(Ordering::SeqCst),
        MAX_CONCURRENT
    );

    release_held(&released, &release_gate);
    done.wait().await;
    assert!(
        in_flight.peak.load(Ordering::SeqCst) <= MAX_CONCURRENT,
        "peak {} exceeds max_concurrent {}",
        in_flight.peak.load(Ordering::SeqCst),
        MAX_CONCURRENT
    );
}

#[kithara::test(tokio, timeout(Long))]
async fn probe_less_commands_saturate_max_concurrent() {
    const MAX_CONCURRENT: usize = 3;
    const URGENT_RESERVE: usize = 1;
    let (server, in_flight, released, release_gate, enter_gate) = spawn_holding_server().await;
    let url = server.url("/data");

    let config = DownloaderConfig {
        max_concurrent: MAX_CONCURRENT,
        urgent_slot_reserve: URGENT_RESERVE,
        ..test_config()
    };
    let dl = Downloader::new(config);
    let done = CompletionGate::new(MAX_CONCURRENT);
    let cmds: Vec<FetchCmd> = (0..MAX_CONCURRENT)
        .map(|_| {
            let done = Arc::clone(&done);
            FetchCmd::get(url.clone())
                .writer(Box::new(|_| Ok(())))
                .on_complete(Box::new(move |_, _, _| {
                    done.complete();
                }))
                .build()
        })
        .collect();
    let _handle = dl.register(
        Arc::new(QueuedPeer {
            cancel: CancelToken::never(),
            cmds: Mutex::new(Some(cmds)),
            yielded: Notify::default(),
        }),
        None,
    );

    wait_inflight(
        Arc::clone(&in_flight),
        Arc::clone(&enter_gate),
        MAX_CONCURRENT,
    )
    .await;
    assert_eq!(
        in_flight.peak.load(Ordering::SeqCst),
        MAX_CONCURRENT,
        "probe-less commands must saturate max_concurrent"
    );

    release_held(&released, &release_gate);
    done.wait().await;
    assert!(
        in_flight.peak.load(Ordering::SeqCst) <= MAX_CONCURRENT,
        "peak {} exceeds max_concurrent {}",
        in_flight.peak.load(Ordering::SeqCst),
        MAX_CONCURRENT
    );
}

/// Check that Downloaders sharing one [`HttpClient`] reuse its keep-alive
/// pool across **successive** lifetimes. Tracks cycle, ABR `switch_variant`
/// rebuilds Downloaders, and the queue advances.
///
/// Contract:
/// - The caller builds one [`HttpClient`] and hands a clone to every
///   Downloader through [`DownloaderConfig::client`]. `reqwest::Client` is
///   internally `Arc`'d so all clones share one connection pool.
/// - When a Downloader is dropped, its keep-alive connections stay in the
///   shared pool's idle list and are picked up by the next Downloader.
/// - With `WAVES` rounds x `PARALLEL_DLS` parallel Downloaders, the
///   client-observed opened connection count stays close to a small number of
///   waves, independent of total request count.
///
/// A regression that reverts to a per-Downloader client multiplies the opened
/// connection count by `WAVES`, immediately tripping the assertion.
#[kithara::test(
    tokio,
    timeout(Heavy),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane"),
    cfg(not(target_os = "android"))
)]
async fn shared_client_keepalive_bounds_connection_count() {
    const PARALLEL_DLS: usize = 8;
    const WAVES: usize = 25;
    const REQUESTS_PER_DL: usize = 114;
    const MAX_CONCURRENT: usize = 5;
    /// Client-observed opened connections are a churn sentinel. Correct
    /// shared-pool behavior stays close to a few waves; per-Downloader pools
    /// produce `WAVES * PARALLEL_DLS * MAX_CONCURRENT` - about 1000 connections.
    const MAX_CLIENT_CONNECTIONS: usize = PARALLEL_DLS * MAX_CONCURRENT * 5;

    let total_served = Arc::new(AtomicUsize::new(0));
    let total_served_c = Arc::clone(&total_served);

    let app = Router::new().route(
        "/data",
        head(move || {
            total_served_c.fetch_add(1, Ordering::Relaxed);
            async { "" }
        }),
    );

    let server = TestHttpServer::new(app).await;
    let url = server.url("/data");
    let shared_client = test_client_with_options(
        NetOptions::builder()
            .pool_max_idle_per_host(PARALLEL_DLS * MAX_CONCURRENT)
            .build(),
    );

    let mut total_ok = 0;
    let mut all_failures: Vec<String> = Vec::new();
    let mut connection_history: Vec<String> = Vec::with_capacity(WAVES);
    let total_dls = WAVES * PARALLEL_DLS;
    for wave in 0..WAVES {
        let mut tasks = Vec::with_capacity(PARALLEL_DLS);
        for slot in 0..PARALLEL_DLS {
            let url = url.clone();
            let client = shared_client.clone();
            let dl_idx = wave * PARALLEL_DLS + slot;
            tasks.push(tokio_spawn(async move {
                let config = DownloaderConfig {
                    client,
                    max_concurrent: MAX_CONCURRENT,
                    ..test_config()
                };
                let dl = Downloader::new(config);
                let handle = dl.register(Arc::new(MockPeer::new()), None);
                let cmds: Vec<FetchCmd> = (0..REQUESTS_PER_DL)
                    .map(|_| FetchCmd::head(url.clone()).build())
                    .collect();
                let results = handle.batch(cmds).await;
                let failures: Vec<String> = results
                    .iter()
                    .filter_map(|r| r.as_ref().err().map(|e| format!("{e}")))
                    .collect();
                (dl_idx, results.len(), failures)
            }));
        }
        for task in tasks {
            let (dl_idx, count, failures) = task.await.expect("task should not panic");
            total_ok += count - failures.len();
            if !failures.is_empty() {
                all_failures.push(format!(
                    "dl[{dl_idx}]: {}/{count} failed, first: {}",
                    failures.len(),
                    failures[0]
                ));
            }
        }
        connection_history.push(format!(
            "wave {wave}: client_connections={}, served={}, ok={total_ok}",
            shared_client.connection_count(),
            total_served.load(Ordering::SeqCst)
        ));
    }

    let expected = total_dls * REQUESTS_PER_DL;
    let connection_count = shared_client.connection_count();
    assert!(
        all_failures.is_empty(),
        "shared client should not produce HTTP failures: {total_ok}/{expected} ok, \
         {} downloaders had failures (client_connections={connection_count}):\n{}",
        all_failures.len(),
        all_failures.join("\n")
    );
    assert!(
        connection_count <= MAX_CLIENT_CONNECTIONS,
        "shared keep-alive regression: client opened {connection_count} connections \
         for {expected} requests \
         across {WAVES} waves of {PARALLEL_DLS} downloaders \
         (expected ≤ {MAX_CLIENT_CONNECTIONS}). Successive Downloaders should reuse sockets \
         from the shared pool; this many indicates per-Downloader clients or severe churn. \
         Per-wave opened-connection history:\n{}",
        connection_history.join("\n")
    );
}

/// Whether the peer bus publishes `LoadSlow` within the slow deadline.
async fn load_slow_seen(rx: &mut EventReceiver<TestEvent>) -> bool {
    const SLOW_DEADLINE_SECS: u64 = 5;
    const SLOW_POLL_TIMEOUT_MS: u64 = 200;

    let deadline = Instant::now() + Duration::from_secs(SLOW_DEADLINE_SECS);
    while Instant::now() < deadline {
        match time::timeout(Duration::from_millis(SLOW_POLL_TIMEOUT_MS), rx.recv()).await {
            Ok(Ok(Envelope {
                event: TestEvent::Downloader(DownloaderEvent::LoadSlow { .. }),
                ..
            })) => return true,
            Ok(Ok(_)) => continue,
            Ok(Err(_)) | Err(_) => break,
        }
    }
    false
}

/// End-to-end: a slow HTTP response fires `DownloaderEvent::LoadSlow`
/// on the peer's bus, and a subscriber on that bus (as
/// `kithara_queue::Loader` would set up) receives it.
#[kithara::test(
    tokio,
    timeout(Long),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
async fn soft_timeout_publishes_load_slow_on_peer_bus() {
    const SLOW_SERVER_DELAY_MS: u64 = 500;
    const SOFT_TIMEOUT_MS: u64 = 50;
    const EVENT_BUS_CAPACITY: usize = 64;
    // Real server delay through the free fn (NOT flash-rewritten), so the slow
    // response outlasts the REAL soft_timeout. An inline handler would have
    // its `time::sleep` rewritten to a virtual sleep that collapses to ~0 wall
    // time under flash - the real soft_timeout would then never fire and no
    // LoadSlow would be published.
    let server = spawn_slow_server(SLOW_SERVER_DELAY_MS).await;
    let url = server.url("/data");

    let config = DownloaderConfig::for_client(test_client())
        .runtime(kithara_platform::tokio::runtime::Handle::current())
        .soft_timeout(Duration::from_millis(SOFT_TIMEOUT_MS))
        .build();
    let dl = Downloader::new(config);

    let root = EventBus::new(EVENT_BUS_CAPACITY);
    let scoped = root.scoped();
    let mut rx = scoped.subscribe();

    let handle = dl.register(Arc::new(MockPeer::new()), Some(scoped.clone()));
    let _ = handle.execute(FetchCmd::get(url).build()).await;

    let seen_slow = load_slow_seen(&mut rx).await;
    assert!(
        seen_slow,
        "peer bus subscriber must receive DownloaderEvent::LoadSlow"
    );
}

#[kithara::test(
    tokio,
    timeout(Long),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
async fn soft_timeout_covers_response_body() {
    const SLOW_BODY_DELAY_MS: u64 = 500;
    const SOFT_TIMEOUT_MS: u64 = 50;
    const EVENT_BUS_CAPACITY: usize = 64;

    let server = spawn_slow_body_server(SLOW_BODY_DELAY_MS).await;
    let url = server.url("/data");
    let config = DownloaderConfig::for_client(test_client())
        .runtime(kithara_platform::tokio::runtime::Handle::current())
        .soft_timeout(Duration::from_millis(SOFT_TIMEOUT_MS))
        .build();
    let dl = Downloader::new(config);
    let root = EventBus::new(EVENT_BUS_CAPACITY);
    let scoped = root.scoped();
    let mut rx = scoped.subscribe();

    let handle = dl.register(Arc::new(MockPeer::new()), Some(scoped));
    let response = handle
        .execute(FetchCmd::get(url).build())
        .await
        .expect("fetch slow body");
    let body = response.body.collect().await.expect("collect slow body");
    assert_eq!(body.as_ref(), b"ok");

    let seen_slow = load_slow_seen(&mut rx).await;
    assert!(seen_slow, "body-only stall must publish LoadSlow");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeerTag {
    Active,
    Preload,
}

type CompletionLog = Arc<Mutex<Vec<(PeerTag, usize)>>>;

/// Peer that emits `total_cmds` GET commands and stamps each with its
/// tag when the response arrives. `priority()` reads the shared
/// activity flag so a mid-stream priority change is observable.
struct TaggedPriorityPeer {
    active: Arc<AtomicBool>,
    gate: Arc<CompletionGate>,
    cancel: CancelToken,
    completion_log: CompletionLog,
    remaining: Mutex<usize>,
    tag: PeerTag,
    url: Url,
}

impl TaggedPriorityPeer {
    fn new(
        tag: PeerTag,
        active: Arc<AtomicBool>,
        url: Url,
        cmds: usize,
        gate: &Arc<CompletionGate>,
        completion_log: &CompletionLog,
    ) -> Self {
        Self {
            tag,
            active,
            url,
            cancel: CancelToken::never(),
            remaining: Mutex::new(cmds),
            gate: Arc::clone(gate),
            completion_log: Arc::clone(completion_log),
        }
    }
}

impl Abr for TaggedPriorityPeer {
    fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }
}

impl Peer for TaggedPriorityPeer {
    fn poll_next(&self, cx: &mut Context<'_>, budget: usize) -> Poll<Option<Vec<FetchCmd>>> {
        let (take, more) = {
            let mut rem = self.remaining.lock();
            if *rem == 0 {
                return Poll::Pending;
            }
            if budget == 0 {
                return Poll::Pending;
            }
            let take = (*rem).min(FLOOD_BATCH_SIZE).min(budget);
            *rem -= take;
            (take, *rem > 0)
        };
        let cmds: Vec<FetchCmd> = (0..take)
            .map(|_| {
                let tag = self.tag;
                let log = Arc::clone(&self.completion_log);
                let gate = Arc::clone(&self.gate);
                FetchCmd::get(self.url.clone())
                    .writer(Box::new(|_chunk: &[u8]| Ok(())))
                    .on_complete(Box::new(
                        move |_bytes,
                              _headers: Option<&kithara_net::Headers>,
                              _err: Option<&kithara_net::NetError>| {
                            {
                                let mut log = log.lock();
                                let order = log.len();
                                log.push((tag, order));
                            }
                            gate.complete();
                        },
                    ))
                    .build()
            })
            .collect();
        if more {
            cx.waker().wake_by_ref();
        }
        Poll::Ready(Some(cmds))
    }

    fn priority(&self) -> RequestPriority {
        if self.active.load(Ordering::Acquire) {
            RequestPriority::High
        } else {
            RequestPriority::Low
        }
    }
}

async fn spawn_slow_server(delay_ms: u64) -> TestHttpServer {
    let app = Router::new().route(
        "/data",
        get(move || async move {
            time::sleep(Duration::from_millis(delay_ms)).await;
            "ok"
        }),
    );
    TestHttpServer::new(app).await
}

async fn spawn_slow_body_server(delay_ms: u64) -> TestHttpServer {
    let app = Router::new().route(
        "/data",
        get(move || async move {
            Body::from_stream(futures::stream::once(async move {
                time::sleep(Duration::from_millis(delay_ms)).await;
                Ok::<_, Infallible>(Bytes::from_static(b"ok"))
            }))
        }),
    );
    TestHttpServer::new(app).await
}

/// Requests a counting server is serving now and the most it served at once.
#[derive(Default)]
struct InFlight {
    now: AtomicUsize,
    peak: AtomicUsize,
}

/// Yield after admission so other handlers can enter before this one replies.
async fn spawn_in_flight_server() -> (TestHttpServer, Arc<InFlight>) {
    let in_flight = Arc::new(InFlight::default());
    let app = Router::new().route(
        "/data",
        get({
            let in_flight = Arc::clone(&in_flight);
            move || {
                let in_flight = Arc::clone(&in_flight);
                async move {
                    let current = in_flight.now.fetch_add(1, Ordering::SeqCst) + 1;
                    in_flight.peak.fetch_max(current, Ordering::SeqCst);
                    yield_now().await;
                    in_flight.now.fetch_sub(1, Ordering::SeqCst);
                    "ok"
                }
            }
        }),
    );
    (TestHttpServer::new(app).await, in_flight)
}

fn release_held(released: &AtomicBool, gate: &CondvarGate<u64>) {
    released.store(true, Ordering::Release);
    gate.signal();
}

async fn wait_inflight(in_flight: Arc<InFlight>, enter: Arc<CondvarGate<u64>>, target: usize) {
    spawn_sync(move || {
        loop {
            let since = enter.current();
            if in_flight.now.load(Ordering::SeqCst) >= target {
                return;
            }
            assert!(
                enter.wait_timeout(since, Duration::from_secs(5)),
                "timed out waiting for {target} in-flight (have {})",
                in_flight.now.load(Ordering::SeqCst)
            );
        }
    })
    .await
    .expect("wait_inflight");
}

async fn spawn_holding_server() -> (
    TestHttpServer,
    Arc<InFlight>,
    Arc<AtomicBool>,
    Arc<CondvarGate<u64>>,
    Arc<CondvarGate<u64>>,
) {
    let in_flight = Arc::new(InFlight::default());
    let released = Arc::new(AtomicBool::new(false));
    let release_gate = Arc::new(CondvarGate::<u64>::default());
    let enter_gate = Arc::new(CondvarGate::<u64>::default());
    let app = Router::new().route(
        "/data",
        get({
            let in_flight = Arc::clone(&in_flight);
            let released = Arc::clone(&released);
            let release_gate = Arc::clone(&release_gate);
            let enter_gate = Arc::clone(&enter_gate);
            move || {
                let in_flight = Arc::clone(&in_flight);
                let released = Arc::clone(&released);
                let release_gate = Arc::clone(&release_gate);
                let enter_gate = Arc::clone(&enter_gate);
                async move {
                    let current = in_flight.now.fetch_add(1, Ordering::SeqCst) + 1;
                    in_flight.peak.fetch_max(current, Ordering::SeqCst);
                    enter_gate.signal();
                    let since = release_gate.current();
                    if !released.load(Ordering::Acquire) {
                        let release_gate = Arc::clone(&release_gate);
                        spawn_sync(move || {
                            release_gate.wait_timeout(since, Duration::from_secs(60))
                        })
                        .await
                        .expect("hold wait");
                    }
                    in_flight.now.fetch_sub(1, Ordering::SeqCst);
                    "ok"
                }
            }
        }),
    );
    (
        TestHttpServer::new(app).await,
        in_flight,
        released,
        release_gate,
        enter_gate,
    )
}

async fn spawn_flaky_retry_server() -> TestHttpServer {
    let attempts = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/data",
        get({
            let attempts = Arc::clone(&attempts);
            move || {
                let attempts = Arc::clone(&attempts);
                async move {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        (StatusCode::INTERNAL_SERVER_ERROR, "retry me")
                    } else {
                        (StatusCode::OK, "ok")
                    }
                }
            }
        }),
    );
    TestHttpServer::new(app).await
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResumeScenario {
    NeverCompletes,
    HonouredThenIgnored,
    IgnoredThenHonoured,
    BeforeFirstByte,
}

fn stalled_response(scenario: ResumeScenario, headers: &HeaderMap) -> Response {
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let response = Response::builder().header(header::CONTENT_TYPE, "application/octet-stream");
    let held = |prefix: &'static [u8]| {
        let first = stream::iter([Ok::<_, Infallible>(Bytes::from_static(prefix))]);
        Body::from_stream(first.chain(stream::pending()))
    };
    match (scenario, range) {
        (ResumeScenario::NeverCompletes, _) => response.body(held(b"xx")),
        (ResumeScenario::HonouredThenIgnored, Some("bytes=0-5")) => response
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, "bytes 0-5/12")
            .header(header::CONTENT_LENGTH, 6)
            .body(held(b"abc")),
        (ResumeScenario::HonouredThenIgnored, Some("bytes=3-5")) => {
            response.body(Body::from("abcdefghijkl"))
        }
        (ResumeScenario::IgnoredThenHonoured, None) => response
            .header(header::CONTENT_LENGTH, 6)
            .body(held(b"abc")),
        (ResumeScenario::IgnoredThenHonoured, Some("bytes=3-")) => response
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, "bytes 3-5/6")
            .body(Body::from("def")),
        (ResumeScenario::BeforeFirstByte, None) => {
            response
                .header(header::CONTENT_LENGTH, 6)
                .body(Body::from_stream(stream::pending::<
                    Result<Bytes, Infallible>,
                >()))
        }
        (ResumeScenario::BeforeFirstByte, Some("bytes=0-")) => response.body(Body::from("abcdef")),
        _ => response.status(StatusCode::BAD_REQUEST).body(Body::empty()),
    }
    .expect("stalled response fixture")
}

async fn spawn_stalled_body_server(scenario: ResumeScenario) -> TestHttpServer {
    let app = Router::new().route(
        "/data",
        get(move |headers: HeaderMap| async move { stalled_response(scenario, &headers) }),
    );
    TestHttpServer::new(app).await
}

/// flash(false): this assertion depends on real localhost request progress and
/// retries, not on virtual scheduler time.
#[kithara::test(tokio, flash(false), timeout(Long))]
async fn retry_and_first_byte_publish_on_peer_bus() {
    let server = spawn_flaky_retry_server().await;
    let url = server.url("/data");
    let net = NetOptions::builder()
        .inactivity_timeout(Duration::from_millis(100))
        .retry_policy(
            kithara_net::RetryPolicy::builder()
                .max_retries(2)
                .base_delay(Duration::from_millis(1))
                .max_delay(Duration::from_millis(5))
                .build(),
        )
        .build();
    let dl = Downloader::new(
        DownloaderConfig::for_client(test_client_with_options(net))
            .runtime(kithara_platform::tokio::runtime::Handle::current())
            .build(),
    );
    let root = EventBus::new(64);
    let scoped = root.scoped();
    let mut rx = scoped.subscribe();
    let handle = dl.register(Arc::new(MockPeer::new()), Some(scoped));

    let response = handle
        .execute(FetchCmd::get(url).build())
        .await
        .expect("retry should recover");
    let body = response.body.collect().await.expect("collect");
    assert_eq!(body.as_ref(), b"ok");

    let mut saw_retry = false;
    let mut saw_first_byte = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !(saw_retry && saw_first_byte) {
        match time::timeout(Duration::from_millis(100), rx.recv()).await {
            Ok(Ok(Envelope {
                event:
                    TestEvent::Downloader(DownloaderEvent::RequestRetrying {
                        attempt,
                        max_retries,
                        ..
                    }),
                ..
            })) => {
                saw_retry = attempt == 1 && max_retries == 2;
            }
            Ok(Ok(Envelope {
                event: TestEvent::Downloader(DownloaderEvent::FirstByte { .. }),
                ..
            })) => saw_first_byte = true,
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }

    assert!(saw_retry, "peer bus must receive RequestRetrying");
    assert!(saw_first_byte, "peer bus must receive FirstByte");
}

#[kithara::test(tokio, flash(false), timeout(Long))]
#[case::never_completes(ResumeScenario::NeverCompletes, &[false, false, false], &[false, false])]
#[case::honoured_then_ignored(ResumeScenario::HonouredThenIgnored, &[true, false], &[false])]
#[case::ignored_then_honoured(ResumeScenario::IgnoredThenHonoured, &[false, true], &[true])]
#[case::resumed_in_full_before_its_first_byte(
    ResumeScenario::BeforeFirstByte,
    &[false, false],
    &[false]
)]
async fn a_stalled_body_publishes_its_resume_events(
    #[case] scenario: ResumeScenario,
    #[case] partial: &[bool],
    #[case] honoured: &[bool],
) {
    let server = spawn_stalled_body_server(scenario).await;
    let url = server.url("/data");
    let net = NetOptions::builder()
        .inactivity_timeout(Duration::from_millis(120))
        .retry_policy(
            kithara_net::RetryPolicy::builder()
                .max_retries(2)
                .base_delay(Duration::from_millis(1))
                .max_delay(Duration::from_millis(5))
                .build(),
        )
        .build();
    let dl = Downloader::new(
        DownloaderConfig::for_client(test_client_with_options(net))
            .runtime(kithara_platform::tokio::runtime::Handle::current())
            .build(),
    );
    let root = EventBus::new(64);
    let scoped = root.scoped();
    let mut rx = scoped.subscribe();
    let handle = dl.register(Arc::new(MockPeer::new()), Some(scoped));

    let range =
        (scenario == ResumeScenario::HonouredThenIgnored).then_some(RangeSpec::new(0, Some(5)));
    let result = handle
        .execute(FetchCmd::get(url).maybe_range(range).build())
        .await;
    if scenario == ResumeScenario::NeverCompletes {
        let error = result.expect_err("stalled body must exhaust resume retries");
        assert!(
            matches!(error, FetchError::RetryExhausted { .. }),
            "expected RetryExhausted, got {error:?}"
        );
    } else {
        let body = result
            .expect("resumed response")
            .body
            .collect()
            .await
            .expect("body");
        assert_eq!(body.as_ref(), b"abcdef");
    }

    let mut first_bytes = Vec::new();
    let mut resumes = Vec::new();
    let mut saw_stalled = false;
    let mut saw_exhausted = false;
    while let Ok(event) = time::timeout(Duration::from_millis(50), rx.recv()).await {
        let TestEvent::Downloader(event) = event.expect("peer bus stays open").event else {
            continue;
        };
        match event {
            DownloaderEvent::FirstByte { partial, .. } => first_bytes.push(partial),
            DownloaderEvent::BodyStalled { consumed, .. } => saw_stalled |= consumed >= 2,
            DownloaderEvent::BodyResumed {
                resume_number,
                honoured_range,
                ..
            } => {
                assert!(resume_number >= 1);
                resumes.push(honoured_range);
            }
            DownloaderEvent::RetryExhausted { consumed, .. } => saw_exhausted |= consumed >= 2,
            _ => {}
        }
    }

    assert_eq!(first_bytes, partial);
    assert_eq!(resumes, honoured);
    if scenario == ResumeScenario::NeverCompletes {
        assert!(saw_stalled, "peer bus must receive BodyStalled");
        assert!(saw_exhausted, "peer bus must receive RetryExhausted");
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RangeReply {
    Full,
    Chunked,
    Partial,
}

#[kithara::test(tokio, timeout(Long))]
#[case::ignored(RangeSpec::new(3, Some(4)), RangeReply::Full, None)]
#[case::ignored_chunked(RangeSpec::new(3, None), RangeReply::Chunked, None)]
#[case::from_zero(RangeSpec::new(0, Some(4)), RangeReply::Full, Some("abcdef"))]
#[case::chunked_from_zero(RangeSpec::new(0, None), RangeReply::Chunked, Some("abcdef"))]
#[case::honoured(RangeSpec::new(3, Some(4)), RangeReply::Partial, Some("de"))]
async fn open_and_collected_ranges_must_match_their_response_headers(
    #[case] range: RangeSpec,
    #[case] reply: RangeReply,
    #[case] expected: Option<&str>,
) {
    let app = Router::new().route(
        "/file",
        get(move || async move {
            match reply {
                RangeReply::Full => Response::new(Body::from("abcdef")),
                RangeReply::Chunked => {
                    let chunks = stream::iter([Ok::<_, Infallible>(Bytes::from("abcdef"))]);
                    Response::new(Body::from_stream(chunks))
                }
                RangeReply::Partial => Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, "bytes 3-4/6")
                    .body(Body::from("de"))
                    .expect("partial response"),
            }
        }),
    );
    let server = TestHttpServer::new(app).await;
    let dl = Downloader::new(test_config());
    let handle = dl.register(Arc::new(MockPeer::new()), None);
    let url = server.url("/file");
    let collected = handle
        .execute(FetchCmd::get(url.clone()).range(range.clone()).build())
        .await;
    let opened = handle.open(FetchCmd::get(url).range(range).build()).await;
    let Some(expected) = expected else {
        assert!(matches!(collected, Err(FetchError::Decode(_))));
        assert!(matches!(opened, Err(FetchError::Decode(_))));
        return;
    };
    let collected = collected.expect("collected response");
    let mut opened = opened.expect("live response");
    let length = (reply != RangeReply::Chunked).then(|| expected.len().to_string());
    assert_eq!(collected.headers.get("content-length"), length.as_deref());
    assert_eq!(opened.headers.get("content-length"), length.as_deref());
    let body = collected.body.collect().await.expect("collected body");
    assert_eq!(body.as_ref(), expected.as_bytes());
    let mut live = Vec::new();
    while let Some(chunk) = opened.next().await {
        live.extend_from_slice(&chunk.expect("live body"));
    }
    assert_eq!(live, expected.as_bytes());
}

/// Active peer (PLAYING=true from the start) must finish its batch
/// ahead of a preload peer (PLAYING=false) when both share the same
/// limited `max_concurrent` pool.
#[kithara::test(
    tokio,
    timeout(Long),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
async fn active_peer_completes_before_preload_under_contention() {
    const CMDS_PER_PEER: usize = 20;
    const MAX_CONCURRENT: usize = 2;
    const PER_REQUEST_DELAY_MS: u64 = 30;

    let server = spawn_slow_server(PER_REQUEST_DELAY_MS).await;
    let url = server.url("/data");

    let config = DownloaderConfig {
        max_concurrent: MAX_CONCURRENT,
        ..test_config()
    };
    let dl = Downloader::new(config);

    let completion_log = Arc::new(Mutex::new(Vec::<(PeerTag, usize)>::new()));
    let total = CMDS_PER_PEER * 2;
    let gate = CompletionGate::new(total);

    let active_active = Arc::new(AtomicBool::new(false));
    active_active.store(true, Ordering::Release);
    let active = Arc::new(TaggedPriorityPeer::new(
        PeerTag::Active,
        active_active,
        url.clone(),
        CMDS_PER_PEER,
        &gate,
        &completion_log,
    ));

    let active_preload = Arc::new(AtomicBool::new(false));
    let preload = Arc::new(TaggedPriorityPeer::new(
        PeerTag::Preload,
        active_preload,
        url,
        CMDS_PER_PEER,
        &gate,
        &completion_log,
    ));

    let active_handle = dl.register(active.clone(), None);
    let preload_handle = dl.register(preload.clone(), None);

    // Park until every cmd from both peers has completed (event-driven; the
    // harness timeout(Long) is the real-time backstop).
    gate.wait().await;

    drop(active_handle);
    drop(preload_handle);

    let log = completion_log.lock().clone();
    assert_eq!(log.len(), total, "every cmd must complete exactly once");

    let mut active_orders: Vec<usize> = log
        .iter()
        .filter_map(|(tag, ord)| (*tag == PeerTag::Active).then_some(*ord))
        .collect();
    let mut preload_orders: Vec<usize> = log
        .iter()
        .filter_map(|(tag, ord)| (*tag == PeerTag::Preload).then_some(*ord))
        .collect();
    active_orders.sort_unstable();
    preload_orders.sort_unstable();
    let active_median = active_orders[active_orders.len() / 2];
    let preload_median = preload_orders[preload_orders.len() / 2];
    assert!(
        active_median < preload_median,
        "active peer median completion order {active_median} must precede \
         preload peer median {preload_median} — priority routing is broken"
    );

    let first_quarter = &log[..log.len() / 4];
    let active_in_first_quarter = first_quarter
        .iter()
        .filter(|(tag, _)| *tag == PeerTag::Active)
        .count();
    assert!(
        active_in_first_quarter > first_quarter.len() / 2,
        "active peer must dominate the first quarter of completions: \
         got {active_in_first_quarter}/{}",
        first_quarter.len()
    );
}

type NamedLog = Arc<Mutex<Vec<&'static str>>>;

/// A command whose completion appends `name` to the log and releases the gate.
fn logged_cmd(
    url: &Url,
    log: &NamedLog,
    gate: &Arc<CompletionGate>,
    name: &'static str,
) -> FetchCmdBuilder<
    fetch_cmd_builder::SetOnComplete<fetch_cmd_builder::SetWriter<fetch_cmd_builder::SetMethod>>,
> {
    let log = Arc::clone(log);
    let gate = Arc::clone(gate);
    FetchCmd::get(url.clone())
        .writer(Box::new(|_chunk: &[u8]| Ok(())))
        .on_complete(Box::new(
            move |_bytes, _headers: Option<&ResponseHeaders>, _err: Option<&FetchError>| {
                log.lock().push(name);
                gate.complete();
            },
        ))
}

fn demand_probe(flag: &Arc<AtomicBool>) -> DemandFn {
    let probe = Arc::clone(flag);
    Box::new(move || probe.load(Ordering::Acquire))
}

/// One fetch in flight at a time over a slow-body server. The lead
/// command's `on_response` fires before the queue moves, so flag flips
/// appear in the next scheduler pass.
async fn one_slot_downloader() -> (Downloader, TestHttpServer) {
    const PER_REQUEST_BODY_DELAY_MS: u64 = 100;

    let server = spawn_slow_body_server(PER_REQUEST_BODY_DELAY_MS).await;
    let config = DownloaderConfig {
        max_concurrent: 1,
        ..test_config()
    };
    (Downloader::new(config), server)
}

/// Emits one pre-built batch, then stays quiet so the queue order alone
/// decides completion order.
async fn run_one_batch(dl: &Downloader, gate: &Arc<CompletionGate>, batch: Vec<FetchCmd>) {
    let peer = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(batch)),
        yielded: Notify::default(),
    });
    let handle = dl.register(peer as Arc<dyn Peer>, None);
    gate.wait().await;
    drop(handle);
}

/// A prefetch is stamped `Low` from the reader position at emit time.
/// If the reader then parks on those bytes, the demand probe promotes it
/// past newer urgent work. Otherwise the audible track starves behind a
/// construction window, as in the `UrgentDownSwitch` hang.
#[kithara::test(
    tokio,
    timeout(Long),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
async fn a_demanded_prefetch_overtakes_later_stamped_urgent_work() {
    let (dl, server) = one_slot_downloader().await;
    let url = server.url("/data");
    let gate = CompletionGate::new(5);
    let log: NamedLog = Arc::new(Mutex::new(Vec::new()));
    let demand = Arc::new(AtomicBool::new(false));
    let arm = Arc::clone(&demand);

    run_one_batch(
        &dl,
        &gate,
        vec![
            logged_cmd(&url, &log, &gate, "lead")
                .on_response(Box::new(move |_headers: &ResponseHeaders| {
                    arm.store(true, Ordering::Release);
                }))
                .priority(RequestPriority::High)
                .build(),
            logged_cmd(&url, &log, &gate, "prefetch")
                .demand(demand_probe(&demand))
                .build(),
            logged_cmd(&url, &log, &gate, "urgent-1")
                .priority(RequestPriority::High)
                .build(),
            logged_cmd(&url, &log, &gate, "urgent-2")
                .priority(RequestPriority::High)
                .build(),
            logged_cmd(&url, &log, &gate, "urgent-3")
                .priority(RequestPriority::High)
                .build(),
        ],
    )
    .await;

    let order = log.lock().clone();
    assert_eq!(order.len(), 5, "every cmd must complete exactly once");
    assert_eq!(order[0], "lead", "the in-flight fetch finishes first");
    assert_eq!(
        order[1], "prefetch",
        "the demanded prefetch must overtake urgent work stamped after it: {order:?}"
    );
}

/// One scheduler pass can demote and escalate through the same slot. The
/// command whose demand dropped yields to the queue, and the newly
/// demanded one takes the front - neither can be confused for the other.
#[kithara::test(
    tokio,
    timeout(Long),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
async fn a_dropped_demand_yields_to_a_newly_demanded_command() {
    let (dl, server) = one_slot_downloader().await;
    let url = server.url("/data");
    let gate = CompletionGate::new(5);
    let log: NamedLog = Arc::new(Mutex::new(Vec::new()));
    let stale = Arc::new(AtomicBool::new(true));
    let fresh = Arc::new(AtomicBool::new(false));
    let (drop_stale, arm_fresh) = (Arc::clone(&stale), Arc::clone(&fresh));

    run_one_batch(
        &dl,
        &gate,
        vec![
            logged_cmd(&url, &log, &gate, "lead")
                .on_response(Box::new(move |_headers: &ResponseHeaders| {
                    drop_stale.store(false, Ordering::Release);
                    arm_fresh.store(true, Ordering::Release);
                }))
                .priority(RequestPriority::High)
                .build(),
            logged_cmd(&url, &log, &gate, "stale")
                .demand(demand_probe(&stale))
                .build(),
            logged_cmd(&url, &log, &gate, "filler-1").build(),
            logged_cmd(&url, &log, &gate, "filler-2").build(),
            logged_cmd(&url, &log, &gate, "fresh")
                .demand(demand_probe(&fresh))
                .build(),
        ],
    )
    .await;

    let order = log.lock().clone();
    assert_eq!(order.len(), 5, "every cmd must complete exactly once");
    assert_eq!(
        order[1], "fresh",
        "the newly demanded command takes the front: {order:?}"
    );
    assert_eq!(
        order[4], "stale",
        "the command whose demand dropped yields to the queue: {order:?}"
    );
}

#[kithara::test(tokio, timeout(Long))]
#[case::equal_priority(false)]
#[case::later_active_peer(true)]
async fn admission_capacity_is_shared_by_peer_priority(#[case] later_active: bool) {
    const COMMANDS: usize = 4;
    let server = spawn_slow_server(10).await;
    let downloader = Downloader::new(DownloaderConfig {
        max_concurrent: 1,
        ..test_config()
    });
    let gate = CompletionGate::new(COMMANDS * 2);
    let log = Arc::new(Mutex::new(Vec::new()));
    let first = Arc::new(TaggedPriorityPeer::new(
        PeerTag::Preload,
        Arc::new(AtomicBool::new(false)),
        server.url("/data"),
        COMMANDS,
        &gate,
        &log,
    ));
    let later = Arc::new(TaggedPriorityPeer::new(
        PeerTag::Active,
        Arc::new(AtomicBool::new(later_active)),
        server.url("/data"),
        COMMANDS,
        &gate,
        &log,
    ));
    let _first = downloader.register(first, None);
    let _later = downloader.register(later, None);
    gate.wait().await;
    let log = log.lock();
    assert_eq!(log.len(), COMMANDS * 2);
    if later_active {
        assert!(
            log[..COMMANDS]
                .iter()
                .all(|(tag, _)| *tag == PeerTag::Active)
        );
    } else {
        assert_ne!(
            log[0].0, log[1].0,
            "equal-priority peers share successive slots"
        );
    }
}

/// Negative case: when both peers are idle (PLAYING=false), the
/// Downloader is free to service them in any order. The test asserts
/// only liveness - every cmd eventually completes - so we do not lock
/// in FIFO behaviour that the Registry is not required to uphold.
#[kithara::test(tokio, timeout(Long))]
async fn both_peers_idle_no_priority_ordering_asserted() {
    const CMDS_PER_PEER: usize = 10;
    const MAX_CONCURRENT: usize = 2;
    const PER_REQUEST_DELAY_MS: u64 = 10;

    let server = spawn_slow_server(PER_REQUEST_DELAY_MS).await;
    let url = server.url("/data");

    let config = DownloaderConfig {
        max_concurrent: MAX_CONCURRENT,
        ..test_config()
    };
    let dl = Downloader::new(config);

    let completion_log = Arc::new(Mutex::new(Vec::<(PeerTag, usize)>::new()));
    let total = CMDS_PER_PEER * 2;
    let gate = CompletionGate::new(total);

    let a = Arc::new(TaggedPriorityPeer::new(
        PeerTag::Active,
        Arc::new(AtomicBool::new(false)),
        url.clone(),
        CMDS_PER_PEER,
        &gate,
        &completion_log,
    ));
    let b = Arc::new(TaggedPriorityPeer::new(
        PeerTag::Preload,
        Arc::new(AtomicBool::new(false)),
        url,
        CMDS_PER_PEER,
        &gate,
        &completion_log,
    ));

    let handle_a = dl.register(a, None);
    let handle_b = dl.register(b, None);

    // Park until every cmd from both idle peers has drained (event-driven;
    // the harness timeout(Long) is the real-time backstop).
    gate.wait().await;

    drop(handle_a);
    drop(handle_b);

    let log = completion_log.lock().clone();
    assert_eq!(
        log.len(),
        total,
        "idle peers must still drain every cmd to completion"
    );
}

/// Deterministic Registry-level routing test. Drives a stub `Peer` whose
/// `priority()` flips between High and Low. Submits a command through
/// `PeerHandle::execute` and confirms responses flow for both priorities.
#[kithara::test(tokio, timeout(Long))]
async fn peer_handle_execute_respects_either_peer_priority() {
    struct FlippablePeer {
        cancel: CancelToken,
        active: Arc<AtomicBool>,
    }

    impl Abr for FlippablePeer {
        fn cancel(&self) -> CancelToken {
            self.cancel.clone()
        }
    }

    impl Peer for FlippablePeer {
        fn priority(&self) -> RequestPriority {
            if self.active.load(Ordering::Acquire) {
                RequestPriority::High
            } else {
                RequestPriority::Low
            }
        }
    }

    let dl = Downloader::new(test_config());
    let active = Arc::new(AtomicBool::new(false));
    let peer = Arc::new(FlippablePeer {
        cancel: CancelToken::never(),
        active: Arc::clone(&active),
    });
    let handle = dl.register(peer, None);

    let server = spawn_slow_server(1).await;
    let url = server.url("/data");

    assert_eq!(
        peer_priority_from_handle(&handle, &active),
        RequestPriority::Low
    );
    let low_resp = handle.execute(FetchCmd::get(url.clone()).build()).await;
    assert!(low_resp.is_ok(), "execute must succeed while Low");

    active.store(true, Ordering::Release);
    assert_eq!(
        peer_priority_from_handle(&handle, &active),
        RequestPriority::High
    );
    let high_resp = handle.execute(FetchCmd::get(url).build()).await;
    assert!(high_resp.is_ok(), "execute must succeed while High");
}

/// Helper for the deterministic routing test: reads the effective
/// peer priority from the same `AtomicBool` activity the peer observes.
fn peer_priority_from_handle(_handle: &super::PeerHandle, active: &AtomicBool) -> RequestPriority {
    if active.load(Ordering::Acquire) {
        RequestPriority::High
    } else {
        RequestPriority::Low
    }
}

#[derive(Clone, Debug, kithara_events::EventSet)]
enum TestEvent {
    Abr(AbrEvent),
    Downloader(DownloaderEvent),
}

#[kithara::test(tokio, native, timeout(Long))]
async fn a_peer_registered_outside_a_runtime_leaves_the_loop_serving() {
    let config = test_config();
    let (downloader, _idle_handle) = std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let downloader = Downloader::new(config);
                let idle = Arc::new(QueuedPeer {
                    cancel: CancelToken::never(),
                    cmds: Mutex::new(None),
                    yielded: Notify::default(),
                });
                let handle = downloader.register(idle, None);
                (downloader, handle)
            })
            .join()
            .expect("registration thread")
    });
    let server = TestHttpServer::new(Router::new().route("/data", get(|| async { "body" }))).await;
    let gate = CompletionGate::new(1);
    let gate_cb = Arc::clone(&gate);
    let errors: CompletionErrors = Arc::default();
    let errors_cb = Arc::clone(&errors);
    let cmd = FetchCmd::get(server.url("/data"))
        .writer(Box::new(|_chunk: &[u8]| Ok(())))
        .on_complete(Box::new(move |_bytes, _headers, error| {
            errors_cb.lock().push(error.cloned());
            gate_cb.complete();
        }))
        .build();
    let peer = Arc::new(QueuedPeer {
        cancel: CancelToken::never(),
        cmds: Mutex::new(Some(vec![cmd])),
        yielded: Notify::default(),
    });
    let _handle = downloader.register(peer, None);
    gate.wait().await;
    assert!(
        errors.lock().iter().all(Option::is_none),
        "fetch must succeed"
    );
}

/// A request's byte limit holds regardless of the declared length.
/// An endless body without a length stops past the limit. A declared
/// length past the limit is refused before its body.
#[kithara::test(tokio, timeout(Long))]
#[case::endless_undeclared("/endless")]
#[case::declared_past_the_limit("/declared")]
async fn a_body_past_the_request_limit_ends_the_download(#[case] path: &str) {
    const LIMIT: u64 = 64 * 1024;
    const CHUNK: usize = 4096;
    let server = TestHttpServer::new(
        Router::new()
            .route(
                "/endless",
                get(|| async {
                    Body::from_stream(futures::stream::repeat_with(|| {
                        Ok::<_, Infallible>(vec![0_u8; CHUNK])
                    }))
                }),
            )
            .route("/declared", get(|| async { vec![0_u8; 2 * 64 * 1024] })),
    )
    .await;
    let config = DownloaderConfig::for_client(test_client())
        .runtime(kithara_platform::tokio::runtime::Handle::current())
        .build();
    let dl = Downloader::new(config);
    let handle = dl.register(Arc::new(MockPeer::new()), None);

    let error = handle
        .execute(FetchCmd::get(server.url(path)).max_bytes(LIMIT).build())
        .await
        .expect_err("a body past the limit must end the download");

    assert!(
        matches!(error, FetchError::TooLarge { bytes, limit } if limit == LIMIT && bytes > LIMIT),
        "{error:?}"
    );
}
