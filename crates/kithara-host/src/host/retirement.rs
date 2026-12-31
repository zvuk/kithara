use kithara_command::{
    Batch, Outcome, Port, Receipt, Rejection, ScopeId, ScopedReceipt, ScopedSender, SendError,
    Sender, When,
};
use kithara_config::ConfigOwner;
use kithara_play::{
    DeckPass, HostedDeck, Outbox, OutputSnapshot, PlayError, ResourceLoad, TrackReceipt,
};
use kithara_render::{
    DispatcherCommand, DispatcherProtocol,
    bridge::{DeckEvents, DeckPart, DeckProtocol, DeckRefusal},
};

use super::core::HostCore;
#[cfg(feature = "offline")]
use crate::session::state::SessionStream;
use crate::{
    DeckId, HostSettled, PassClock,
    session::{
        decks::{Deck, DispatchWork, SourceStage},
        graph,
        timeline::SessionTimeline,
        transport::TransportState,
    },
};

impl<S, D> HostCore<S, D>
where
    D: ?Sized + HostedDeck<S>,
{
    pub(super) fn poll_events(&mut self) {
        let output = self.session.root_view.output.get();
        if let Some(clock) = self.session.iteration_clock
            && let Some(channel) = &mut self.session.channel
        {
            for (_, record) in &mut self.decks.0 {
                if record.fenced() {
                    continue;
                }
                let Some(mut port) = channel.scope(record.scope) else {
                    continue;
                };
                let deck = DeckVisit::open(
                    record,
                    &mut port,
                    &mut self.dispatcher,
                    Some(clock),
                    &output,
                    &self.session.timeline,
                );
                let DeckVisit {
                    deck,
                    receipts,
                    mut out,
                    pass,
                } = deck;
                for event in receipts.drain() {
                    deck.settle(TrackReceipt::Event(event), pass, &mut out);
                }
            }
        }
    }

    pub(super) fn retire_stopped_scopes(&mut self) {
        #[cfg(feature = "offline")]
        if let Some(SessionStream::Offline(stream)) = &mut self.session.stream {
            if let Err(error) = stream.retire_closing() {
                tracing::error!(%error, "parked offline transport could not retire its scopes");
            }
            return;
        }
        if self.session.stream.is_some() {
            return;
        }
        if let Some(store) = self
            .session
            .ctx
            .as_mut()
            .and_then(|ctx| ctx.proc_store_mut())
            && let Some(transport) = store.try_get_mut::<TransportState>()
            && let Err(error) = transport.retire_closing()
        {
            tracing::error!(%error, "stopped transport could not retire its scopes");
        }
    }

    /// Refuses a deck id that the session or this owner already holds.
    pub(super) fn check_registration(&self, id: DeckId) -> Result<(), PlayError> {
        if self.session.deck_nodes.iter().any(|deck| deck.id == id)
            || self.decks.0.iter().any(|(held, _)| *held == id)
        {
            return Err(crate::session::SessionError::DeckAttached(id).into());
        }
        Ok(())
    }

    /// Keeps a deck whose graph installation failed until its scope closes.
    pub(super) fn reject_registration(&mut self, id: DeckId, mut record: Deck<S, D>) {
        if let Some(channel) = &mut self.session.channel {
            let _ = channel.close(record.scope);
        }
        record.releasing = true;
        self.decks.0.push((id, record));
    }

    /// Lends one deck to `visit`. A fenced deck answers `NotReady`, so a
    /// deferred wake waits for the source that will own it.
    pub(super) fn visit_deck(
        &mut self,
        id: DeckId,
        visit: &mut dyn FnMut(&mut D, &mut Outbox<'_>, DeckPass<'_>),
    ) -> Result<(), PlayError> {
        let index = self.decks.index(id)?;
        let output = self.session.root_view.output.get();
        let record = &mut self.decks.0[index].1;
        if record.fenced() {
            return Err(PlayError::NotReady);
        }
        let Some(mut port) = self
            .session
            .channel
            .as_mut()
            .ok_or(PlayError::Closed)?
            .scope(record.scope)
        else {
            return Err(PlayError::Closed);
        };
        let mut deck = DeckVisit::open(
            record,
            &mut port,
            &mut self.dispatcher,
            self.session.iteration_clock,
            &output,
            &self.session.timeline,
        );
        visit(deck.deck, &mut deck.out, deck.pass);
        Ok(())
    }

    /// Hands one dispatcher receipt to the owner that admitted it. A deck
    /// that is releasing, or whose source is closing or draining, keeps its
    /// ledger and skips the visit. A pending swap still receives its answers.
    pub(super) fn route_dispatch(&mut self, receipt: Receipt<DispatcherProtocol<ResourceLoad>>) {
        let seq = receipt.seq();
        let Some(index) = self
            .decks
            .0
            .iter()
            .position(|(_, record)| record.dispatches.owns(seq))
        else {
            if !self.retired.settle(&receipt) {
                tracing::error!(?seq, "dispatcher receipt has no owning deck");
            }
            return;
        };
        let record = &mut self.decks.0[index].1;
        record.dispatches.settle(&receipt);
        if !record.owns_dispatches() {
            return;
        }
        let output = self.session.root_view.output.get();
        let Some(mut port) = self
            .session
            .channel
            .as_mut()
            .and_then(|channel| channel.scope(record.scope))
        else {
            return;
        };
        let mut visit = DeckVisit::open(
            record,
            &mut port,
            &mut self.dispatcher,
            self.session.iteration_clock,
            &output,
            &self.session.timeline,
        );
        visit
            .deck
            .settle(TrackReceipt::Loaded(receipt), visit.pass, &mut visit.out);
    }

    pub(super) fn route_receipts(&mut self, clock: Option<PassClock>) {
        let mut moved = Vec::new();
        loop {
            let Some(receipt) = self
                .session
                .channel
                .as_mut()
                .and_then(ScopedSender::receipt)
            else {
                break;
            };
            match receipt {
                ScopedReceipt::Root(receipt) => {
                    crate::session::queue::settle_receipt(&mut self.session, &receipt, &mut moved);
                }
                ScopedReceipt::Scope(scope, receipt) => {
                    self.route_deck_receipt(scope, receipt, clock);
                }
                ScopedReceipt::Closed(scope) => {
                    self.close_scope(scope);
                }
            }
        }
        self.progress_sources();
        crate::session::queue::place_moved(&mut self.session, moved);
    }

    /// Routes one deck receipt. The swap answer reaches the waiting
    /// replacement; shared strip state settles first; a retired source's
    /// receipts settle no deck.
    fn route_deck_receipt(
        &mut self,
        scope: ScopeId,
        receipt: Receipt<DeckProtocol>,
        clock: Option<PassClock>,
    ) {
        let Some(index) = self
            .decks
            .0
            .iter()
            .position(|(_, record)| record.scope == scope)
        else {
            tracing::error!(?scope, "scope receipt has no owning deck");
            return;
        };
        if self.decks.0[index].1.answers_swap(receipt.seq()) {
            self.drain_events(index);
            self.settle_source(index, receipt);
            return;
        }
        let record = &mut self.decks.0[index].1;
        let mix = record.mix.settle(&receipt).is_some();
        let effects = receipt.batch().commands.iter().any(|part| {
            matches!(
                part,
                DeckPart::Eq(_)
                    | DeckPart::Program { .. }
                    | DeckPart::Returned(kithara_render::bridge::Returned::Program(_))
                    | DeckPart::Returned(kithara_render::bridge::Returned::Eq(_))
            )
        });
        if mix || effects {
            let outcome = match receipt.outcome() {
                Outcome::Applied { at, .. } => Ok(*at),
                Outcome::Rejected(reason) => Err(map_deck_rejection(*reason)),
            };
            self.session.settled.push(HostSettled::Batch {
                seq: receipt.seq(),
                outcome,
            });
        }
        let record = &mut self.decks.0[index].1;
        if record.draining()
            || record
                .retired_through
                .is_some_and(|last| receipt.seq() <= last)
        {
            return;
        }
        let Some(mut port) = self
            .session
            .channel
            .as_mut()
            .and_then(|channel| channel.scope(scope))
        else {
            return;
        };
        let seq = receipt.seq();
        let (outcome, mut batch) = receipt.into();
        let output = self.session.root_view.output.get();
        let record = &mut self.decks.0[index].1;
        let mut visit = DeckVisit::open(
            record,
            &mut port,
            &mut self.dispatcher,
            clock,
            &output,
            &self.session.timeline,
        );
        visit.deck.settle(
            TrackReceipt::Deck {
                seq,
                outcome: &outcome,
                batch: &mut batch,
            },
            visit.pass,
            &mut visit.out,
        );
    }

    /// Settles the queued slot events of one deck through the deck its
    /// record holds now, so a departing source answers its own events.
    pub(super) fn drain_events(&mut self, index: usize) {
        let output = self.session.root_view.output.get();
        let record = &mut self.decks.0[index].1;
        let Some(mut port) = self
            .session
            .channel
            .as_mut()
            .and_then(|channel| channel.scope(record.scope))
        else {
            return;
        };
        let visit = DeckVisit::open(
            record,
            &mut port,
            &mut self.dispatcher,
            self.session.iteration_clock,
            &output,
            &self.session.timeline,
        );
        let DeckVisit {
            deck,
            receipts,
            mut out,
            pass,
        } = visit;
        for event in receipts.drain() {
            deck.settle(TrackReceipt::Event(event), pass, &mut out);
        }
    }

    /// Reclaims the graph node and record of a scope the output closed.
    fn close_scope(&mut self, scope: ScopeId) {
        if let Some(deck) = self.session.deck_nodes.iter().find(|deck| {
            deck.sampler
                .as_ref()
                .is_some_and(|link| link.scope() == scope)
        }) {
            let id = deck.id;
            if let Err(error) = graph::remove_deck(&mut self.session, id) {
                tracing::error!(%error, ?id, "sampler node retirement failed");
            }
            self.session.settled.push(HostSettled::Closed { deck: id });
            return;
        }
        let Some(index) = self
            .decks
            .0
            .iter()
            .position(|(_, record)| record.scope == scope)
        else {
            return;
        };
        let id = self.decks.0[index].0;
        if self.session.deck_nodes.iter().any(|deck| deck.id == id)
            && let Err(error) = graph::remove_deck(&mut self.session, id)
        {
            tracing::error!(%error, ?id, "closed deck node could not be reclaimed");
            return;
        }
        let (_, mut record) = self.decks.0.remove(index);
        if let Some(pending) = record.pending_source.take()
            && let SourceStage::Pending(request) = pending.stage
        {
            let _ = request.completion.send(Err(PlayError::Closed));
        }
        self.retired.append(&mut record.dispatches);
        record.deck.release();
        self.session.settled.push(HostSettled::Closed { deck: id });
    }

    /// Moves every replacement one step: the incumbent closes, its lanes
    /// release, and the candidate takes over once its ledger is clear.
    fn progress_sources(&mut self) {
        release_lanes(&mut self.dispatcher, &mut self.retired);
        for index in 0..self.decks.0.len() {
            let record = &self.decks.0[index].1;
            if record.releasing {
                continue;
            }
            let Some(pending) = &record.pending_source else {
                continue;
            };
            if matches!(pending.stage, SourceStage::Pending(_)) {
                continue;
            }
            let closing = matches!(pending.stage, SourceStage::Closing);
            if closing {
                self.close_source(index);
            }
            let record = &mut self.decks.0[index].1;
            if !record.draining() {
                continue;
            }
            release_lanes(&mut self.dispatcher, &mut record.dispatches);
            if record.dispatches.finished() {
                self.finish_source(index);
            }
        }
    }
}

