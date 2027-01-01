use std::ops::Deref;

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_command::{Batch, Outcome, Port, Receipt, Rejection, SendError, When};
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
    session::{
        decks::{Deck, DeckMsg, DeckWake, PendingSource, SourceStage},
        graph,
        protocol::HostTicket,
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
    /// The control of the replacement source.
    #[must_use]
    pub fn control(&self) -> &D::Control {
        &self.control
    }

    /// The generation the replacement installs; provisional until activation.
    #[must_use]
    pub const fn generation(&self) -> SourceGeneration {
        self.generation
    }

    /// The deck whose source this handle replaces.
    #[must_use]
    pub const fn id(&self) -> DeckId {
        self.id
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
    /// Posts `deck` as the next source of the deck `id`. Admission returns
    /// `None` because the swap is not a root edit. The handle reports the applied frame.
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
    ) -> Result<(SourceHandle<D>, HostTicket), PlayError>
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

    /// Sends a replacement to the audio thread and holds its owner until the
    /// swap receipt settles. The incumbent keeps playing until then.
    pub(super) fn admit_source(
        &mut self,
        id: DeckId,
        mut deck: Box<D>,
        request: SourceRequest,
    ) -> Result<(), PlayError>
    where
        S: HasPool<f32> + Send + Sync + 'static,
    {
        let index = self.decks.index(id)?;
        let generation = self.decks.0[index].1.generation;
        let open = !self.decks.0[index].1.fenced();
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
        let record = &mut self.decks.0[index].1;
        record.last_sent = Some(seq);
        record.pending_source = Some(PendingSource {
            seq,
            candidate: deck,
            next,
            layout,
            stage: SourceStage::Pending(request),
        });
        Ok(())
    }

    /// Closes an incumbent whose swap applied. A full deck defers the close to
    /// the next pass; a closed or gone session ends the close.
    pub(super) fn close_source(&mut self, index: usize) {
        let record = &mut self.decks.0[index].1;
        let Some(mut port) = self
            .session
            .channel
            .as_mut()
            .and_then(|channel| channel.scope(record.scope))
        else {
            return;
        };
        let output = self.session.root_view.output.get();
        let mut visit = DeckVisit::open(
            record,
            &mut port,
            &mut self.dispatcher,
            self.session.iteration_clock,
            &output,
            &self.session.timeline,
        );
        match visit.deck.close(&mut visit.out) {
            Ok(()) | Err(PlayError::Closed | PlayError::SessionGone { .. }) => {}
            Err(PlayError::Full(_)) => return,
            Err(error) => {
                tracing::error!(%error, "a displaced source could not close");
                return;
            }
        }
        if let Some(pending) = &mut self.decks.0[index].1.pending_source {
            pending.stage = SourceStage::Draining;
        }
    }

    /// Installs the candidate once the incumbent's dispatcher work ended. The
    /// candidate settles no receipt at or below the incumbent's last sequence.
    pub(super) fn finish_source(&mut self, index: usize) {
        self.drain_events(index);
        let (id, record) = &mut self.decks.0[index];
        let Some(pending) = record.pending_source.take() else {
            return;
        };
        record.retired_through = record.last_sent;
        record.deck = pending.candidate;
        record.generation = pending.next;
        record.layout = pending.layout;
        record.session_bus = record
            .deck
            .resource_prep()
            .map_or_else(Default::default, |prep| prep.bus.clone());
        record.deck.accept_tempo(self.session.timeline.trajectory());
        record
            .deck
            .hold(DeckWake::waker(&self.inbox, DeckMsg::Drain(*id)));
        self.resume_source(index);
    }

    /// Drains and ticks the deck that owns the record now, including the
    /// posts a candidate queued while it waited.
    fn resume_source(&mut self, index: usize) {
        let record = &mut self.decks.0[index].1;
        if record.releasing {
            return;
        }
        let Some(mut port) = self
            .session
            .channel
            .as_mut()
            .and_then(|channel| channel.scope(record.scope))
        else {
            return;
        };
        let output = self.session.root_view.output.get();
        let clock = self.session.iteration_clock;
        let mut visit = DeckVisit::open(
            record,
            &mut port,
            &mut self.dispatcher,
            clock,
            &output,
            &self.session.timeline,
        );
        visit.deck.drain(visit.pass, &mut visit.out);
        if clock.is_some() {
            visit.deck.tick(visit.pass, &mut visit.out);
        }
    }

    /// Hands the displaced tracks of an applied swap back to the incumbent as
    /// the PCM receipts that release its attached lanes.
    fn return_source_pcm(&mut self, index: usize, receipt: Receipt<DeckProtocol>) {
        let seq = receipt.seq();
        let (outcome, mut batch) = receipt.into();
        batch.commands = std::mem::take(&mut batch.commands)
            .into_iter()
            .flat_map(|part| match part {
                DeckPart::Returned(Returned::Source(displaced)) => displaced.into_returns(),
                other => vec![other],
            })
            .collect();
        batch.basis = batch
            .commands
            .iter()
            .filter_map(|part| match part {
                DeckPart::Returned(Returned::Pcm { slot, .. }) => Some((*slot, None)),
                _ => None,
            })
            .collect();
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
        let mut visit = DeckVisit::open(
            record,
            &mut port,
            &mut self.dispatcher,
            self.session.iteration_clock,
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

    /// Settles the receipt of an admitted replacement. An applied swap
    /// returns the displaced tracks to the incumbent and retires its controls;
    /// a rejected swap keeps the incumbent and resumes it.
    pub(super) fn settle_source(&mut self, index: usize, receipt: Receipt<DeckProtocol>) {
        let Some(mut pending) = self.decks.0[index].1.pending_source.take() else {
            return;
        };
        let SourceStage::Pending(request) =
            std::mem::replace(&mut pending.stage, SourceStage::Closing)
        else {
            self.decks.0[index].1.pending_source = Some(pending);
            return;
        };
        let activation = match receipt.outcome() {
            Outcome::Applied { at, .. } => SourceActivation {
                generation: pending.next,
                at: *at,
            },
            Outcome::Rejected(reason) => {
                let _ = request.completion.send(Err(activation_error(*reason)));
                drop(pending);
                self.resume_source(index);
                return;
            }
        };
        self.return_source_pcm(index, receipt);
        let record = &mut self.decks.0[index].1;
        if let Some(binding) = record.deck.source_binding() {
            binding.retire();
        }
        record.deck.release();
        record.pending_source = Some(pending);
        let _ = request.completion.send(Ok(activation));
    }

    /// Validates a prepared candidate against the incumbent it replaces.
    fn validate_replacement(
        &self,
        index: usize,
        candidate: RegisteredSource<S>,
        workerless: bool,
    ) -> Result<RegisteredSource<S>, PlayError> {
        Self::validate_source_route(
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

    /// Admits a prepared source onto the stream. An instrument MUST be a
    /// prepared source without track slots; a player MUST hold slots and a
    /// resource worker. No source can add uncompensated delay, and a
    /// replacement MUST keep the bypass layout and fit the slot targets of
    /// the incumbent.
    pub(super) fn validate_source_route(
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
}

fn activation_error(reason: Rejection<DeckRefusal>) -> PlayError {
    match reason {
        Rejection::Refused(DeckRefusal::StaleGeneration) | Rejection::Stale => {
            PlayError::StaleGeneration
        }
        Rejection::Refused(DeckRefusal::InvalidSource) => PlayError::InvalidSource,
        Rejection::Refused(reason) => PlayError::Deck(reason),
        Rejection::Late => PlayError::Late,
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
