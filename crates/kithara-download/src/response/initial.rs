use std::{
    fmt,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures::Stream;
use kithara_net::{Headers, NetError};
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex},
    tokio,
};
use url::Url;

use crate::PeerHandle;

/// A live response transferable between workers without moving a platform body.
/// The single consumer owns the peer until the body is drained or dropped.
#[derive(derive_more::Debug)]
pub struct InitialResponse {
    /// Response headers available before the first body byte.
    pub headers: Headers,
    /// Effective URL after redirects.
    pub url: Option<Url>,
    pub(crate) cancel: CancelToken,
    #[debug(skip)]
    pub(crate) _peer: PeerHandle,
    #[debug(skip)]
    pub(crate) body: tokio::sync::mpsc::Receiver<Result<Bytes, NetError>>,
    pub(crate) prefix: std::collections::VecDeque<Bytes>,
}

/// Cloneable configuration transfer slot. Taking it transfers ownership once;
/// cloning the slot never clones the response or opens another request.
#[derive(Clone)]
pub struct InitialResponseSlot(Arc<Mutex<Option<InitialResponse>>>);

impl fmt::Debug for InitialResponseSlot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InitialResponseSlot")
            .finish_non_exhaustive()
    }
}

impl From<InitialResponse> for InitialResponseSlot {
    fn from(response: InitialResponse) -> Self {
        Self(Arc::new(Mutex::new(Some(response))))
    }
}

impl InitialResponseSlot {
    /// Transfer the response to its consuming stream.
    #[must_use]
    pub fn take(&self) -> Option<InitialResponse> {
        self.0.lock().take()
    }
}

impl InitialResponse {
    /// Replay inspected bytes before the unread part of the body.
    pub fn prepend(&mut self, bytes: Bytes) {
        self.prefix.push_front(bytes);
    }
}

impl Drop for InitialResponse {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Stream for InitialResponse {
    type Item = Result<Bytes, NetError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(prefix) = this.prefix.pop_front() {
            return Poll::Ready(Some(Ok(prefix)));
        }
        this.body.poll_recv(cx)
    }
}
