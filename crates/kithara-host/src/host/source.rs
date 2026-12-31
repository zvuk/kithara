use std::ops::Deref;

use kithara_bufpool::HasPool;
use kithara_command::{Batch, Outcome, Port, Receipt, Rejection, SendError, Ticket, When};
use kithara_play::{
    DeckControl, HostedDeck, PlayError, SourceActivation, SourceBinding, SourceCompletion,
    SourceRequest, TrackReceipt,
};
use kithara_render::{
    bridge::{DeckPart, DeckProtocol, DeckRefusal, SourceGeneration},
    rt::{SourceLayout, SourceSwap},
};
use kithara_signal::SessionFrame;

use super::{core::HostCore, retirement::DeckVisit};
use crate::{
    DeckId, Host, HostCommand, HostOwner, HostRegistration,
    session::{
        decks::{Deck, DeckMsg, DeckWake, PendingSource},
        graph,
    },
};

/// The replacement source of a live deck: its control and its activation.
pub struct SourceHandle<D: DeckControl> {
    id: DeckId,
    generation: SourceGeneration,
    control: D::Control,
    activation: SourceCompletion,
}

impl<D: DeckControl> SourceHandle<D> {
    /// The deck whose source this handle replaces.
    #[must_use]
    pub const fn id(&self) -> DeckId {
        self.id
    }

    /// The generation the replacement installs; provisional until activation.
    #[must_use]
    pub const fn generation(&self) -> SourceGeneration {
        self.generation
    }

    /// The control of the replacement source.
    #[must_use]
    pub fn control(&self) -> &D::Control {
        &self.control
    }

    /// The applied frame once the audio thread activated the replacement.
    ///
    /// # Errors
    /// Returns `NotReady` before an answer and the refusal of a rejected
    /// replacement.
    pub fn try_activation(&mut self) -> Result<Option<SourceActivation>, PlayError> {
        self.activation.try_activation()
    }
}

impl<D: DeckControl> Deref for SourceHandle<D> {
    type Target = D::Control;

    fn deref(&self) -> &Self::Target {
        &self.control
    }
}

impl<S: 'static, O: HostOwner<S>> Host<S, O> {
    /// Posts `deck` as the next source of the deck `id`. The ticket settles at
    /// admission; the handle reports the applied frame.
    ///
    /// # Errors
    /// Returns `Unsupported` when the deck cannot stage a replacement,
    /// `InvalidSource` when `expected` cannot advance, and the refusal of the
    /// owner's admission.
    pub fn post_replace_source<D, Face: ?Sized>(
        &mut self,
        id: DeckId,
        expected: SourceGeneration,
        at: When<SessionFrame>,
        deck: D,
    ) -> Result<(SourceHandle<D>, Ticket<PlayError>), PlayError>
    where
        D: DeckControl,
        O: HostRegistration<S, D, Face>,
    {
        let generation = expected.checked_next().ok_or(PlayError::InvalidSource)?;
        let control = deck.control();
        let mut deck = O::into_deck(deck);
        let (request, activation) = SourceRequest::new(expected, at);
        deck.source_binding()
            .ok_or(PlayError::Unsupported)?
            .stage(request)?;
        let ticket = self.send(HostCommand::Register { id, deck }.into())?;
        Ok((
            SourceHandle {
                id,
                generation,
                control,
                activation,
            },
            ticket,
        ))
    }

    /// Replaces the source of the deck `id` and answers after admission.
    ///
    /// # Errors
    /// Returns `NotReady` where the caller cannot wait for the owner, and
    /// every refusal of [`Host::post_replace_source`].
    pub fn replace_source<D, Face: ?Sized>(
        &mut self,
        id: DeckId,
        expected: SourceGeneration,
        at: When<SessionFrame>,
        deck: D,
    ) -> Result<SourceHandle<D>, PlayError>
    where
        D: DeckControl,
        O: HostRegistration<S, D, Face>,
    {
        if !self.dispatcher.can_wait_for_owner() {
            return Err(PlayError::NotReady);
        }
        let (handle, ticket) = self.post_replace_source(id, expected, at, deck)?;
        crate::session::protocol::settle(ticket).map_err(PlayError::from)?;
        Ok(handle)
    }
}

