#![forbid(unsafe_code)]

use std::task::{Context, Poll, Waker};

use kithara_abr::{
    Abr, AbrMode, AbrProgressSnapshot, AbrState, AbrTicket, PendingAbrDecision, VariantInfo,
};
use kithara_assets::ResourceKey;
use kithara_bufpool::HasPool;
use kithara_download::{FetchCmd, Peer, RequestPriority};
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex, Weak},
    time::Instant,
    tokio::sync::mpsc,
};
use kithara_stream::{Activity, DeferredWake, WorkerWake};
use kithara_test_utils::kithara;

use super::track::{HlsTrackState, PollOutcome};
use crate::{stream::HlsCoord, variant::PlanCtx};

struct PeerPollWake<S>(Weak<HlsPeer<S>>)
where
    S: HasPool<u8> + Send + Sync + 'static;

impl<S> WorkerWake for PeerPollWake<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn defer(&self) {
        if let Some(peer) = self.0.upgrade() {
            peer.reader_advanced.arm();
        }
    }

    fn wake(&self) {
        if let Some(peer) = self.0.upgrade() {
            peer.wake_poll();
        }
    }
}

/// Only the transition owner can settle a pending ABR claim.
#[derive(Clone)]
pub(crate) struct AbrTransitions(Arc<AbrState>);

impl AbrTransitions {
    pub(crate) fn new(state: Arc<AbrState>) -> Self {
        Self(state)
    }

    pub(crate) fn abort_pending(&self, ticket: AbrTicket) -> bool {
        self.0.abort_pending(ticket)
    }

    pub(crate) fn commit_pending(&self, claim: PendingAbrDecision, now: Instant) -> bool {
        self.0.commit_pending(claim, now)
    }
}

/// HLS peer - one per track. Pre-init:`poll_next` returns Pending.
/// After [`activate`](Self::activate): each `poll_next` drains seek/ABR
/// commit/eviction events and asks the active [`HlsVariant`] for the
/// next batch of `FetchCmd`s (thin event router per spec).
pub(crate) struct HlsPeer<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    abr: Arc<AbrState>,
    activity: Activity,
    reader_advanced: Arc<DeferredWake>,
    state: Mutex<Option<HlsTrackState<S>>>,
    cancel: CancelToken,
    pending_waker: Mutex<Option<Waker>>,
    /// Single source of truth for variant metadata visible to ABR
    /// controller through [`Abr::variants()`] and to UI/FFI through
    /// `AbrHandle::current_variant()`. Populated once by
    /// [`Self::set_abr_variants`] after the master + media playlists
    /// have been parsed; never mutated again for the peer's lifetime.
    variants: Mutex<Vec<VariantInfo>>,
}

