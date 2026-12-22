use std::io::{Error as IoError, ErrorKind};

use arc_swap::ArcSwap;
use kithara_abr::{AbrDecision, AbrReason, PendingAbrClaim, PendingAbrDecision, VariantIndex};
use kithara_bufpool::HasPool;
use kithara_download::FetchCmd;
use kithara_platform::{
    sync::{Arc, Mutex, MutexGuard, Retired},
    time::{Duration, Instant},
};
use kithara_stream::{
    MediaInfo, OpenedVariantReader, OutgoingDisposition, ReaderProfile, SourceError, SourcePhase,
    StreamError, StreamResult, VariantPromotion, VariantReaderPlan, VariantReaderTake,
    VariantTransition, VariantTransitionId,
};
use kithara_test_utils::kithara;
use tracing::debug;

use super::super::{
    coord::{HlsCoord, variant_switch_target_time},
    session::HlsSession,
};
use crate::variant::HlsVariant;

pub(in crate::stream) struct SessionSlots<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    publication: ArcSwap<ResidentSessions<S>>,
    pub(super) transition: Mutex<TransitionState<S>>,
}

struct ResidentSessions<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    active: Arc<HlsSession<S>>,
    incoming: Option<Arc<HlsSession<S>>>,
}

impl<S> ResidentSessions<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    const fn one(session: Arc<HlsSession<S>>) -> Self {
        Self {
            active: session,
            incoming: None,
        }
    }

    const fn two(active: Arc<HlsSession<S>>, incoming: Arc<HlsSession<S>>) -> Self {
        Self {
            active,
            incoming: Some(incoming),
        }
    }
}

impl<S> SessionSlots<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(in crate::stream) fn new(active: Arc<HlsSession<S>>) -> Self {
        Self {
            publication: ArcSwap::from_pointee(ResidentSessions::one(active)),
            transition: Mutex::new(TransitionState {
                incoming: None,
                retired: Retired::default(),
            }),
        }
    }

    pub(in crate::stream) fn active(&self) -> Arc<HlsSession<S>> {
        Arc::clone(&self.publication.load().active)
    }

    pub(in crate::stream) fn incoming_session(&self) -> Option<Arc<HlsSession<S>>> {
        self.publication.load().incoming.as_ref().map(Arc::clone)
    }

    /// Retain replaced snapshots until readers release them; only writers reclaim.
    fn publish(&self, state: &mut TransitionState<S>, residents: ResidentSessions<S>) {
        let displaced = self.publication.swap(Arc::new(residents));
        state.retired.retire(displaced);
    }

    fn publish_exact_one(&self, state: &mut TransitionState<S>, session: Arc<HlsSession<S>>) {
        self.publish(state, ResidentSessions::one(session));
    }

    pub(super) fn publish_exact_two(
        &self,
        state: &mut TransitionState<S>,
        active: Arc<HlsSession<S>>,
        incoming: Arc<HlsSession<S>>,
    ) {
        self.publish(state, ResidentSessions::two(active, incoming));
    }

    pub(in crate::stream) fn reader_floor(&self, variant: usize, reader: u32) -> Option<u32> {
        let residents = self.publication.load();
        std::iter::once(&residents.active)
            .chain(residents.incoming.as_ref())
            .filter(|session| session.variant_index() == variant)
            .filter_map(|s| s.variant().published_reader_segment(s.position()))
            .chain((residents.active.variant_index() == variant).then_some(reader))
            .min()
    }

    #[cfg(test)]
    pub(in crate::stream) fn resident_count(&self) -> usize {
        if self.publication.load().incoming.is_some() {
            2
        } else {
            1
        }
    }

    pub(in crate::stream) fn transition_demand_in_flight(
        &self,
        transition: VariantTransition,
    ) -> bool {
        self.publication
            .load()
            .incoming
            .as_ref()
            .is_some_and(|session| {
                session.transition() == Some(transition)
                    && matches!(
                        session.wait_phase(),
                        SourcePhase::WaitingDemand | SourcePhase::Ready
                    )
            })
    }
}

pub(super) enum AdmittedClaim<'a, S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    Locked {
        landing_time: Duration,
        media_info: MediaInfo,
        profile: ReaderProfile,
        transition: VariantTransition,
    },
    Ready {
        claim: PendingAbrDecision,
        state: MutexGuard<'a, TransitionState<S>>,
    },
}

