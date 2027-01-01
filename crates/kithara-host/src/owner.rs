use std::task::Poll;

use kithara_command::{Rejection, Seq, When};
use kithara_platform::maybe_send::MaybeSend;
pub use kithara_play::DeckControl;
use kithara_play::{DeckPass, FxSlotChange, HostedDeck, Outbox, PlayError};
use kithara_signal::{FrameCount, SessionFrame};

use crate::{HostSettingsChange, HostSettingsExec};

/// The existing identity used for decks and their beat grids.
pub type DeckId = kithara_warp::BeatGridId;

type DeckVisit<'a, D> = &'a mut (dyn FnMut(&mut D, &mut Outbox<'_>, DeckPass<'_>) + 'a);
type EachDeckVisit<'a, D> = &'a mut (dyn FnMut(DeckId, &mut D, &mut Outbox<'_>, DeckPass<'_>) + 'a);

/// The clock one owner pass reads once: its frame and delivery leads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassClock {
    /// The session frame read at the start of the pass.
    pub now: SessionFrame,
    /// Frames a batch that wakes the worker takes to reach the mixer.
    pub delivery: FrameCount,
    /// Frames a batch of deck parts takes to reach the mixer.
    pub deck_delivery: FrameCount,
}

impl PassClock {
    pub(crate) fn earliest(self) -> SessionFrame {
        self.now + self.delivery
    }
}

/// What the session thread drives, including decorators over its base owner.
pub trait HostOwner<S>:
    HostSettingsExec<(), At = When<SessionFrame>, Output = Result<Option<Seq>, PlayError>> + 'static
{
    /// Commands posted by the Host handle.
    type Command: From<HostCommand<Self::Deck>> + MaybeSend;
    /// The deck objects held by this owner.
    type Deck: ?Sized + HostedDeck<S>;

    /// Returns a root request identity; shared tempo is accepted only at publication.
    /// Settings reports root application; later source faults remain local playback failures.
    ///
    /// # Errors
    /// Propagates registration and deck-close refusals.
    /// Returns [`PlayError::Late`] or [`PlayError::Untimed`] for bad timing, and [`PlayError::InvalidParameter`] for invalid settings.
    /// Returns [`PlayError::Session`] for graph, tap, backend, or [`SessionError::HostQueueFull`](crate::session::SessionError::HostQueueFull) failures.
    /// Returns [`PlayError::Internal`] for owner setup failure, and
    /// [`PlayError::Closed`] for a retired command channel.
    fn apply(&mut self, command: Self::Command) -> Result<Option<Seq>, PlayError>;

    /// Reads the iteration clock and settles receipts before handling posts.
    fn begin_pass(&mut self);

    /// The current pass's clock, absent before a render graph exists or while suspended.
    fn clock(&self) -> Option<PassClock>;

    /// Lends each deck its outbox and current pass.
    fn each_deck(&mut self, visit: EachDeckVisit<'_, Self::Deck>);

    /// Available batches in the host ring.
    fn host_room(&self) -> usize;

    /// Settles executor receipts and publishes the owner snapshot.
    fn pass(&mut self) -> Vec<HostSettled>;

    /// Pending during an already-started asynchronous output preparation; otherwise Ready(Ok).
    /// Ready(Err) carries the original startup refusal.
    fn poll_output(&mut self) -> Poll<Result<(), PlayError>>;

    /// Prepares the offline stream before the block's owner publication.
    ///
    /// # Errors
    /// Returns [`PlayError::Session`] on graph or backend startup failure, or
    /// [`PlayError::Internal`] when offline support is absent or the host is realtime.
    fn prepare_offline(&mut self) -> Result<(), PlayError>;

    /// Builds and holds a deck's mixer and owner record.
    ///
    /// # Errors
    /// Returns [`PlayError::Session`] for duplicate deck identities, missing
    /// context, invalid buffer geometry, graph edits, or backend startup failure.
    /// Returns [`PlayError::Internal`] for a missing worker, dispatcher startup,
    /// scope allocation failure, or invalid mixer settings. Returns
    /// [`PlayError::Closed`] for a retired channel or deck scope.
    fn register(&mut self, id: DeckId, deck: Box<Self::Deck>) -> Result<(), PlayError>;

    /// A release post waits for this deck's scope retirement.
    fn release_id(command: &Self::Command) -> Option<DeckId>;

    /// Answers a release post the owner cannot take while its output prepares.
    /// `None` keeps the post for a later pass.
    fn blocked_release(&mut self, _id: DeckId) -> Option<PlayError> {
        None
    }

    /// Processes one offline block after the owner has published its commands.
    ///
    /// # Errors
    /// Returns [`PlayError::Internal`] if offline support or the prepared stream
    /// is absent, or if the timeline or output buffer geometry is invalid.
    fn render_offline(
        &mut self,
        position: u64,
        frames: usize,
        output: &mut [f32],
    ) -> Result<(), PlayError>;

    /// Keeps the session clock advancing even when its output is silent.
    fn require_continuous_output(&mut self);

    /// Reads the latest applied transport anchor from its processor observation.
    fn transport(&mut self) -> Option<crate::api::SessionTransportSnapshot>;

    /// Lends the named deck its outbox and current pass.
    ///
    /// # Errors
    /// Returns [`PlayError::Session`] with
    /// [`SessionError::DeckNotFound`](crate::session::SessionError::DeckNotFound) if the
    /// deck is absent, or [`PlayError::Closed`] if its channel or scope is retired.
    fn with_deck(&mut self, id: DeckId, visit: DeckVisit<'_, Self::Deck>) -> Result<(), PlayError>;
}

/// Converts a concrete control-bearing deck into the owning layer's held face.
/// `Face` selects the source capability converted into [`HostOwner::Deck`].
pub trait HostRegistration<S, D: DeckControl, Face: ?Sized>: HostOwner<S> {
    /// Transfers the deck without duplicating its owner or control endpoint.
    fn into_deck(deck: D) -> Box<Self::Deck>;
}

/// One operation on the canonical owner, answered after checks and sending.
pub enum HostCommand<D: ?Sized> {
    RegisterSampler(Box<crate::SamplerRegistration>),
    SamplerInterruption(crate::InterruptionKind),
    Register {
        id: DeckId,
        deck: Box<D>,
    },
    Configure(HostSettingsChange, When<SessionFrame>),
    Fx {
        at: When<SessionFrame>,
        changes: Vec<FxSlotChange>,
    },
    Close(DeckId),
    Release(DeckId),
    AttachOutputs {
        tap: crate::api::Tap,
        outputs: kithara_output::OutputGroup,
    },
    DetachOutputs {
        tap: crate::api::Tap,
    },
    Restart,
    SetOutputDevice(crate::OutputDeviceSelection),
    /// Carries one cycle request to the session owner. The bus of the request
    /// reports its outcome.
    Cycle(crate::api::CycleEnvelope),
}

/// The final outcome of a host-settings batch.
#[derive(Clone, Debug)]
pub enum HostSettled {
    Settings {
        seq: Seq,
        change: HostSettingsChange,
        outcome: Result<SessionFrame, Rejection<PlayError>>,
    },
    Batch {
        seq: Seq,
        outcome: Result<SessionFrame, Rejection<PlayError>>,
    },
    Closed {
        deck: DeckId,
    },
}
