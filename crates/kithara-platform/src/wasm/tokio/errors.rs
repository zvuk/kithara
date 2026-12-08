/// All senders dropped; the watched value will never change again.
#[derive(Debug, Clone, Copy, derive_more::Display, PartialEq, Eq, derive_more::Error)]
#[display("watch channel closed")]
#[error(ignore)]
pub struct RecvError;

/// Returned by `Sender::send` when no receivers remain; carries the value back.
#[derive(derive_more::Debug, derive_more::Display, derive_more::Error)]
#[debug("SendError(..)")]
#[display("sending on a watch channel with no receivers")]
#[error(ignore)]
pub struct SendError<T>(pub T);