pub(super) struct TransitionState<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) incoming: Option<IncomingSlot<S>>,
    retired: Retired<ResidentSessions<S>>,
}

pub(super) struct IncomingSlot<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) session: Arc<HlsSession<S>>,
    pub(super) landing_time: Duration,
    pub(super) reader: Option<OpenedVariantReader>,
    pub(super) claim: PendingAbrDecision,
    pub(super) profile: ReaderProfile,
    pub(super) transition: VariantTransition,
}

impl<S> HlsCoord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(in crate::stream) fn abort_variant(&self, transition: VariantTransition) -> bool {
        let mut state = self.sessions.transition.lock();
        if state
            .incoming
            .as_ref()
            .is_none_or(|slot| slot.transition != transition)
        {
            return false;
        }
        self.discard_incoming(&mut state, true);
        drop(state);
        self.reopen_parked_peer();
        true
    }

    pub(crate) fn active_session(&self) -> Arc<HlsSession<S>> {
        self.sessions.active()
    }

    pub(super) fn admit_pending_claim(
        &self,
        expected_transition: Option<VariantTransition>,
    ) -> StreamResult<Option<AdmittedClaim<'_, S>>> {
        let state = self.sessions.transition.lock();
        match self.abr.pending_claim() {
            PendingAbrClaim::Absent => {
                self.discard_incoming_and_reopen(state, true);
                Ok(None)
            }
            PendingAbrClaim::Locked(claim) => {
                if let Some(slot) = state.incoming.as_ref()
                    && slot.claim == claim
                {
                    if expected_transition.is_some_and(|expected| slot.transition != expected) {
                        return Ok(None);
                    }
                    let active_matches =
                        self.variant_index() == slot.transition.active_variant().get();
                    if !active_matches {
                        self.discard_incoming_and_reopen(state, false);
                        return Ok(None);
                    }
                    return Ok(Some(AdmittedClaim::Locked {
                        landing_time: slot.landing_time,
                        media_info: slot.session.media_info(),
                        profile: slot.profile,
                        transition: slot.transition,
                    }));
                }
                self.discard_incoming_and_reopen(state, true);
                Ok(None)
            }
            PendingAbrClaim::Ready(claim) => Ok(Some(AdmittedClaim::Ready { claim, state })),
            _ => Err(unsupported_pending_claim()),
        }
    }

    pub(in crate::stream) fn cancel_incoming_for_seek(&self) {
        let mut state = self.sessions.transition.lock();
        self.discard_incoming(&mut state, false);
    }

    /// The claim is still the pending one and the active variant has not moved.
    pub(super) fn claim_still_current(
        &self,
        claim: PendingAbrDecision,
        transition: VariantTransition,
    ) -> bool {
        let pending = match self.abr.pending_claim() {
            PendingAbrClaim::Ready(current) | PendingAbrClaim::Locked(current) => current == claim,
            _ => false,
        };
        pending && self.variant_index() == transition.active_variant().get()
    }

    /// Logging here is the only witness that a variant switch ended through `abort_intent` without ever
    /// committing, since no tick source re-derives that pending decision afterward.
    #[kithara::probe(abort_intent)]
    pub(super) fn discard_incoming(
        &self,
        state: &mut TransitionState<S>,
        abort_intent: bool,
    ) -> bool {
        let Some(slot) = state.incoming.take() else {
            return false;
        };
        debug!(
            transition = ?slot.transition,
            abort_intent,
            reader_untaken = slot.reader.is_some(),
            "discarding incoming variant session"
        );
        let active = self.active_session();
        self.sessions.publish_exact_one(state, active);
        slot.session.abort();
        if abort_intent {
            let _ = self.abr_state.abort_pending(slot.claim.ticket());
        }
        true
    }

    pub(super) fn discard_incoming_and_reopen(
        &self,
        mut state: MutexGuard<'_, TransitionState<S>>,
        abort_intent: bool,
    ) {
        let discarded = self.discard_incoming(&mut state, abort_intent);
        drop(state);
        if discarded {
            self.reopen_parked_peer();
        }
    }

    /// Drops an incoming slot left by another claim or transition; the intent is
    /// aborted only when the slot belonged to a different claim.
    pub(super) fn discard_other_incoming(
        &self,
        state: &mut TransitionState<S>,
        claim: PendingAbrDecision,
    ) -> bool {
        state
            .incoming
            .as_ref()
            .map(|slot| slot.claim != claim)
            .is_some_and(|abort_intent| self.discard_incoming(state, abort_intent))
    }
}

