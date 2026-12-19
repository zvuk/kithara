use std::task::Waker;

use kithara_command::{
    Batch, Live, LiveError, Outcome, Participant, Port, Receipt, Rejection, SendError, Sender, Seq,
    When,
};
use kithara_effects::eq::{EqConfig, EqLayout};
use kithara_render::{
    DispatcherCommand, DispatcherProtocol, LaneFrame, LaneId, LaneProtocol, LoadRequest,
    ServiceClass,
    bridge::{DeckEvent, DeckPart, DeckProtocol, Slot},
};
pub use kithara_signal::Bound;
use kithara_signal::SessionFrame;

use crate::{
    DeckEqChange, DeckFxChange, DeckMixSettings, DeckMixSettingsChange, DeckPass, InterruptionKind,
    PlayError, ResourceLoad, SessionEvent,
};

/// One loaded track or a deck built of them. It changes its own state on
/// the owner's thread and reaches executors only through its lent
/// [`Outbox`].
pub trait Player {
    /// What the player is told to do.
    type Command;
    /// What the player shows of itself.
    type Snapshot;

    /// Applies `command` and returns the number of the batch it became, if one
    /// went out on its own.
    ///
    /// # Errors
    ///
    /// Returns why nothing was sent: a refused change, or a queue with no
    /// room.
    fn apply(
        &mut self,
        command: Self::Command,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError>;

    /// The proven entry nearest to `bound` on its requested side, if known.
    ///
    /// `out` lends the owner pass. A pass-dependent player without clocks
    /// answers `None`.
