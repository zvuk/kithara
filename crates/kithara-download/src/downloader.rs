use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use futures::task::AtomicWaker;
use kithara_abr::{Abr, AbrController, AbrPeerId};
use kithara_events::EventBus;
use kithara_platform::{
    CancelScope, CancelToken, SerialLane,
    sync::{Arc, Mutex},
    time::Duration,
    tokio,
    tokio::sync::mpsc,
};
use kithara_test_utils::kithara;

use super::{
    peer::{Peer, PeerHandle, PeerInner},
    registry::{FetchProgress, Registry},
};
use crate::RequestId;

/// How the downloader reaches its runtime: the lane fetch completions settle
/// on, and the task the download loop runs as.
#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use kithara_platform::{
        SerialLane,
        sync::Arc,
        tokio::{sync::mpsc, task},
    };

    use super::{Downloader, DownloaderInner, RegisteredPeerEntry};
    use crate::config::DownloaderConfig;

    /// The lane fetch completions settle on, bound to the configured runtime.
    pub(super) fn lane(config: &DownloaderConfig) -> SerialLane {
        SerialLane::new(config.runtime.clone())
    }

    pub(super) fn spawn_run(
        inner: Arc<DownloaderInner>,
        rx: mpsc::UnboundedReceiver<RegisteredPeerEntry>,
    ) {
        let handle = inner.config.runtime.clone();
        task::spawn_on(&handle, Downloader::run(inner, rx));
    }
}

/// How the downloader reaches its runtime: an unbound lane, and the loop on
/// a dedicated Web Worker.
#[cfg(target_arch = "wasm32")]
mod platform {
    use kithara_platform::{
        SerialLane,
        sync::Arc,
        thread::{keep_worker_alive, spawn},
        tokio::{sync::mpsc, task},
    };

    use super::{Downloader, DownloaderInner, RegisteredPeerEntry};
    use crate::config::DownloaderConfig;

    pub(super) fn lane(_config: &DownloaderConfig) -> SerialLane {
        SerialLane::default()
    }

    /// Runs the download loop on a dedicated Web Worker: the decoder blocks the engine worker in
    /// `wait_range` via `Atomics.wait`, so a `spawn_local` loop on that same worker would never be
    /// polled and its fetches would never complete the bytes the blocking read waits for.
    pub(super) fn spawn_run(
        inner: Arc<DownloaderInner>,
        rx: mpsc::UnboundedReceiver<RegisteredPeerEntry>,
    ) {
        spawn(move || {
            keep_worker_alive();
            drop(task::spawn(Downloader::run(inner, rx)));
        });
    }
}

/// Unified downloader — sole HTTP client owner and fetch orchestrator.
///
/// Created once at the application level, then shared (via [`Clone`]) across
/// protocol configs. Owns the [`kithara_net::HttpClient`] and the runtime handle.
/// Protocols obtain a [`PeerHandle`] via [`register`](Self::register) and
/// issue fetches through [`PeerHandle::execute`]. The download loop runs while
/// any clone or [`PeerHandle`] is alive, and stops when the last one drops.
#[derive(Clone, derive_more::Debug, kithara_config::ConfigOwner)]
#[config_owner(super::DownloaderConfig, inner.config)]
pub struct Downloader {
    #[debug(skip)]
    inner: Arc<DownloaderInner>,
    #[debug(skip)]
    _owner: Arc<LoopOwner>,
}

/// Held by every user-facing handle, [`Downloader`] clones and [`PeerHandle`]s
/// alike, and never by the download loop: when the last handle goes, the loop's
/// own subtree is cancelled, so a loop can never keep itself running.
struct LoopOwner {
    cancel: CancelToken,
}