impl<S> HlsCoord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Fetches for the variant that is audible right now.
    ///
    /// While an incoming slot exists, the audible session stays within its owed window.
    /// Its look-ahead was retired at slot install; refilling it would starve construction.
    /// The downloader runs queued packs only when a slot frees.
    pub(crate) fn dispatch_active(
        &self,
        ctx: &crate::variant::PlanCtx<S>,
        budget: usize,
    ) -> Vec<FetchCmd> {
        let latch = self
            .sessions
            .transition
            .lock()
            .incoming
            .as_ref()
            .map(|slot| slot.landing_time);
        let session = self.active_session();
        let commands = latch.map_or_else(
            || session.dispatch(ctx, budget),
            |latch| session.dispatch_owed(ctx, budget, latch),
        );
        self.retire_outgoing_lookahead(&session);
        commands
    }

    /// Emit high-priority construction fetches within the peer budget so audible work cannot starve them.
    /// While the slot retains its reader, cap requests at the construction window; after transfer,
    /// serve the priming decoder's reader position.
    pub(crate) fn dispatch_incoming(
        &self,
        ctx: &crate::variant::PlanCtx<S>,
        budget: usize,
    ) -> Vec<FetchCmd> {
        let incoming = self
            .sessions
            .transition
            .lock()
            .incoming
            .as_ref()
            .map(|slot| (Arc::clone(&slot.session), slot.reader.is_some()));
        match incoming {
            None => Vec::new(),
            Some((session, true)) => session.dispatch_constructing(ctx, budget),
            Some((session, false)) => session.dispatch(ctx, budget),
        }
    }

    pub(crate) fn has_incoming(&self) -> bool {
        self.sessions.transition.lock().incoming.is_some()
    }

    /// The variant a transition switches to; a missing one aborts the claim.
    pub(super) fn incoming_target(
        &self,
        transition: VariantTransition,
        claim: PendingAbrDecision,
    ) -> StreamResult<&Arc<HlsVariant<S>>> {
        self.variants
            .get(transition.incoming_variant().get())
            .ok_or_else(|| {
                let _ = self.abr_state.abort_pending(claim.ticket());
                StreamError::Source(SourceError::VariantNotFound(format!(
                    "incoming variant {}",
                    transition.incoming_variant().get()
                )))
            })
    }

    #[kithara::probe(has_incoming = self.has_incoming())]
    pub(in crate::stream) fn plan_variant_reader(
        &self,
        landing: Option<Duration>,
    ) -> StreamResult<Option<VariantReaderPlan>> {
        let (claim, mut state) = match self.admit_pending_claim(None)? {
            None => return Ok(None),
            Some(AdmittedClaim::Locked {
                landing_time,
                media_info,
                transition,
                ..
            }) => {
                return Ok(Some(VariantReaderPlan::new(
                    transition,
                    media_info,
                    landing_time,
                )));
            }
            Some(AdmittedClaim::Ready { claim, state }) => (claim, state),
        };
        let transition = transition_for_claim(claim, VariantIndex::new(self.variant_index()));

        if let Some(slot) = state.incoming.as_ref()
            && slot.transition == transition
        {
            return Ok(Some(VariantReaderPlan::new(
                transition,
                slot.session.media_info(),
                slot.landing_time,
            )));
        }
        let discarded = self.discard_other_incoming(&mut state, claim);
        drop(state);
        if discarded {
            self.reopen_parked_peer();
        }

        let target = self.incoming_target(transition, claim)?;
        if !self.claim_still_current(claim, transition) {
            let _ = self.abr_state.abort_pending(claim.ticket());
            return Ok(None);
        }

        let landing_time = variant_switch_target_time(self.playhead_read().as_ref(), landing);
        Ok(Some(VariantReaderPlan::new(
            transition,
            target.media_info(),
            landing_time,
        )))
    }
}

