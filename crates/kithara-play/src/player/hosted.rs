use std::task::Waker;

use kithara_bufpool::PoolRegion;
use kithara_command::Seq;
use kithara_render::{
    bridge::DeckSnapshot,
    rt::{DeckMixerConfig, PreparedSource, StreamShape},
};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::TempoTrajectory;

use super::{Outbox, TrackReceipt};
use crate::{OutputSnapshot, PlayError, PlayWorker, ResourcePrep, SourceBinding};

/// A deck's public control endpoint before the owner registers it.
pub trait DeckControl {
    /// The handle retained while the owner holds the deck.
    type Control;

    /// Hands out a control handle without binding or seating the deck.
    fn control(&self) -> Self::Control;
}

/// A deck as the engine owner holds it. The owner builds the deck's mixer
/// from [`HostedDeck::mixer_config`] and the session FX rack. Each pass
/// lends an [`Outbox`] over mixer and dispatcher, delivering every receipt
/// and event of its slots.
pub trait HostedDeck<S>: Send + 'static {
    /// Receives the complete Host trajectory after its publication decision.
    fn accept_tempo(&mut self, _trajectory: &TempoTrajectory) {}

    /// Stops the deck's tracks and lets their slots go.
    ///
    /// # Errors
    ///
    /// Returns why the release did not go out.
    fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;

    /// Runs every command the deck's handles posted since the last drain.
    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>);

    /// An executor took the deck: `waker` tells it when the deck's handles
    /// post a command.
    fn hold(&mut self, waker: Waker);

    /// The mixer the owner builds for this deck when it registers it.
    fn mixer_config(&self) -> DeckMixerConfig;

    /// Submits proposals without changing accepted track programmes.
    /// # Errors
    /// Returns the admission refusal from an affected track.
    fn prepare_tempo(
        &mut self,
        _proposal: &mut super::TempoProposal<'_>,
        _out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        Ok(())
    }

    /// The executor let the deck go: later commands wait for the next one.
    fn release(&mut self);

    /// Resource-loading policy checked against the session before registration.
    /// Decks that do not load resources have no preparation policy.
    fn resource_prep(&self) -> Option<&ResourcePrep<S>> {
        None
    }

    /// Takes a receipt or an event of the deck's slots.
    fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>);

    /// Bounds of this deck's affected tempo participants; ordinary decks have none.
    fn tempo_bounds(&self, pass: DeckPass<'_>) -> super::TempoBounds {
        super::TempoBounds::empty_at(pass.earliest())
    }

    /// One step of session time.
    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>);

    /// Whether pending deck work needs the output clock to advance.
    fn wants_output(&self) -> bool;

    /// The worker and typed pools shared by the deck's resource loads.
    fn worker(&self) -> Option<&PlayWorker<S>>;

    /// The binding that stages a source replacement and owns the lifetime of
    /// this deck's controls. Decks that cannot be replaced have none.
    fn source_binding(&mut self) -> Option<&mut SourceBinding> {
        None
    }

    /// Prepares the instrument source of this deck for the negotiated stream.
    /// `None` selects the deck's own tracks.
    ///
    /// # Errors
    /// Returns why the source cannot serve this stream.
    fn prepare_source(
        &mut self,
        _shape: StreamShape,
        _pools: &PoolRegion<S>,
    ) -> Result<Option<PreparedSource>, PlayError> {
        Ok(None)
    }
}

/// What the owner tells its deck on one pass.
#[derive(Clone, Copy, Debug)]
pub struct DeckPass<'a> {
    /// Mix confirmed by the Host's Applied receipts.
    pub mix: crate::DeckMixSettings,
    /// The platform holds the output until the mixer has published past suspension.
    pub suspended: bool,
    /// The session frame the pass stands on.
    pub now: SessionFrame,
    /// Frames a batch that wakes the worker takes to reach the mixer: the
    /// session thread, the worker's wake and one block.
    pub delivery: FrameCount,
    /// Frames a batch of deck parts takes to reach the mixer: the session
    /// thread and one block, with no worker on its way.
    pub deck_delivery: FrameCount,
    /// The session output observed by the owner for this pass.
    pub output: &'a OutputSnapshot,
    /// What the mixer last published of the deck's slots.
    pub deck: &'a DeckSnapshot,
    /// Latest accepted tempo root in the plan, including folded steps.
    pub tempo_revision: Option<(SessionEpoch, Seq)>,
    /// The session tempo the Host accepted: the applied steps and the
    /// accepted ones the session has not reached yet.
    pub planned_tempo: &'a TempoTrajectory,
}

impl DeckPass<'_> {
    /// Delivery starts no earlier than the mixer's published frontier.
    #[must_use]
    pub fn admission_frame(&self) -> SessionFrame {
        self.now.max(self.deck.at)
    }

    delegate::delegate! {
        to self {
            /// The earliest frame a batch sent on this pass can apply on.
            #[must_use]
            #[expr($ + self.delivery)]
            #[call(admission_frame)]
            pub fn earliest(&self) -> SessionFrame;
            /// The earliest frame a batch of deck parts sent on this pass can apply on.
            #[must_use]
            #[expr($ + self.deck_delivery)]
            #[call(admission_frame)]
            pub fn deck_earliest(&self) -> SessionFrame;
        }
    }
}
