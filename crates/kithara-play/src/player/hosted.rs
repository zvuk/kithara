use std::task::Waker;

use kithara_effects::DeckEffect;
use kithara_render::{bridge::DeckSnapshot, rt::DeckMixerConfig};
use kithara_signal::{FrameCount, SessionFrame};
use kithara_sync::TempoTrajectory;

use super::{Outbox, TrackReceipt};
use crate::{OutputSnapshot, PlayError, PlayWorker, ResourcePrep};

/// A deck's public control endpoint before the owner registers it.
pub trait DeckControl {
    /// The handle retained while the owner holds the deck.
    type Control;

    /// Hands out a control handle without binding or seating the deck.
    fn control(&self) -> Self::Control;
}

/// A deck as the engine owner holds it: the owner builds the deck's mixer from
/// [`HostedDeck::mixer_config`] and [`HostedDeck::take_fx`], lends the deck an [`Outbox`] over that mixer
/// and the dispatcher for each pass, and hands it every receipt and event of
/// its slots.
pub trait HostedDeck<S>: Send + 'static {
    /// Receives the complete Host trajectory after its publication decision.
    fn accept_tempo(&mut self, _trajectory: &TempoTrajectory) {}

    /// Bounds of this deck's affected tempo participants; ordinary decks have none.
    fn tempo_bounds(&self, pass: DeckPass<'_>) -> super::TempoBounds {
        super::TempoBounds {
            participants: 0,
            earliest: pass.earliest(),
            ready: true,
        }
    }

    /// Submits proposals without changing accepted track programmes.
    ///
    /// # Errors
    /// Returns the admission refusal from an affected track.
    fn prepare_tempo(
        &mut self,
        _proposal: &mut super::TempoProposal<'_>,
        _out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        Ok(())
    }
    /// Whether pending deck work needs the output clock to advance.
    fn wants_output(&self) -> bool;

    /// The worker and typed pools shared by the deck's resource loads.
    fn worker(&self) -> Option<&PlayWorker<S>>;

    /// Resource-loading policy checked against the session before registration.
    /// Decks that do not load resources have no preparation policy.
    fn resource_prep(&self) -> Option<&ResourcePrep<S>> {
        None
    }

    /// The mixer the owner builds for this deck when it registers it.
    fn mixer_config(&self) -> DeckMixerConfig;

    /// Hands over the deck's prepared effects, one per FX unit in unit order,
    /// once when the owner builds its mixer; the mixer holds them for the
    /// deck's lifetime.
    fn take_fx(&mut self) -> Vec<Box<dyn DeckEffect>>;

    /// Runs every command the deck's handles posted since the last drain.
    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>);

    /// Takes a receipt or an event of the deck's slots.
    fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>);

    /// One step of session time.
    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>);

    /// Stops the deck's tracks and lets their slots go.
    ///
    /// # Errors
    ///
    /// Returns why the release did not go out.
    fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;

    /// An executor took the deck: `waker` tells it when the deck's handles
    /// post a command.
    fn hold(&mut self, waker: Waker);

    /// The executor let the deck go: later commands wait for the next one.
    fn release(&mut self);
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