impl<S> HlsCoord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn promote_incoming(&self, transition: VariantTransition) -> VariantPromotion {
        let mut state = self.sessions.transition.lock();
        let Some(slot) = state.incoming.as_ref() else {
            return VariantPromotion::Stale;
        };
        if slot.transition != transition {
            return VariantPromotion::Stale;
        }
        match self.abr.pending_claim() {
            PendingAbrClaim::Locked(claim) if claim == slot.claim => {
                return VariantPromotion::Deferred;
            }
            PendingAbrClaim::Locked(_) | PendingAbrClaim::Absent => {
                self.discard_incoming(&mut state, true);
                return VariantPromotion::Stale;
            }
            PendingAbrClaim::Ready(claim)
                if claim != slot.claim
                    || self.variant_index() != transition.active_variant().get() =>
            {
                self.discard_incoming(&mut state, true);
                return VariantPromotion::Stale;
            }
            PendingAbrClaim::Ready(_) => {}
            _ => return VariantPromotion::Stale,
        }
        if slot.reader.is_some() {
            return VariantPromotion::Deferred;
        }
        let Some(slot) = state.incoming.take() else {
            return VariantPromotion::Stale;
        };
        let outgoing = self.active_session();
        let now = Instant::now();
        if !self.abr_state.commit_pending(slot.claim, now) {
            let claim_matches = match self.abr.pending_claim() {
                PendingAbrClaim::Ready(current) | PendingAbrClaim::Locked(current) => {
                    current == slot.claim
                }
                _ => false,
            };
            let active_matches = self.variant_index() == transition.active_variant().get();
            if claim_matches && active_matches {
                state.incoming = Some(slot);
                return VariantPromotion::Deferred;
            }
            self.sessions.publish_exact_one(&mut state, outgoing);
            slot.session.abort();
            return VariantPromotion::Stale;
        }
        slot.session.activate();
        self.sessions
            .publish_exact_one(&mut state, Arc::clone(&slot.session));
        outgoing.abort();
        drop(state);
        debug!(?transition, "variant transition promoted");
        self.abr
            .notify_exact_commit(slot.claim.decision(), transition.active_variant().get());
        self.signal().fire();
        VariantPromotion::Promoted
    }

    #[kithara::probe(
        active = transition.active_variant().get(),
        incoming = transition.incoming_variant().get()
    )]
    pub(in crate::stream) fn promote_planned_variant(
        &self,
        transition: VariantTransition,
    ) -> VariantPromotion {
        let promotion = self.promote_incoming(transition);
        if promotion != VariantPromotion::Deferred {
            self.reopen_parked_peer();
        }
        promotion
    }

    /// A transition changed which sessions the peer serves, so a peer parked on an
    /// unchanged dispatch generation has to plan again. Call it with no transition
    /// lock held: the peer's state lock has the opposite order.
    pub(super) fn reopen_parked_peer(&self) {
        self.signal().wake_peer();
    }

    pub(in crate::stream) fn retire_outgoing_lookahead(&self, session: &HlsSession<S>) {
        let retired = {
            let state = self.sessions.transition.lock();
            state.incoming.as_ref().map_or_else(Vec::new, |slot| {
                session.take_retired_lookahead(slot.landing_time)
            })
        };
        for token in retired {
            token.cancel();
        }
    }

    /// The reader's own consumption re-opening a deferred prefetch decision.
    /// Answered by the session, which owns the byte cursor; the variant only
    /// owns the threshold.
    pub(crate) fn take_prefetch_resume(&self) -> bool {
        self.active_session().take_prefetch_resume()
    }

    /// Defers the peer wake until this lock is released.
    /// `wake_peer` needs the peer's state lock, which `prepare_for_seek` holds while awaiting this lock.
    pub(in crate::stream) fn take_prepared_variant_reader(
        &self,
        transition: VariantTransition,
    ) -> StreamResult<VariantReaderTake> {
        let mut wake_when_unlocked = false;
        let mut state = self.sessions.transition.lock();
        let result = if let Some(slot) = state.incoming.as_mut() {
            if slot.transition != transition {
                Ok(VariantReaderTake::Stale)
            } else {
                match self.abr.pending_claim() {
                    PendingAbrClaim::Locked(claim)
                        if claim == slot.claim
                            && self.variant_index() == transition.active_variant().get() =>
                    {
                        Ok(VariantReaderTake::Preparing)
                    }
                    PendingAbrClaim::Locked(_) | PendingAbrClaim::Absent => {
                        self.discard_incoming(&mut state, true);
                        wake_when_unlocked = true;
                        Ok(VariantReaderTake::Stale)
                    }
                    PendingAbrClaim::Ready(claim)
                        if claim != slot.claim
                            || self.variant_index() != transition.active_variant().get() =>
                    {
                        self.discard_incoming(&mut state, true);
                        wake_when_unlocked = true;
                        Ok(VariantReaderTake::Stale)
                    }
                    PendingAbrClaim::Ready(_) => match slot.session.is_ready() {
                        Ok(false) => {
                            wake_when_unlocked = true;
                            Ok(VariantReaderTake::Preparing)
                        }
                        Ok(true) => {
                            Ok(slot
                                .reader
                                .take()
                                .map_or(VariantReaderTake::Taken, |reader| {
                                    wake_when_unlocked = true;
                                    VariantReaderTake::Ready(reader)
                                }))
                        }
                        Err(error) => {
                            self.discard_incoming(&mut state, true);
                            wake_when_unlocked = true;
                            Err(error)
                        }
                    },
                    _ => Err(unsupported_pending_claim()),
                }
            }
        } else {
            Ok(VariantReaderTake::Stale)
        };
        drop(state);
        if wake_when_unlocked {
            self.reopen_parked_peer();
        }
        result
    }
}

