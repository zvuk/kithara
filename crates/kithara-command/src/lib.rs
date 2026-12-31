mod channel;
mod config;
mod live;
mod mailbox;
mod protocol;
mod publication;
mod receipt;
#[cfg(test)]
mod wakes;

pub use channel::{
    Deferred, Due, Inbox, LevelInbox, Port, SendError, Sender, Step, Timed, channel, scoped,
};
pub use config::ChannelConfig;
pub use live::{Live, LiveError, SettledChange};
pub use mailbox::{
    Answer, Mailbox, Post, PostError, Postbox, Refused, Ticket, answering_mailbox, mailbox,
};
pub use protocol::{Batch, Protocol, Seq, Target, When};
pub use publication::{Participant, Publication, PublicationGuard, PublicationState};
pub use receipt::{Outcome, Receipt, Rejection};
pub use scoped::{
    Closed, OpenError, RootReservation, ScopeId, ScopeSender, ScopedConfig, ScopedInbox,
    ScopedReceipt, ScopedSender, StaleScope, scoped_channel,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
