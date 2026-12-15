use std::{
    pin::Pin,
    task::{Context, Poll},
};

use futures::Stream;
use kithara_download::{FetchCmd, InitialResponse, OnCompleteFn, WriterFn, reject_html_response};
use kithara_net::NetError;
use kithara_platform::CancelToken;

/// The ordinary file fetch sinks consuming an already-open response.
pub(super) struct InitialFetch {
    cancel: CancelToken,
    response: InitialResponse,
    complete: Option<OnCompleteFn>,
    error: Option<NetError>,
    writer: WriterFn,
    written: u64,
}

impl InitialFetch {
    pub(super) fn new(response: InitialResponse, mut cmd: FetchCmd) -> Self {
        let error = reject_html_response(&response.headers).err();
        if error.is_none()
            && let Some(callback) = cmd.take_on_response()
        {
            callback(&response.headers);
        }
        Self {
            cancel: cmd
                .cancel()
                .expect("file fetch owns a cancel token")
                .clone(),
            writer: cmd.take_writer().expect("file fetch owns a writer"),
            complete: cmd.take_on_complete(),
            response,
            written: 0,
            error,
        }
    }

    pub(super) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if self.cancel.is_cancelled() {
            self.error = Some(NetError::Cancelled);
        }
        if self.error.is_some() {
            return self.finish();
        }
        // Bound each pass so another peer can run even with a hot body channel.
        for _ in 0..16 {
            match Pin::new(&mut self.response).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return self.finish(),
                Poll::Ready(Some(Err(error))) => {
                    self.error = Some(error);
                    return self.finish();
                }
                Poll::Ready(Some(Ok(bytes))) => {
                    if let Err(error) = (self.writer)(&bytes) {
                        self.error = Some(NetError::Decode(error.to_string()));
                        return self.finish();
                    }
                    self.written += bytes.len() as u64;
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    fn finish(&mut self) -> Poll<()> {
        if let Some(callback) = self.complete.take() {
            callback(
                self.written,
                Some(&self.response.headers),
                self.error.as_ref(),
            );
        }
        Poll::Ready(())
    }
}

impl Drop for InitialFetch {
    fn drop(&mut self) {
        if let Some(callback) = self.complete.take() {
            callback(
                self.written,
                Some(&self.response.headers),
                Some(&NetError::Cancelled),
            );
        }
    }
}