pub(super) fn transition_for_claim(
    claim: PendingAbrDecision,
    active_variant: VariantIndex,
) -> VariantTransition {
    let outgoing_disposition = match claim.decision() {
        AbrDecision::UpSwitch {
            reason: AbrReason::EscapeStalled,
            ..
        } => OutgoingDisposition::Abandoned,
        _ => OutgoingDisposition::Retained,
    };
    VariantTransition::new(
        VariantTransitionId::new(claim.ticket()),
        active_variant,
        claim.decision().target(),
    )
    .with_outgoing_disposition(outgoing_disposition)
}

pub(super) fn unsupported_pending_claim() -> StreamError {
    StreamError::Source(SourceError::Io(IoError::new(
        ErrorKind::InvalidData,
        "unsupported pending ABR claim state",
    )))
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use kithara_stream::PendingReason;

    use super::*;
    use crate::stream::{
        coord::tests::{incremental_profile, prepare_incoming, switch_coord},
        session::HlsSessionReader,
    };

    /// The typed cause a pending read carries, if any. Reading it back here
    /// is the whole point of the contract: the decoder classifies on the
    /// type, never on the message.
    fn pending_reason(error: &IoError) -> Option<PendingReason> {
        error.get_ref()?.downcast_ref::<PendingReason>().copied()
    }

    #[kithara::test(tokio)]
    async fn a_retired_session_reads_as_an_interrupt_carrying_its_reason() {
        let (coord, _bus, _ctx, _abr) = switch_coord();
        let session = coord.active_session();
        let mut reader = HlsSessionReader::open(
            Arc::clone(&session),
            session.new_reader_control(),
            None,
            Arc::clone(&coord.emit),
        )
        .into_inner();
        let mut buf = [0_u8; 8];

        // A live session stalls for transient reasons of its own; pinning that
        // none of them is retirement keeps the assertion below from holding
        // for whatever error this fixture happens to produce.
        let live = reader.read(&mut buf).err();
        assert_ne!(
            live.as_ref().and_then(pending_reason),
            Some(PendingReason::SessionRetired),
            "a live session never reports itself retired"
        );

        session.abort();

        let error = reader
            .read(&mut buf)
            .expect_err("a retired session cannot serve a read");
        assert_eq!(
            error.kind(),
            ErrorKind::Interrupted,
            "retirement asks the caller to rebuild; anything else fails the track instead"
        );
        assert_eq!(
            pending_reason(&error),
            Some(PendingReason::SessionRetired),
            "the cause travels as a type the decoder can classify, not as a message"
        );
    }

    #[kithara::test(tokio)]
    async fn demand_probe_does_not_take_transition_lock() {
        let (coord, _bus, _ctx, _abr) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        let _writer = coord.sessions.transition.lock();
        assert!(coord.sessions.transition_demand_in_flight(transition));
    }

    #[kithara::test(tokio)]
    async fn published_sessions_are_reclaimed_by_writer_after_readers_release() {
        let (coord, _bus, _ctx, _abr) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        let snapshot = coord.sessions.publication.load();
        let old = Arc::downgrade(&snapshot);
        assert!(coord.abort_variant(transition));
        assert!(!coord.sessions.transition_demand_in_flight(transition));
        drop(snapshot);
        assert!(
            old.upgrade().is_some(),
            "reader must not reclaim its snapshot"
        );
        let active = coord.active_session();
        coord
            .sessions
            .publish_exact_one(&mut coord.sessions.transition.lock(), active);
        assert!(
            old.upgrade().is_none(),
            "writer reclaims quiescent snapshots"
        );
    }
}
