use std::{fmt::Display, num::NonZeroU32, task::Waker};

use kithara_bufpool::HasPool;
use kithara_command::{Batch, Outcome, Receipt, Rejection, Seq, When};
use kithara_events::{SlotId, TrackId};
use kithara_platform::sync::Arc;
use kithara_play::{
    DeckEvent, DeckMixerConfig, DeckParameter, DeckPart, DeckPass, DeckProtocol, DeckRefusal,
    DispatcherProtocol, HostedDeck, ItemRole, LoadRefusal, Outbox, OutputSnapshot, PlayError,
    PlayWorker, PlaybackFault, Player, PlayerEvent, ResourceLoad, SeekBatch, SessionSampleRate,
    Settled, SourceBinding, SourceFailure, TempoBounds, Track, TrackCommand, TrackFactory,
    TrackReceipt, TrackRef, TrackStatus as PlayingStatus,
};
use kithara_signal::SessionFrame;
use tracing::warn;

use super::super::{
    Queue, QueueCommand,
    command::play_error,
    slots::{LoadState, Role},
    types::Continuation,
};
use crate::{ActionAtItemEnd, ItemEvent, QueueEvent, TrackStatus, loader};

struct DeckSettlement {
    outcomes: Vec<(usize, Settled)>,
    handover: Option<(Option<usize>, Settled)>,
    removal_result: Option<Settled>,
}