impl Drop for LoopOwner {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Peer registration entry sent to the download loop.
pub(super) struct RegisteredPeerEntry {
    /// ABR peer identifier assigned at registration. The Registry stamps
    /// every proactively-scheduled `InternalCmd` with this id so the
    /// Downloader can credit bandwidth samples to the right peer.
    pub(super) peer_id: AbrPeerId,
    /// Initial event destination supplied by the registering owner.
    pub(super) bus: Option<EventBus>,
    pub(super) peer: Arc<dyn Peer>,
    /// Handle's cancel token. Fires from `PeerInner::Drop` when the last
    /// `PeerHandle` clone is released, letting the [`Registry`] drop the
    /// peer entry (and its `Arc<dyn Peer>`).
    pub(super) cancel: CancelToken,
    pub(super) cmd_rx: mpsc::Receiver<super::peer::InternalCmd>,
}

/// Shared inner state for the downloader.
///
/// Both [`Downloader`] and [`PeerHandle`] hold an `Arc` to this; cloning
/// either is just an Arc bump.
pub(super) struct DownloaderInner {
    /// Shared ABR controller. One per Downloader — peers register through
    /// `register()` and fetch-completion hooks call
    /// `controller.record_bandwidth(...)` automatically.
    pub(super) abr: Arc<AbrController>,
    /// Waker fired when a fetch task completes (inflight decremented).
    /// Wakes `poll_fn` in `Registry::tick` so it can spawn more work.
    pub(super) fetch_waker: Arc<AtomicWaker>,
    /// Global in-flight fetch counter. Limits total concurrent HTTP
    /// connections across all peers and command types.
    pub(super) inflight: Arc<AtomicUsize>,
    /// Live Low-priority in-flight fetch counter. Tracks total Low occupancy
    /// across all `process()` calls so the urgent-slot reserve is enforced
    /// against cumulative Low dispatches, not per-batch.
    pub(super) inflight_low: Arc<AtomicUsize>,
    /// Streaming completions and queued cancellations settle on this lane, so
    /// fetches that finish together share one blocking-pool thread.
    pub(super) lane: SerialLane,
    pub(super) cancel: CancelToken,
    pub(super) config: super::config::DownloaderConfig,
    /// Receiver — taken once by [`ensure_spawned`](Downloader::ensure_spawned).
    pub(super) register_rx: Mutex<Option<mpsc::UnboundedReceiver<RegisteredPeerEntry>>>,
    /// Sender for registering new peers (cold path).
    pub(super) register_tx: mpsc::UnboundedSender<RegisteredPeerEntry>,
    /// Monotonic source of [`crate::RequestId`]s assigned to
    /// every command this Downloader accepts. Starts at 1 (`NonZero`
    /// invariant); never wraps in practice (`u64`).
    next_request_id: AtomicU64,
}

impl DownloaderInner {
    /// Allocate a fresh [`crate::RequestId`].
    pub(super) fn next_request_id(&self) -> RequestId {
        let raw = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let nz = std::num::NonZeroU64::new(raw.max(1))
            .expect("BUG: next_request_id starts at 1; fetch_add never yields 0");
        RequestId::new(nz)
    }
}

impl Downloader {
    /// Hang-detector timeout for the downloader run loop. 60 s covers
    /// the worst legitimate quiet period (single peer waiting on a
    /// slow first byte) without delaying real-deadlock diagnostics.
    const HANG_TIMEOUT: Duration = Duration::from_secs(60);

    /// Create a new downloader from configuration.
    ///
    /// Retains `config.client` (a clone of the caller's [`kithara_net::HttpClient`])
    /// and the shared [`AbrController`] from `config.abr_settings`.
    ///
    /// Composed/standalone seam: a `Some` parent makes this token its child; `None` makes it its
    /// own root. The loop, peer scopes, and the shared ABR controller all derive from this token.
    #[must_use]
    pub fn new(mut config: super::DownloaderConfig) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = CancelScope::new(config.cancel.clone()).token();
        let mut abr_settings = std::mem::take(&mut config.abr_settings);
        abr_settings.cancel = Some(cancel.clone());
        let abr = AbrController::new(abr_settings);
        let lane = platform::lane(&config);
        Self {
            _owner: Arc::new(LoopOwner {
                cancel: cancel.clone(),
            }),
            inner: Arc::new(DownloaderInner {
                config,
                abr,
                cancel,
                inflight: Arc::new(AtomicUsize::new(0)),
                inflight_low: Arc::new(AtomicUsize::new(0)),
                lane,
                fetch_waker: Arc::new(AtomicWaker::new()),
                register_tx: tx,
                register_rx: Mutex::new(Some(rx)),
                next_request_id: AtomicU64::new(1),
            }),
        }
    }

    /// Ensure the download loop is running (lazy spawn on first register
    /// in an async-capable context).
    fn ensure_spawned(&self) {
        let Some(rx) = self.inner.register_rx.lock().take() else {
            return;
        };
        platform::spawn_run(Arc::clone(&self.inner), rx);
    }

    pub(super) fn next_request_id(&self) -> RequestId {
        self.inner.next_request_id()
    }

