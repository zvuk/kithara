use kithara::{
    events::{Envelope, EventReceiver, EventSet},
    platform::{CancelToken, tokio, tokio::sync::broadcast},
};

/// The one native receive policy every bridge event task runs.
///
/// Pumps `rx` until `cancel` fires or the channel closes. Forwards envelopes
/// to `dispatch` in order, continuing past lag gaps. Each bridge owns its
/// receiver and state independently.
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
