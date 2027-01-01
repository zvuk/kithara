use std::{
    pin::Pin,
    task::{Context, Poll},
};

use futures::Stream;
use kithara_download::{FetchCmd, InitialResponse, OnCompleteFn, WriterFn, reject_html_response};
use kithara_net::NetError;
use kithara_platform::CancelToken;

use super::response::requires_eof;

/// The ordinary file fetch sinks consuming an already-open response.
pub(super) struct InitialFetch {
    cancel: CancelToken,
    response: InitialResponse,
    complete: Option<OnCompleteFn>,
    error: Option<NetError>,
    until_eof: bool,
    writer: WriterFn,
    written: u64,
}

impl InitialFetch {
    pub(super) fn new(response: InitialResponse, mut cmd: FetchCmd, replay: bool) -> Self {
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
            until_eof: replay || requires_eof(&response.headers),
            response,
            written: 0,
            error,
        }
    }

    /// Poll up to 16 chunks. A full rewrite must reach EOF even past the watermark.
    pub(super) fn poll(
        &mut self,
        cx: &mut Context<'_>,
        watermark: u64,
        total: Option<u64>,
    ) -> Poll<()> {
        if self.cancel.is_cancelled() {
            self.error = Some(NetError::Cancelled);
        }
        if self.error.is_some() {
            return self.finish();
        }
        for _ in 0..16 {
            let available = if self.until_eof && total.is_some() {
                u64::MAX
            } else if total == Some(self.written) {
                return self.finish();
            } else {
                watermark.saturating_sub(self.written)
            };
            if available == 0 {
                return Poll::Pending;
            }
            match Pin::new(&mut self.response).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return self.finish(),
                Poll::Ready(Some(Err(error))) => {
                    self.error = Some(error);
                    return self.finish();
                }
                Poll::Ready(Some(Ok(bytes))) => {
                    let count = bytes
                        .len()
                        .min(usize::try_from(available).unwrap_or(usize::MAX));
                    if let Err(error) = (self.writer)(&bytes[..count]) {
                        self.error = Some(NetError::Decode(error.to_string()));
                        return self.finish();
                    }
                    self.written += count as u64;
                    if count < bytes.len() {
                        self.response.prepend(bytes.slice(count..));
                        if total == Some(self.written) {
                            continue;
                        }
                        return Poll::Pending;
                    }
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
