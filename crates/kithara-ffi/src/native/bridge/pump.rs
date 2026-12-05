use kithara::{
    events::{Envelope, EventReceiver, EventSet},
    platform::{CancelToken, tokio, tokio::sync::broadcast},
};

/// The one native receive policy every bridge event task runs.
///
/// Pumps `rx` on the FFI runtime until `cancel` fires or the channel
/// closes: every envelope reaches `dispatch` in the order its receiver
/// yields it, a lag gap is pumped through, and a closed channel ends the
/// task. Each bridge keeps its own receiver and dispatch state, so no
/// ordering or state is shared between them.
pub(crate) fn spawn_event_pump<S: EventSet>(
    mut rx: EventReceiver<S>,
    cancel: CancelToken,
    mut dispatch: impl FnMut(&S) + Send + 'static,
) {
    tokio::task::spawn_on(&crate::FFI_RUNTIME, async move {
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                event = rx.recv() => {
                    match event {
                        Ok(Envelope { event, .. }) => dispatch(&event),
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });
}