    /// Register a peer and return its [`PeerHandle`].
    ///
    /// Double-registers the peer: fetch channel through the download loop
    /// and ABR state through the shared controller. The returned handle's
    /// `Drop` unregisters both. The initial `bus` is installed before the
    /// download loop can poll the peer.
    pub fn register(&self, peer: Arc<dyn Peer>, bus: Option<EventBus>) -> PeerHandle {
        self.ensure_spawned();
        let cancel = CancelScope::new(Some(self.inner.cancel.clone()));
        let cancel_token = cancel.token();
        let (cmd_tx, cmd_rx) = mpsc::channel(self.inner.config.peer_cmd_channel_capacity);

        let abr_peer: Arc<dyn Abr> = Arc::clone(&peer) as Arc<dyn Abr>;
        let mut abr_handle = self.inner.abr.register(&abr_peer);
        if let Some(bus) = &bus {
            abr_handle = abr_handle.with_bus(bus.clone());
        }
        let peer_id = abr_handle.peer_id();

        let entry = RegisteredPeerEntry {
            peer,
            cmd_rx,
            peer_id,
            cancel: cancel_token,
            bus: bus.clone(),
        };
        self.inner.register_tx.send(entry).ok();
        PeerHandle::new(
            PeerInner::builder()
                .downloader(self.clone())
                .cancel(cancel)
                .cmd_tx(cmd_tx)
                .maybe_bus(bus)
                .abr(abr_handle)
                .build(),
        )
    }

    /// Drive registry priorities and batches without dropping `process()` at a competing select arm:
    /// unspawned commands own completion callbacks that must settle their claims.
    /// Watchdog progress resets on `Advanced`, ignores legitimate `Idle`, and counts only `Stalled`.
    #[kithara::hang_watchdog(timeout = Self::HANG_TIMEOUT)]
    async fn run(
        inner: Arc<DownloaderInner>,
        mut register_rx: mpsc::UnboundedReceiver<RegisteredPeerEntry>,
    ) {
        let mut registry = Registry::new(inner.lane.clone());

        loop {
            let progress = tokio::select! {
                biased;
                () = inner.cancel.cancelled() => break,
                p = registry.tick(&inner, &mut register_rx) => p,
            };

            match progress {
                FetchProgress::Advanced => {
                    hang_reset!();
                }
                FetchProgress::Stalled => {
                    hang_tick!();
                }
                FetchProgress::Idle => {}
            }
        }
        registry.shutdown().await;
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::sync::atomic::Ordering;

    use kithara_net::{HttpClient, NetOptions};
    use kithara_platform::tokio::task;
    use kithara_test_utils::{bufpool::pools, cancel_token, kithara};

    use super::*;
    use crate::batch::AdmissionLimits;

    #[kithara::test(tokio)]
    async fn admission_limits_from_seeds_capacity_and_low_capacity() {
        let downloader = Downloader::new(
            crate::DownloaderConfig::for_client(HttpClient::new(
                NetOptions::default(),
                pools(),
                cancel_token(),
            ))
            .runtime(tokio::runtime::Handle::current())
            .max_concurrent(3)
            .urgent_slot_reserve(1)
            .build(),
        );
        downloader.inner.inflight.store(2, Ordering::Relaxed);
        downloader.inner.inflight_low.store(2, Ordering::Relaxed);

        let limits = AdmissionLimits::from(&*downloader.inner);
        assert_eq!(limits.capacity, 1, "max 3 - inflight 2");
        assert_eq!(
            limits.low_capacity, 0,
            "max 3 - reserve 1 - inflight_low 2 leaves no Low room"
        );
    }

    #[kithara::test(tokio, native, timeout(Long))]
    async fn an_unused_registry_closes_outside_its_runtime() {
        let downloader = Downloader::new(
            crate::DownloaderConfig::for_client(HttpClient::new(
                NetOptions::default(),
                pools(),
                cancel_token(),
            ))
            .runtime(tokio::runtime::Handle::current())
            .build(),
        );
        let registry = Registry::new(downloader.inner.lane.clone());
        let closer = std::thread::spawn(move || {
            assert!(tokio::runtime::Handle::try_current().is_err());
            drop(registry);
        });
        task::spawn_sync(move || closer.join())
            .await
            .expect("closer joined")
            .expect("first lane submission needs no thread-local runtime");
        assert_eq!(downloader.inner.lane.spawn(|| 7).await, Ok(7));
    }
}
