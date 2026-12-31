use std::ops::Deref;

use kithara_bufpool::PoolRegion;
use kithara_command::{Batch, Outcome, Port, Receipt, Rejection, SendError, Ticket, When};
use kithara_play::{
    DeckControl, DeckMixerConfig, HostedDeck, PlayError, PreparedSource, SourceActivation,
    SourceCompletion, SourceRequest, StreamShape, TrackReceipt,
};
use kithara_render::{
    bridge::{DeckPart, DeckProtocol, DeckRefusal, Returned, SourceGeneration},
    rt::{SourceLayout, SourceSwap},
};
use kithara_signal::{FrameCount, SessionFrame};

use super::{core::HostCore, retirement::DeckVisit};
use crate::{
    DeckId, Host, HostCommand, HostOwner, HostRegistration,
    consts::RETIRING_PASSES,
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
    /// Returns the refusal of a rejected replacement. Before an answer the
    /// result is `Ok(None)`.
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

    /// Admits a prepared source onto the stream. An instrument MUST be a
    /// prepared source without track slots; a player MUST hold slots and a
    /// resource worker. No source can add uncompensated delay, and a
    /// replacement MUST keep the bypass layout and fit the slot targets of
    /// the incumbent.
    pub(super) fn validate_source_route(
        &self,
        layout: SourceLayout,
        fit: SourceFit,
        current: Option<&Deck<S, D>>,
    ) -> Result<(), PlayError> {
        match (fit.sourced, fit.workerless, fit.slots) {
            (true, _, 0) | (false, false, 1..) => {}
            _ => return Err(PlayError::InvalidSource),
        }
        if layout.latency_frames.get() != 0 {
            return Err(PlayError::RouteUnavailable {
                reason: "the source adds uncompensated latency".into(),
            });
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
        let workerless = deck.worker().is_none();
        if self.decks.0[index].1.deck.source_binding().is_none() {
            let _ = request.completion.send(Err(PlayError::Unsupported));
            return Err(PlayError::Unsupported);
        }
        let admitted = self
            .prepare_source_inner(&mut deck)
            .and_then(|candidate| self.validate_replacement(index, candidate, workerless));
        let admitted = match admitted {
            Ok(admitted) => admitted,
            Err(error) => {
                let _ = request.completion.send(Err(error.clone()));
                return Err(error);
            }
        };
        let RegisteredSource {
            layout,
            prepared: source,
            config,
            shape,
            pools,
            ..
        } = admitted;
        let prepared = match self
            .prepare_deck_registration(deck.resource_prep(), deck.worker())
            .and_then(|_| {
                SourceSwap::prepare(
                    source,
                    config,
                    shape,
                    &pools,
                    self.decks.0[index].1.tail_frames,
                )
                .map_err(PlayError::from)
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
        batch.commands = std::mem::take(&mut batch.commands)
            .into_iter()
            .flat_map(|part| match part {
                DeckPart::Returned(Returned::Source(displaced)) => displaced.into_returns(),
                other => vec![other],
            })
            .collect();
        let clock = self.session.iteration_clock;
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
        let id = self.decks.0[index].0;
        self.retire_lanes(index);
        let record = &mut self.decks.0[index].1;
        self.retired_dispatches.append(&mut record.dispatches);
        if let Some(binding) = record.deck.source_binding() {
            binding.retire();
        }
        record.deck.release();
        let incumbent = std::mem::replace(&mut record.deck, candidate);
        record.retiring = Some((incumbent, RETIRING_PASSES));
        record.generation = next;
        record.layout = layout;
        record.retired_before = Some(seq);
        record.deck.accept_tempo(self.session.timeline.trajectory());
        record
            .deck
            .hold(DeckWake::waker(&self.inbox, DeckMsg::Drain(id)));
        let _ = request.completion.send(Ok(activation));
    }

    /// Answers a later receipt through the displaced owner it belongs to, so
    /// its detach answers release the lanes it admitted.
    pub(super) fn settle_retiring(&mut self, index: usize, receipt: Receipt<DeckProtocol>) {
        let Some((mut incumbent, passes)) = self.decks.0[index].1.retiring.take() else {
            return;
        };
        let seq = receipt.seq();
        let (outcome, mut batch) = receipt.into();
        let output = self.session.root_view.output.get();
        let record = &mut self.decks.0[index].1;
        let mut port = self
            .session
            .channel
            .as_mut()
            .and_then(|channel| channel.scope(record.scope));
        let Some(port) = port.as_mut() else {
            self.decks.0[index].1.retiring = Some((incumbent, passes));
            return;
        };
        let mut deck = DeckVisit::open(
            record,
            port,
            &mut self.dispatcher,
            self.session.iteration_clock,
            &output,
            &self.session.timeline,
        );
        incumbent.settle(
            TrackReceipt::Deck {
                seq,
                outcome: &outcome,
                batch: &mut batch,
            },
            deck.pass,
            &mut deck.out,
        );
        self.decks.0[index].1.retiring = Some((incumbent, passes));
    }

    /// Counts down the receipt passes of every displaced owner. One that ran
    /// out hands its outstanding dispatches to retirement and drops.
    pub(super) fn tick_retiring(&mut self) {
        for (_, record) in &mut self.decks.0 {
            let Some((incumbent, passes)) = record.retiring.take() else {
                continue;
            };
            if passes > 1 {
                record.retiring = Some((incumbent, passes - 1));
            } else {
                self.retired_dispatches.append(&mut record.dispatches);
            }
        }
    }

    /// Closes the incumbent of a settled replacement so its admitted lanes
    /// release off the audio thread, as a deck closure does.
    fn retire_lanes(&mut self, index: usize) {
        let clock = self.session.iteration_clock;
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
        let mut deck = DeckVisit::open(
            record,
            &mut port,
            &mut self.dispatcher,
            clock,
            &output,
            &self.session.timeline,
        );
        if let Err(error) = deck.deck.close(&mut deck.out) {
            tracing::error!(%error, "a replaced source could not close its lanes");
        }
    }

    /// Validates a prepared candidate against the incumbent it replaces.
    fn validate_replacement(
        &self,
        index: usize,
        candidate: RegisteredSource<S>,
        workerless: bool,
    ) -> Result<RegisteredSource<S>, PlayError> {
        self.validate_source_route(
            candidate.layout,
            SourceFit {
                sourced: candidate.prepared.is_some(),
                workerless,
                slots: candidate.slots,
            },
            Some(&self.decks.0[index].1),
        )?;
        Ok(candidate)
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
    pub(super) sourced: bool,
    pub(super) workerless: bool,
    pub(super) slots: usize,
}

/// A deck's prepared source and the geometry it registers with.
pub(super) struct RegisteredSource<S> {
    pub(super) layout: SourceLayout,
    pub(super) slots: usize,
    pub(super) prepared: Option<PreparedSource>,
    pub(super) pools: PoolRegion<S>,
    pub(super) shape: StreamShape,
    pub(super) config: DeckMixerConfig,
    pub(super) tail_frames: FrameCount,
}