impl<S, D> HostCore<S, D>
where
    S: HasPool<f32> + Send + Sync + 'static,
    D: ?Sized + HostedDeck<S>,
{
    /// Idles the output a failed registration left without decks.
    pub(super) fn abandon_registration(&mut self) -> Result<(), PlayError> {
        if self.session.deck_nodes.is_empty() {
            graph::idle(&mut self.session)?;
            graph::drop_idle_context(&mut self.session)?;
        }
        Ok(())
    }

    /// Admits a prepared source onto the stream. A workerless deck MUST carry
    /// a source when it reserves slots, no source can add uncompensated delay,
    /// and a replacement MUST keep the bypass layout and fit the slot targets
    /// of the incumbent.
    pub(super) fn validate_source_route(
        &self,
        layout: SourceLayout,
        fit: SourceFit,
        current: Option<&Deck<S, D>>,
    ) -> Result<(), PlayError> {
        if layout.latency_frames.get() != 0 {
            return Err(PlayError::RouteUnavailable {
                reason: "the source adds uncompensated latency".into(),
            });
        }
        if !fit.sourced && fit.workerless && fit.slots != 0 {
            return Err(PlayError::InvalidSource);
        }
        let Some(current) = current else {
            return Ok(());
        };
        if layout.bypass != current.layout.bypass {
            return Err(PlayError::RouteUnavailable {
                reason: "the replacement changes the bypass layout".into(),
            });
        }
        if fit.slots > current.slot_capacity {
            return Err(PlayError::RouteUnavailable {
                reason: "the replacement needs more slot targets".into(),
            });
        }
        Ok(())
    }

    /// Sends a replacement to the audio thread and holds its owner until the
    /// swap receipt settles. The incumbent keeps playing until then.
    pub(super) fn admit_source(
        &mut self,
        id: DeckId,
        mut deck: Box<D>,
        request: SourceRequest,
    ) -> Result<(), PlayError> {
        let index = self.decks.index(id)?;
        let generation = self.decks.0[index].1.generation;
        let open =
            self.decks.0[index].1.pending_source.is_none() && !self.decks.0[index].1.releasing;
        let refusal = if !open {
            Some(PlayError::NotReady)
        } else if request.expected != generation {
            Some(PlayError::StaleGeneration)
        } else if matches!(request.at, When::Deferred) {
            Some(PlayError::Untimed)
        } else {
            generation
                .checked_next()
                .map_or(Some(PlayError::InvalidSource), |_| None)
        };
        if let Some(error) = refusal {
            let _ = request.completion.send(Err(error.clone()));
            return Err(error);
        }
        let Some(next) = generation.checked_next() else {
            return Err(PlayError::InvalidSource);
        };
        deck.accept_tempo(self.session.timeline.trajectory());
        let shape = self.negotiated_shape()?;
        let pools = deck.worker().map_or_else(
            || self.session.output.pools.clone(),
            |worker| worker.pools().clone(),
        );
        let config = deck.mixer_config();
        let source = deck.prepare_source(shape, &pools)?;
        let layout = source
            .as_ref()
            .map_or(SourceLayout::default(), |prepared| prepared.layout);
        let route = {
            let current = &self.decks.0[index].1;
            self.validate_source_route(
                layout,
                SourceFit {
                    sourced: source.is_some(),
                    workerless: deck.worker().is_none(),
                    slots: config.slots().get(),
                },
                Some(current),
            )
        };
        if let Err(error) = route {
            let _ = request.completion.send(Err(error.clone()));
            return Err(error);
        }
        let prepared = match self
            .prepare_deck_registration(deck.resource_prep(), deck.worker())
            .and_then(|_| {
                SourceSwap::prepare(source, config, shape, &pools).map_err(PlayError::from)
            }) {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = request.completion.send(Err(error.clone()));
                return Err(error);
            }
        };
        let scope = self.decks.0[index].1.scope;
        let sent = self
            .session
            .channel
            .as_mut()
            .ok_or(PlayError::Closed)
            .and_then(|channel| {
                let mut port = channel.scope(scope).ok_or(PlayError::Closed)?;
                port.send(
                    request.at,
                    Batch {
                        basis: Vec::new(),
                        commands: vec![DeckPart::SwapSource {
                            expected: generation,
                            next,
                            prepared,
                        }],
                    },
                )
                .map_err(|error| match error {
                    SendError::Full(_) => PlayError::Full("deck"),
                    SendError::Target(_) | SendError::Closed(_) => PlayError::Closed,
                })
            });
        let seq = match sent {
            Ok(seq) => seq,
            Err(error) => {
                let _ = request.completion.send(Err(error.clone()));
                return Err(error);
            }
        };
        self.decks.0[index].1.pending_source = Some(PendingSource {
            seq,
            candidate: deck,
            next,
            layout,
            request,
        });
        Ok(())
    }

    /// Settles the receipt of an admitted replacement. The incumbent answers
    /// its last batch and leaves; the candidate takes the deck. A rejected
    /// swap keeps the incumbent and drops the candidate here.
    pub(super) fn settle_source(&mut self, index: usize, receipt: Receipt<DeckProtocol>) {
        let Some(pending) = self.decks.0[index].1.pending_source.take() else {
            return;
        };
        let activation = match receipt.outcome() {
            Outcome::Applied { at, .. } => Ok(SourceActivation {
                generation: pending.next,
                at: *at,
            }),
            Outcome::Rejected(reason) => Err(activation_error(*reason)),
        };
        let seq = receipt.seq();
        let (outcome, mut batch) = receipt.into();
        let clock = self.clock();
        let output = self.session.root_view.output.get();
        let record = &mut self.decks.0[index].1;
        if let Some(mut port) = self
            .session
            .channel
            .as_mut()
            .and_then(|channel| channel.scope(record.scope))
        {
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
        drop(batch);
        let PendingSource {
            candidate,
            next,
            layout,
            request,
            ..
        } = pending;
        let activation = match activation {
            Ok(activation) => activation,
            Err(error) => {
                let _ = request.completion.send(Err(error));
                drop(candidate);
                return;
            }
        };
        let record = &mut self.decks.0[index].1;
        self.retired_dispatches.append(&mut record.dispatches);
        record.deck.source_binding().map(SourceBinding::retire);
        record.deck.release();
        record.deck = candidate;
        record.generation = next;
        record.layout = layout;
        let id = self.decks.0[index].0;
        record.deck.accept_tempo(self.session.timeline.trajectory());
        record
            .deck
            .hold(DeckWake::waker(&self.inbox, DeckMsg::Drain(id)));
        let _ = request.completion.send(Ok(activation));
        let _ = self.with_deck(id, &mut |deck, out, pass| deck.drain(pass, out));
    }
}

fn activation_error(reason: Rejection<DeckRefusal>) -> PlayError {
    match reason {
        Rejection::Refused(DeckRefusal::StaleGeneration) => PlayError::StaleGeneration,
        Rejection::Refused(DeckRefusal::InvalidSource) => PlayError::InvalidSource,
        Rejection::Refused(reason) => PlayError::Deck(reason),
        Rejection::Late => PlayError::Late,
        Rejection::Stale => PlayError::StaleGeneration,
        Rejection::Aborted | Rejection::Unanswered => PlayError::Closed,
    }
}

/// What a deck with a prepared source asks of its route.
#[derive(Clone, Copy)]
pub(super) struct SourceFit {
    sourced: bool,
    workerless: bool,
    slots: usize,
}