impl<S> HlsPeer<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn new(activity: Activity, initial_mode: AbrMode, cancel: CancelToken) -> Self {
        let abr = Arc::new(AbrState::new(initial_mode));
        Self {
            activity,
            abr,
            cancel,
            state: Mutex::new(None),
            pending_waker: Mutex::default(),
            variants: Mutex::default(),
            reader_advanced: Arc::new(DeferredWake::default()),
        }
    }

    pub(crate) fn transitions(&self) -> AbrTransitions {
        AbrTransitions::new(Arc::clone(&self.abr))
    }

    pub(crate) fn activate(
        self: &Arc<Self>,
        coord: Arc<HlsCoord<S>>,
        eviction_rx: mpsc::UnboundedReceiver<ResourceKey>,
        refresh: Option<super::live::LiveRefresh<S>>,
    ) {
        let target: Arc<dyn WorkerWake> = Arc::new(PeerPollWake(Arc::downgrade(self)));
        self.reader_advanced.set_target(Arc::clone(&target));
        coord.set_peer_wake(Arc::clone(&self.reader_advanced), target);

        let initial_seg = coord
            .find_at_offset(coord.position())
            .map_or(0, |(idx, _, _)| idx);
        let active = coord.active();
        let plan_ctx = PlanCtx {
            bus: active.event_bus(),
            ..coord.plan.clone()
        };
        active.rebuild(&plan_ctx, initial_seg);

        {
            let mut guard = self.state.lock();
            *guard = Some(HlsTrackState::new(coord, initial_seg, eviction_rx, refresh));
        }

        let pending_waker = self.pending_waker.lock().take();
        if let Some(waker) = pending_waker {
            waker.wake();
        }
    }

    pub(crate) fn reader_wake(&self) -> Arc<DeferredWake> {
        Arc::clone(&self.reader_advanced)
    }

    pub(crate) fn set_abr_variants(&self, variants: Vec<VariantInfo>) {
        *self.variants.lock() = variants;
    }

    pub(crate) fn teardown(&self) {
        let state = self.state.lock().take();
        drop(state);
    }

    fn wake_poll(&self) {
        let waker = self
            .state
            .lock()
            .as_mut()
            .and_then(|state| {
                state.coord.dispatch_inputs_changed();
                state.waker.clone()
            })
            .or_else(|| self.pending_waker.lock().clone());
        tracing::trace!(found = waker.is_some(), "hls peer wake requested");
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<S> Abr for HlsPeer<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }

    fn progress(&self) -> Option<AbrProgressSnapshot> {
        let (session, segment) = {
            let guard = self.state.lock();
            let state = guard.as_ref()?;
            (state.coord.active_session(), state.reader_segment)
        };
        session.variant().progress(segment as usize)
    }

    fn state(&self) -> Option<Arc<AbrState>> {
        Some(Arc::clone(&self.abr))
    }

    fn variants(&self) -> Vec<VariantInfo> {
        self.variants.lock().clone()
    }

    fn wake(&self) {
        let signal = self.state.lock().as_ref().map(|state| state.coord.signal());
        self.reader_advanced.notify_now();
        if let Some(signal) = signal {
            signal.wake_worker();
        }
        self.wake_poll();
    }
}

impl<S> Peer for HlsPeer<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    #[kithara::probe]
    fn poll_next(&self, cx: &mut Context<'_>, budget: usize) -> Poll<Option<Vec<FetchCmd>>> {
        let outcome = match self.poll_state_phase(cx) {
            PollPhase::NotActivated => return Poll::Pending,
            PollPhase::Terminated => {
                self.teardown();
                return Poll::Ready(None);
            }
            PollPhase::Continue(o) => *o,
        };

        let plan_changed = outcome.needs_retick || !outcome.evictions.is_empty();
        for key in outcome.evictions {
            outcome
                .coord
                .broadcast_eviction(&outcome.ctx, &key, outcome.seg_at_reader);
        }

        if let Some(state) = self.state.lock().as_mut() {
            if plan_changed {
                state.coord.dispatch_inputs_changed();
            }
            let poll = state.dispatch.poll(cx, &outcome.coord, outcome.ctx, budget);
            state.coord.refresh_cached();
            poll
        } else {
            Poll::Ready(None)
        }
    }

    fn priority(&self) -> RequestPriority {
        if self.activity.is_playing() {
            RequestPriority::High
        } else {
            RequestPriority::Low
        }
    }
}

enum PollPhase<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    NotActivated,
    Terminated,
    Continue(Box<PollOutcome<S>>),
}

impl<S> HlsPeer<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn poll_state_phase(&self, cx: &mut Context<'_>) -> PollPhase<S> {
        let mut guard = self.state.lock();
        let Some(state) = guard.as_mut() else {
            *self.pending_waker.lock() = Some(cx.waker().clone());
            return PollPhase::NotActivated;
        };
        let Some(outcome) = state.reconcile(cx) else {
            return PollPhase::Terminated;
        };
        drop(guard);
        if outcome.needs_retick {
            outcome.coord.abr.reevaluate();
        }

        PollPhase::Continue(Box::new(outcome))
    }
}

#[cfg(test)]
mod tests {
    use kithara_stream::ActivityWriter;

    use super::*;

    #[kithara::test]
    fn abr_cancel_observes_the_hls_track_scope() {
        let track_cancel = CancelToken::never();
        let writer = ActivityWriter::new();
        let peer: HlsPeer<crate::test_pools::TestPools> =
            HlsPeer::new(writer.reader(), AbrMode::default(), track_cancel.clone());
        let observed = Abr::cancel(&peer);

        assert!(!observed.is_cancelled());
        track_cancel.cancel();
        assert!(observed.is_cancelled());
    }
}