/// Releases every loaded lane of `work` the dispatcher can take. A full
/// dispatcher keeps the lane for the next pass. A closed one drops the unsent
/// lane releases and keeps the outstanding sequences.
fn release_lanes(
    dispatcher: &mut Sender<DispatcherProtocol<ResourceLoad>>,
    work: &mut DispatchWork,
) {
    while let Some(lane) = work.next_release() {
        let batch = Batch {
            basis: Vec::new(),
            commands: vec![DispatcherCommand::Release(lane)],
        };
        match dispatcher.send(When::Next, batch) {
            Ok(seq) => work.pending.push((seq, Some(lane))),
            Err(SendError::Full(_)) => break,
            Err(SendError::Closed(_)) => {
                work.lanes.clear();
                break;
            }
            Err(SendError::Target(_)) => {
                tracing::error!(?lane, "dispatcher rejected a targetless release");
                break;
            }
        }
    }
}

/// A deck record split into what one pass lends.
pub(super) struct DeckVisit<'a, D: ?Sized> {
    pub(super) deck: &'a mut D,
    pub(super) receipts: &'a mut DeckEvents,
    pub(super) out: Outbox<'a>,
    pub(super) pass: DeckPass<'a>,
}

impl<'a, D: ?Sized> DeckVisit<'a, D> {
    /// Splits `record` into what the pass lends. A pass on the session clock
    /// also carries its view in the outbox.
    pub(super) fn open<S>(
        record: &'a mut Deck<S, D>,
        port: &'a mut dyn Port<DeckProtocol>,
        dispatcher: &'a mut Sender<DispatcherProtocol<ResourceLoad>>,
        clock: Option<PassClock>,
        output: &'a OutputSnapshot,
        timeline: &'a SessionTimeline,
    ) -> Self {
        let timed = clock.is_some();
        let clock = clock.unwrap_or_default();
        let snapshot = record.snapshot.read();
        let pass = DeckPass {
            mix: *record.mix.config(),
            suspended: record
                .suspended_at
                .is_some_and(|at| snapshot.blocks <= at.saturating_add(1)),
            now: clock.now,
            delivery: clock.delivery,
            deck_delivery: clock.deck_delivery,
            output,
            deck: snapshot,
            tempo_revision: timeline.tempo_revision(),
            planned_tempo: timeline.trajectory(),
        };
        let mut out = Outbox::new(port, dispatcher)
            .with_waker(record.admission_waker.clone())
            .with_generation(record.generation)
            .lend_mix(&mut record.mix)
            .lend_session(
                &mut record.suspended_at,
                &record.session_bus,
                snapshot.blocks,
            )
            .track_dispatches(&mut record.dispatches.pending, &mut record.last_sent);
        if timed {
            out = out.in_pass(pass);
        }
        Self {
            deck: &mut record.deck,
            receipts: &mut record.receipts,
            out,
            pass,
        }
    }
}

fn map_deck_rejection(reason: Rejection<DeckRefusal>) -> Rejection<PlayError> {
    match reason {
        Rejection::Late => Rejection::Late,
        Rejection::Stale => Rejection::Stale,
        Rejection::Aborted => Rejection::Aborted,
        Rejection::Unanswered => Rejection::Unanswered,
        Rejection::Refused(DeckRefusal::StaleGeneration) => {
            Rejection::Refused(PlayError::StaleGeneration)
        }
        Rejection::Refused(DeckRefusal::InvalidSource) => {
            Rejection::Refused(PlayError::InvalidSource)
        }
        Rejection::Refused(reason) => Rejection::Refused(PlayError::Deck(reason)),
    }
}