#[cold]
#[inline(never)]
fn warn_queue(error: &dyn Display, message: &'static str) {
    warn!(%error, "{message}");
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn reject_removal(
        &mut self,
        seq: Seq,
        reason: Rejection<DeckRefusal>,
        out: &mut Outbox<'_>,
    ) -> Settled {
        if self
            .target
            .is_some_and(|target| target.reason == crate::AdvanceReason::RemovedCurrent)
        {
            if let Err(error) = self.abandon_removal_entry() {
                warn_queue(&error, "rejected removal could not retain its neighbor");
            }
        } else if let Err(error) = self.cancel_target(out) {
            warn_queue(
                &error,
                "rejected removal could not cancel its dependent entry",
            );
        }
        Settled::Rejected {
            seq,
            reason: match reason {
                Rejection::Late => Rejection::Late,
                Rejection::Stale => Rejection::Stale,
                Rejection::Aborted => Rejection::Aborted,
                Rejection::Unanswered => Rejection::Unanswered,
                Rejection::Refused(refusal) => Rejection::Refused(PlayError::Deck(refusal)),
            },
        }
    }

    fn settle_deck(
        &mut self,
        seq: Seq,
        outcome: &Outcome<DeckProtocol>,
        batch: &mut Batch<DeckProtocol>,
        out: &mut Outbox<'_>,
    ) -> Vec<(usize, Settled)> {
        let mut outcomes: Vec<(usize, Settled)> = Vec::new();
        for index in self
            .active
            .indices(|active| batch.basis.iter().any(|&(slot, _)| slot == active.slot))
        {
            if let Some(active) = self.active.get_mut(index) {
                let settled = active.track.settle(
                    TrackReceipt::Deck {
                        seq,
                        outcome,
                        batch: &mut *batch,
                    },
                    out,
                );
                if let Some(super::super::types::SeekPosition::Pending {
                    item,
                    signal_origin,
                    sent: Some(SeekBatch::Deck(caller)),
                    segment,
                    ..
                }) = &mut self.held_position
                    && *item == active.item
                    && *signal_origin == active.signal_origin
                {
                    match settled {
                        Settled::Rejected { seq: answered, .. } if answered == *caller => {
                            self.held_position = None;
                        }
                        Settled::Applied { seq: answered, .. }
                            if answered == *caller || segment.is_some() =>
                        {
                            let adopted = batch.commands.iter().find_map(|part| match part {
                                DeckPart::Adopt { slot, segment } if *slot == active.slot => {
                                    Some(*segment)
                                }
                                _ => None,
                            });
                            *segment = (*segment).max(adopted);
                        }
                        _ => {}
                    }
                }
                outcomes.push((index, settled));
            }
        }
        outcomes
    }

    fn settle_deck_receipt(
        &mut self,
        seq: Seq,
        outcome: &Outcome<DeckProtocol>,
        batch: &mut Batch<DeckProtocol>,
        out: &mut Outbox<'_>,
    ) -> DeckSettlement {
        self.deck.pending.retain(|(edit, unit)| {
            *edit != seq
                || (matches!(unit, DeckParameter::Fx { .. })
                    && matches!(outcome, Outcome::Applied { .. }))
        });
        let mut removal_result = None;
        let removal = self.target.and_then(|target| match target.continued {
            Some(Continuation::Removal {
                seq: removal, slot, ..
            }) if removal == seq && batch.basis.iter().any(|&(named, _)| named == slot) => {
                Some(slot)
            }
            _ => None,
        });
        let returned = removal.is_some_and(|slot| {
            batch.commands.iter().any(|part| {
                matches!(part,
            DeckPart::Returned(kithara_play::Returned::Pcm { slot: named, .. }) if *named == slot)
            })
        });
        let handover = self.settle_handover(seq, outcome, batch);
        let outcomes = self.settle_deck(seq, outcome, batch, out);
        if returned
            && outcomes.iter().any(|(_, settled)| matches!(settled, Settled::Applied { seq: owned, .. } if *owned == seq))
            && let Some(target) = &mut self.target
            && let Some(Continuation::Removal { seq: removal, slot, applied, .. }) = &mut target.continued
            && *removal == seq
            && batch.basis.iter().any(|&(named, _)| named == *slot)
        {
            *applied = true;
        }
        if removal.is_some()
            && outcomes.iter().any(|(_, settled)| matches!(settled, Settled::Rejected { seq: owned, .. } if *owned == seq))
            && let Outcome::Rejected(reason) = outcome
        {
            removal_result = Some(self.reject_removal(seq, *reason, out));
        }
        DeckSettlement {
            outcomes,
            handover,
            removal_result,
        }
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn settle_parked(
        &mut self,
        index: usize,
        receipt: Receipt<DispatcherProtocol<ResourceLoad>>,
        out: &mut Outbox<'_>,
    ) {
        let Some(parked) = self.active.parked_get_mut(index) else {
            return;
        };
        let id = parked.item;
        let leaving = parked.track.snapshot().as_ref().status == PlayingStatus::Released;
        if matches!(receipt.outcome(), Outcome::Applied { .. }) {
            let seq = receipt.seq();
            if let Settled::Rejected { reason, .. } =
                Self::settle_source(&mut parked.track, receipt, out)
            {
                parked.load = None;
                if let Err(error) = parked.track.apply(TrackCommand::Release, out) {
                    warn_queue(&error, "refused background open waits for release");
                }
                if !leaving && !self.tracks.is_changing_source(id) {
                    let failure = self.tracks.fail(id, &refusal(&reason).into());
                    self.announce(QueueEvent::TrackLoadFailed {
                        id,
                        failure,
                        auto_skipped: false,
                    });
                }
                return;
            }
            parked.load = Some(LoadState::Attaching(seq));
            let snapshot = parked.track.snapshot();
            if !leaving && snapshot.as_ref().status == PlayingStatus::Loaded {
                self.announce_loaded(snapshot.as_ref());
            }
        } else {
            self.classify_load(id, leaving, false, receipt.outcome());
            if let Some(parked) = self.active.parked_get_mut(index) {
                Self::settle_source(&mut parked.track, receipt, out);
            }
            self.active.take_parked(index);
        }
    }

    fn settle_source(
        track: &mut F::Track,
        receipt: Receipt<DispatcherProtocol<ResourceLoad>>,
        out: &mut Outbox<'_>,
    ) -> Settled {
        let settled = track.settle(TrackReceipt::Loaded(receipt), out);
        while track.lane_receipt().is_some() {}
        settled
    }

    fn settle_source_receipt(
        &mut self,
        receipt: Receipt<DispatcherProtocol<ResourceLoad>>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Option<Vec<(usize, Settled)>> {
        let mut outcomes: Vec<(usize, Settled)> = Vec::new();
        let seq = receipt.seq();
        if let Some(index) = self
            .active
            .position(|active| active.load == Some(LoadState::Opening(seq)))
        {
            let opened = matches!(receipt.outcome(), Outcome::Applied { .. });
            let active = self.active.get(index)?;
            let id = active.item;
            let leaving = active.role == Role::Leaving;
            let wanted = self.target.is_some_and(|target| target.to == id)
                && matches!(active.role, Role::Incoming);
            let host_can_answer_later = self.classify_load(id, leaving, wanted, receipt.outcome());
            if let Some(active) = self.active.get_mut(index) {
                let settled = Self::settle_source(&mut active.track, receipt, out);
                if host_can_answer_later {
                    if let Err(error) = self.reopen_requested_load(index, output, out) {
                        let error = play_error(error);
                        outcomes.push((
                            index,
                            Settled::Rejected {
                                seq,
                                reason: Rejection::Refused(error),
                            },
                        ));
                    }
                } else {
                    if opened && !matches!(settled, Settled::Rejected { .. }) {
                        self.accept_load(index, seq);
                    }
                    outcomes.push((index, settled));
                }
            }
        } else if let Some(index) = self
            .active
            .parked_position(|parked| parked.load == Some(LoadState::Opening(seq)))
        {
            self.settle_parked(index, receipt, out);
        } else {
            if let Some(track) = self
                .active
                .tracks_mut()
                .find(|track| track.source_request() == Some(seq))
            {
                Self::settle_source(track, receipt, out);
            }
            self.reap_released();
        }
        self.pump_loads(output, out);
        Some(outcomes)
    }

    fn settle_transitions(
        &mut self,
        outcomes: Vec<(usize, Settled)>,
        out: &mut Outbox<'_>,
    ) -> Settled {
        let mut result = Settled::Pending;
        for (index, settled) in outcomes {
            let loading = self
                .active
                .get(index)
                .and_then(|active| active.load)
                .map(LoadState::seq);
            let rescheduling = self.target.and_then(|target| target.stale);
            if let Err(error) = self.transition_settled(index, &settled, out) {
                let seq = match settled {
                    Settled::Applied { seq, .. } | Settled::Rejected { seq, .. } => Some(seq),
                    Settled::Pending => None,
                };
                if let Some(seq) = seq {
                    result = Settled::Rejected {
                        seq,
                        reason: Rejection::Refused(error),
                    };
                }
                continue;
            }
            match &settled {
                Settled::Applied { seq, .. } => {
                    if !matches!(result, Settled::Rejected { .. }) && loading != Some(*seq) {
                        result = settled;
                    }
                }
                Settled::Rejected { seq, reason } => {
                    let continued = self.target.is_some_and(|target| {
                        target
                            .continued
                            .is_some_and(|continued| continued.seq() == *seq)
                    });
                    if !continued
                        && (rescheduling != Some(*seq) || !matches!(reason, Rejection::Stale))
                    {
                        result = settled;
                    }
                }
                Settled::Pending => {}
            }
        }
        result
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    pub(super) fn apply_with_output(
        &mut self,
        command: QueueCommand<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let result = self.apply_command(command, output, out).map_err(play_error);
        self.advance_material(output, out);
        self.pump_loads(output, out);
        self.publish();
        result
    }

    pub(super) fn settle_with_output(
        &mut self,
        receipt: TrackReceipt<'_>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Settled {
        let mut outcomes: Vec<(usize, Settled)> = Vec::new();
        let mut handover = None;
        let mut removal_result = None;
        match receipt {
            TrackReceipt::Deck {
                seq,
                outcome,
                batch,
            } => {
                if self
                    .deck
                    .pending_eq_layout
                    .is_some_and(|(layout, _)| layout.instance() == Some(seq))
                {
                    self.deck.pending_eq_layout = None;
                }
                let settled = self.settle_deck_receipt(seq, outcome, batch, out);
                outcomes = settled.outcomes;
                handover = settled.handover;
                removal_result = settled.removal_result;
            }
            TrackReceipt::Event(event) => {
                let named: TrackReceipt<'_> = TrackReceipt::Event(event);
                let tracks = self.active.iter_mut().enumerate();
                let recipients = tracks.filter(|(_, active)| named.names(active.slot));
                for (index, active) in recipients {
                    outcomes.push((index, active.track.settle(TrackReceipt::Event(event), out)));
                }
                self.item_event(event, output, out);
            }
            TrackReceipt::Loaded(receipt) => {
                let Some(settled) = self.settle_source_receipt(receipt, output, out) else {
                    return Settled::Pending;
                };
                outcomes = settled;
            }
        }
        let track_result = self.settle_transitions(outcomes, out);
        let result = if let Some((index, settled)) = handover {
            match self.handover_settled(index, &settled, out) {
                Ok(()) => settled,
                Err(error) => {
                    let seq = match settled {
                        Settled::Applied { seq, .. } | Settled::Rejected { seq, .. } => seq,
                        Settled::Pending => return Settled::Pending,
                    };
                    Settled::Rejected {
                        seq,
                        reason: Rejection::Refused(error),
                    }
                }
            }
        } else if let Some(rejected) = removal_result {
            rejected
        } else {
            track_result
        };
        if let Err(error) = self.release_tails(out) {
            warn_queue(&error, "outgoing queue track could not release");
        }
        self.enter_and_reap(out);
        self.advance_material(output, out);
        self.publish();
        result
    }

    fn enter_and_reap(&mut self, out: &mut Outbox<'_>) {
        if let Err(error) = self.enter_armed(out) {
            warn_queue(&error, "loaded queue target could not enter");
        }
        self.reap_released();
    }

    pub(super) fn tick_with_output(
        &mut self,
        now: SessionFrame,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) {
        let parked = self.active.parked_len();
        if let Some((_, delivery)) = self.clock {
            self.clock = Some((now, delivery));
        }
        for track in self.active.tracks_mut() {
            while track.lane_receipt().is_some() {}
        }
        for track in self.active.tracks_mut() {
            track.tick(now, out);
        }
        self.reconcile_parked(out);
        if let Err(error) = self.tick_deadlines(now, output, out) {
            warn_queue(&error, "queue deadline could not advance");
        }
        self.enter_and_reap(out);
        if self.active.parked_len() < parked {
            self.pump_loads(output, out);
        }
        self.reconcile_output_meter(out);
        self.publish();
    }

    fn reconcile_parked(&mut self, out: &mut Outbox<'_>) {
        for index in 0..self.active.parked_len() {
            let Some(parked) = self.active.parked_get_mut(index) else {
                continue;
            };
            let id = parked.item;
            let loading = matches!(parked.load, Some(LoadState::Attaching(_)));
            let snapshot = parked.track.snapshot();
            match snapshot.as_ref().status {
                PlayingStatus::Loaded if loading => {
                    self.announce_loaded(snapshot.as_ref());
                }
                PlayingStatus::Failed { fault, .. } => {
                    if let Some(parked) = self.active.parked_get_mut(index) {
                        parked.load = None;
                        if let Err(error) = parked.track.apply(TrackCommand::Release, out) {
                            warn_queue(&error, "failed background track waits for release");
                        }
                    }
                    if !self.tracks.is_changing_source(id)
                        && self.tracks.records().iter().any(|record| {
                            record.id == id
                                && matches!(
                                    record.status,
                                    TrackStatus::Loading | TrackStatus::Slow | TrackStatus::Loaded
                                )
                        })
                    {
                        let failure = SourceFailure::from(fault);
                        self.tracks.fail_with(id, failure.clone());
                        self.announce(QueueEvent::TrackLoadFailed {
                            id,
                            failure,
                            auto_skipped: false,
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

impl<S, F> HostedDeck<S> for Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory + Send + 'static,
    F::Track: Send + 'static,
{
    fn accept_tempo(&mut self, trajectory: &kithara_sync::TempoTrajectory) {
        self.factory_mut().observe_tempo(trajectory);
        for track in self.tracks_mut() {
            track.accept_tempo(trajectory);
        }
    }

    fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError> {
        self.close_tracks(out)?;
        self.publish();
        Ok(())
    }

    #[kithara_test_utils::kithara::hang_watchdog]
    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        let output = self.accept_host_pass(pass, out);
        for post in self.mailbox.drain() {
            hang_tick!();
            if let Err(error) = self.validate_command(&post.command) {
                self.publish();
                post.answer.answer(Err(error));
                hang_reset!();
                continue;
            }
            match self.apply_with_output(post.command, Some(&output), out) {
                Ok(seq) => {
                    tracing::debug!(?seq, "queue owner admitted command");
                    post.answer.answer(Ok(seq));
                }
                Err(error) => post.answer.answer(Err(error.into())),
            }
            hang_reset!();
        }
    }

    fn mixer_config(&self) -> DeckMixerConfig {
        self.config.mixer
    }

    fn prepare_tempo(
        &mut self,
        proposal: &mut kithara_play::TempoProposal<'_>,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        for track in self.tracks_mut() {
            track.prepare_tempo(proposal, out)?;
        }
        Ok(())
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        let output = self.accept_host_pass(pass, out);
        self.settle_with_output(receipt, Some(&output), out);
    }

    /// The queue is the player source: its binding stages replacements.
    fn source_binding(&mut self) -> Option<&mut SourceBinding> {
        Some(&mut self.source_binding)
    }

    fn tempo_bounds(&self, pass: DeckPass<'_>) -> TempoBounds {
        let mut bounds = TempoBounds::empty_at(pass.earliest());
        for track in self.tracks_active() {
            bounds.include(track.tempo_bounds(pass));
        }
        bounds
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        let output = self.accept_host_pass(pass, out);
        self.tick_with_output(pass.now, Some(&output), out);
    }

    fn wants_output(&self) -> bool {
        self.target.is_some()
            || self.pending_handover.is_some()
            || !self.material.is_empty()
            || self.active.tracks().any(Track::wants_output)
            || self.initial_load_pending()
    }

    delegate::delegate! {
        to self.config.prep {
            #[expr($.map(|prep| &prep.worker))]
            #[call(as_ref)]
            fn worker(&self) -> Option<&PlayWorker<S>>;
            #[call(as_ref)]
            fn resource_prep(&self) -> Option<&kithara_play::ResourcePrep<S>>;
        }
        to self.mailbox {
            fn hold(&mut self, waker: Waker);
            fn release(&mut self);
        }
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    /// Keep the last output rate while the device is stopped to avoid repeated seeks.
    fn accept_host_pass(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) -> OutputSnapshot {
        let had_clock = self.clock.is_some();
        self.clock = out.pass().map(|pass| (pass.now, pass.delivery));
        let output = self.resolve_output(pass.output);
        let rate = output.sample_rate.output();
        if self.deck.mixer.sample_rate != 0
            && self.deck.mixer.sample_rate != rate
            && let Some(rate) = NonZeroU32::new(rate)
            && let Err(error) = self.set_host_rate(rate, out)
        {
            self.deck.mixer.output_meter = None;
            self.deck.mixer.epoch = None;
            warn_queue(&error, "queue tracks could not adopt the output rate");
            return output;
        }
        self.deck.mix = pass.mix;
        self.deck.suspended = pass.suspended;
        if self.deck.mixer.metrics.event_overflows() != pass.deck.metrics.event_overflows()
            && self.current.is_some()
        {
            self.announce(QueueEvent::CurrentTrackChanged { id: self.current });
        }
        self.deck.mixer.clone_from(pass.deck);
        self.deck.pending.retain(|(seq, unit)| {
            *unit == DeckParameter::Filter
                || !pass
                    .deck
                    .parameter(*unit)
                    .is_some_and(|route| route.value().is_some() && route.authority() >= Some(*seq))
        });
        if pass.deck.sample_rate != rate {
            self.deck.mixer.output_meter = None;
        }
        self.deck.mixer.sample_rate = rate;
        if !had_clock {
            tracing::debug!(
                clock_available = self.clock.is_some(),
                sample_rate = rate,
                mixer_blocks = self.deck.mixer.blocks,
                "queue accepted initial host pass"
            );
            self.arm_initial_load(Some(&output), out);
            self.pump_loads(Some(&output), out);
        }
        output
    }

    fn classify_load(
        &mut self,
        id: TrackId,
        leaving: bool,
        wanted: bool,
        outcome: &Outcome<DispatcherProtocol<ResourceLoad>>,
    ) -> bool {
        if leaving || self.tracks.is_changing_source(id) {
            return false;
        }
        let rejected = match outcome {
            Outcome::Applied { .. } => return false,
            Outcome::Rejected(rejected) => rejected,
        };
        let Rejection::Refused(refusal) = rejected else {
            let error = match rejected {
                Rejection::Late => PlayError::Late,
                Rejection::Stale | Rejection::Aborted => PlayError::NotReady,
                Rejection::Unanswered => PlayError::Closed,
                Rejection::Refused(_) => return false,
            };
            self.tracks.fail(id, &error.into());
            return false;
        };
        if matches!(refusal, LoadRefusal::Cancelled) {
            self.tracks.set_status(id, TrackStatus::Cancelled);
            return false;
        }
        let failure = SourceFailure::classify(refusal);
        let host_can_answer_later =
            self.tracks
                .refused(id, &failure, loader::asks_again(refusal), wanted);
        if !host_can_answer_later {
            self.announce(QueueEvent::TrackLoadFailed {
                id,
                failure,
                auto_skipped: false,
            });
        }
        host_can_answer_later
    }

    fn item_ended(
        &mut self,
        slot: kithara_play::Slot,
        at: SessionFrame,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) {
        let Some(active) = self.active.iter().find(|active| active.slot == slot) else {
            return;
        };
        if !matches!(active.track.snapshot().as_ref().status, PlayingStatus::Ended { at: ended_at } if ended_at == at)
        {
            return;
        }
        if let Some(item) = self.item_role(slot) {
            self.bus.publish(PlayerEvent::ItemDidPlayToEnd { item });
        }
        let current = self.active.iter().any(|active| {
            active.slot == slot && active.role == Role::Current && self.current == Some(active.item)
        });
        if current
            && self.config.action_at_item_end == ActionAtItemEnd::Pause
            && let Err(error) = self.transport(TrackCommand::Pause { at: When::Next }, out)
        {
            warn_queue(&error, "queue could not pause its ended track");
        }
        if current && let Err(error) = self.tick_deadlines(at, output, out) {
            warn_queue(&error, "queue could not settle its ended track");
        }
    }

    pub(super) fn item_event(
        &mut self,
        event: DeckEvent,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) {
        match event {
            DeckEvent::UnderrunStarted {
                slot,
                item,
                position,
                ..
            } => {
                if let Some(position) = position
                    && self.active.iter().any(|active| {
                        active.slot == slot && active.item == item && active.role == Role::Current
                    })
                {
                    self.bus
                        .publish(ItemEvent::PlaybackStalled { id: item, position });
                }
                return;
            }
            DeckEvent::UnderrunEnded {
                item,
                position,
                frames,
                ..
            } => {
                if let Some(position) = position {
                    self.bus.publish(ItemEvent::PlaybackLikelyToKeepUp {
                        id: item,
                        position,
                        frames,
                    });
                }
                return;
            }
            _ => {}
        }
        if let DeckEvent::Failed { slot, at, fault } = event {
            let Some(active) = self
                .active
                .iter()
                .find(|active| active.slot == slot && active.role == Role::Current)
            else {
                return;
            };
            let snapshot = active.track.snapshot();
            if !matches!(snapshot.as_ref().status, kithara_play::TrackStatus::Failed { at: failed_at, fault: actual } if failed_at == at && actual == fault)
            {
                return;
            }
            let id = active.item;
            if let Some(item) = self.item_role(slot) {
                self.bus.publish(PlayerEvent::ItemDidFail { item, fault });
            }
            self.item_failed(id, fault, output, out);
            return;
        }
        if let DeckEvent::Ended { slot, at } = event {
            self.item_ended(slot, at, output, out);
        }
    }

    fn item_failed(
        &mut self,
        id: TrackId,
        fault: PlaybackFault,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) {
        if self.current != Some(id)
            || self
                .track(id)
                .is_none_or(|entry| matches!(entry.status, TrackStatus::Failed(_)))
        {
            return;
        }
        let failure = SourceFailure::from(fault);
        self.tracks
            .set_status(id, TrackStatus::Failed(failure.clone()));
        self.announce(QueueEvent::TrackLoadFailed {
            id,
            failure,
            auto_skipped: self.config.action_at_item_end == ActionAtItemEnd::Advance,
        });
        if self.target.is_none() && self.config.action_at_item_end == ActionAtItemEnd::Advance {
            match self.next_target(
                super::super::Transition::None,
                crate::AdvanceReason::TrackFailed,
                When::Next,
                true,
                output,
                out,
            ) {
                Ok(Some(_)) => {}
                Ok(None) => self.current = None,
                Err(error) => warn_queue(&error, "queue could not advance after source failure"),
            }
        }
    }

    fn item_role(&self, slot: kithara_play::Slot) -> Option<ItemRole> {
        let active = self.active.iter().find(|active| active.slot == slot)?;
        let record = self
            .tracks
            .records()
            .iter()
            .find(|record| record.id == active.item)?;
        let track = TrackRef::new(
            active.item,
            SlotId::new(u64::from(slot.get())),
            Arc::from(record.source.uri().unwrap_or_default()),
        );
        Some(match active.role {
            Role::Current => ItemRole::Leading(track),
            Role::Outgoing => ItemRole::Outgoing(track),
            _ => ItemRole::Background(track),
        })
    }

    fn resolve_output(&self, output: &OutputSnapshot) -> OutputSnapshot {
        let mut resolved = *output;
        if resolved.sample_rate.measured.is_none()
            && self.clock.is_none()
            && self.deck.mixer.sample_rate != 0
        {
            resolved.sample_rate = SessionSampleRate::new(None, self.deck.mixer.sample_rate);
            if let Some(rate) = NonZeroU32::new(self.deck.mixer.sample_rate)
                && let Some(shape) = &mut resolved.stream_shape
            {
                shape.sample_rate = rate;
            }
        }
        resolved
    }

    fn set_host_rate(&mut self, rate: NonZeroU32, out: &mut Outbox<'_>) -> Result<(), PlayError> {
        let receives_rate = |status| {
            matches!(
                status,
                PlayingStatus::Loading
                    | PlayingStatus::Loaded
                    | PlayingStatus::Playing { .. }
                    | PlayingStatus::Paused { .. }
                    | PlayingStatus::Faded { .. }
                    | PlayingStatus::Ended { .. }
            )
        };
        let mut attached = 0;
        for track in self.active.tracks() {
            let snapshot = track.snapshot();
            let snapshot = snapshot.as_ref();
            if !receives_rate(snapshot.status) {
                continue;
            }
            let pending_open = snapshot.status == PlayingStatus::Loading
                && !snapshot.attached
                && track.source_request().is_some();
            if !pending_open && snapshot.lane_room == 0 {
                return Err(PlayError::Full("lane"));
            }
            attached += usize::from(snapshot.attached);
        }
        if out.deck_available() < attached {
            return Err(PlayError::Full("deck"));
        }
        for track in self.active.tracks_mut() {
            if !receives_rate(track.snapshot().as_ref().status) {
                continue;
            }
            match track.apply(TrackCommand::SetHostRate { rate }, out) {
                Ok(_) | Err(PlayError::Lane(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

pub(in crate::queue) fn refusal(reason: &Rejection<PlayError>) -> PlayError {
    match reason {
        Rejection::Late => PlayError::Late,
        Rejection::Stale | Rejection::Aborted => PlayError::NotReady,
        Rejection::Unanswered => PlayError::Closed,
        Rejection::Refused(error) => error.clone(),
    }
}
