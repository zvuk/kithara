use kithara_command::{Outcome, Port, Rejection, ScopedReceipt, ScopedSender, Sender};
use kithara_config::ConfigOwner;
use kithara_play::{
    DeckPass, HostedDeck, Outbox, OutputSnapshot, PlayError, ResourceLoad, TrackReceipt,
};
use kithara_render::{
    DispatcherProtocol,
    bridge::{DeckEvents, DeckPart, DeckProtocol, DeckRefusal},
};

use super::core::HostCore;
#[cfg(feature = "offline")]
use crate::session::state::SessionStream;
use crate::{
    HostSettled, PassClock,
    session::{decks::Deck, graph, timeline::SessionTimeline, transport::TransportState},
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
                if record.pending_source.is_some() || record.retiring.is_some() {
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

    pub(super) fn route_receipts(&mut self, clock: Option<PassClock>) {
        let output = self.session.root_view.output.get();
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
                    let Some(index) = self
                        .decks
                        .0
                        .iter()
                        .position(|(_, record)| record.scope == scope)
                    else {
                        tracing::error!(?scope, "scope receipt has no owning deck");
                        continue;
                    };
                    if self.decks.0[index]
                        .1
                        .pending_source
                        .as_ref()
                        .is_some_and(|pending| pending.seq == receipt.seq())
                    {
                        self.poll_events();
                        self.settle_source(index, receipt);
                        continue;
                    }
                    if self.decks.0[index]
                        .1
                        .retired_before
                        .is_some_and(|retired| receipt.seq() < retired)
                    {
                        let record = &mut self.decks.0[index].1;
                        record.mix.settle(&receipt);
                        continue;
                    }
                    if self.decks.0[index].1.answers_retiring(receipt.seq()) {
                        self.settle_retiring(index, receipt);
                        continue;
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
                    if let Some(mut port) = self
                        .session
                        .channel
                        .as_mut()
                        .and_then(|channel| channel.scope(scope))
                    {
                        let seq = receipt.seq();
                        let (outcome, mut batch) = receipt.into();
                        let mut deck = DeckVisit::open(
                            record,
                            &mut port,
                            &mut self.dispatcher,
                            clock,
                            &output,
                            &self.session.timeline,
                        );
                        deck.deck.settle(
                            TrackReceipt::Deck {
                                seq,
                                outcome: &outcome,
                                batch: &mut batch,
                            },
                            deck.pass,
                            &mut deck.out,
                        );
                    }
                }
                ScopedReceipt::Closed(scope) => {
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
                        continue;
                    }
                    let Some(index) = self
                        .decks
                        .0
                        .iter()
                        .position(|(_, record)| record.scope == scope)
                    else {
                        continue;
                    };
                    let id = self.decks.0[index].0;
                    if self.session.deck_nodes.iter().any(|deck| deck.id == id)
                        && let Err(error) = graph::remove_deck(&mut self.session, id)
                    {
                        tracing::error!(%error, ?id, "closed deck node could not be reclaimed");
                        continue;
                    }
                    let (_, mut record) = self.decks.0.remove(index);
                    if let Some(pending) = record.pending_source.take() {
                        let _ = pending.request.completion.send(Err(PlayError::Closed));
                    }
                    self.retired_dispatches.append(&mut record.dispatches);
                    record.deck.release();
                    self.session.settled.push(HostSettled::Closed { deck: id });
                }
            }
        }
        self.tick_retiring();
        crate::session::queue::place_moved(&mut self.session, moved);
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
            .track_dispatches(&mut record.dispatches);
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
