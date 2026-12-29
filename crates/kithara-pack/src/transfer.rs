use std::{
    io::Error as IoError,
    task::{Context, Poll},
};

use futures::channel::oneshot;
use kithara_abr::Abr;
use kithara_assets::WriterEpoch;
use kithara_bufpool::HasPool;
use kithara_download::{Downloader, FetchCmd, Peer, RedactedNetError};
use kithara_net::NetError;
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex},
};
use url::Url;

use crate::{Decoder, Directory, Error, LoadError, PackPin};

pub(crate) struct Stage<S> {
    decoder: Decoder,
    writer: Option<WriterEpoch<S>>,
    offset: u64,
}

impl<S: HasPool<u8> + Send + Sync + 'static> Stage<S> {
    pub(crate) const fn new(decoder: Decoder, writer: Option<WriterEpoch<S>>) -> Self {
        Self {
            decoder,
            writer,
            offset: 0,
        }
    }

    pub(crate) async fn fetch(
        self,
        downloader: &Downloader,
        url: Url,
        pin: PackPin,
        cancel: CancelToken,
    ) -> Result<Directory, LoadError> {
        let (done, completion) = oneshot::channel();
        let (verified, mut result) = oneshot::channel();
        let mut pending = Some((Box::new(self), verified));
        let command = FetchCmd::get(url)
            .max_bytes(pin.byte_length)
            .cancel(cancel.clone())
            .writer(Box::new(move |bytes| {
                if bytes.is_empty() {
                    return Ok(());
                }
                let Some((mut stage, sender)) = pending.take() else {
                    return Err(IoError::other("excess pack data"));
                };
                match stage.push(bytes) {
                    Ok(()) if stage.offset < pin.byte_length => {
                        pending = Some((stage, sender));
                        Ok(())
                    }
                    Ok(()) => {
                        sender.send((*stage).finish()).ok();
                        Ok(())
                    }
                    Err(error) => {
                        sender.send(Err(error)).ok();
                        Err(IoError::other("pack write failed"))
                    }
                }
            }))
            .on_complete(Box::new(move |_, _, error| {
                done.send(error.map(shared_error)).ok();
            }))
            .build();
        let peer = PackPeer {
            cancel,
            command: Mutex::new(Some(command)),
        };
        let _handle = downloader.register(Arc::new(peer), None);
        let network = completion.await.map_err(|_| LoadError::Cancelled)?;
        let directory = result.try_recv().ok().flatten().transpose()?;
        match network {
            Some(NetError::Cancelled) => Err(LoadError::Cancelled),
            Some(error) => Err(error.into()),
            None => directory.ok_or_else(|| Error::Integrity.into()),
        }
    }

    pub(crate) fn finish(self) -> Result<Directory, LoadError> {
        if self.writer.is_none() {
            return Ok(self.decoder.finish_cached()?);
        }
        Ok(self.decoder.finish()?)
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<(), LoadError> {
        let Some(writer) = &self.writer else {
            return Ok(self.decoder.cached_chunk(bytes)?);
        };
        let mut input = bytes;
        while self.decoder.next(&mut input)?.is_some() {}
        writer
            .write_at(self.offset, bytes, None)
            .current()
            .ok_or(LoadError::Cancelled)??;
        self.offset += bytes.len() as u64;
        Ok(())
    }
}

/// A follower can use another signed URL in the same security namespace.
fn shared_error(error: &NetError) -> NetError {
    match error {
        NetError::Status {
            status,
            retry_after_secs,
            ..
        } => NetError::Status {
            status: *status,
            retry_after_secs: *retry_after_secs,
            url: None,
            body: None,
        },
        NetError::RetryExhausted {
            max_retries,
            source,
        } => NetError::RetryExhausted {
            max_retries: *max_retries,
            source: Box::new(shared_error(source)),
        },
        NetError::TooLarge { .. }
        | NetError::Cancelled
        | NetError::Timeout
        | NetError::NoTransport => error.clone(),
        NetError::Refused(_) => NetError::Refused(String::new()),
        NetError::Protocol(_) => NetError::Protocol(String::new()),
        NetError::Decode(_) => NetError::Decode(String::new()),
        NetError::InvalidContentType(_) => NetError::InvalidContentType(String::new()),
        _ => NetError::Network(RedactedNetError::new(error).to_string()),
    }
}

struct PackPeer {
    cancel: CancelToken,
    command: Mutex<Option<FetchCmd>>,
}

impl Abr for PackPeer {
    fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }
}

impl Peer for PackPeer {
    fn poll_next(&self, _: &mut Context<'_>, budget: usize) -> Poll<Option<Vec<FetchCmd>>> {
        if budget == 0 {
            return Poll::Pending;
        }
        let command = self.command.lock().take();
        Poll::Ready(command.map(|cmd| vec![cmd]))
    }
}

#[cfg(test)]
mod tests {
    use std::mem::discriminant;

    use kithara_net::NetError;
    use kithara_test_utils::kithara;

    use super::shared_error;

    #[kithara::test]
    fn shared_failures_keep_their_kind_without_private_details() {
        for error in [
            NetError::Refused("private".into()),
            NetError::Protocol("private".into()),
            NetError::Decode("private".into()),
            NetError::InvalidContentType("private".into()),
            NetError::Network("private".into()),
        ] {
            let shared = shared_error(&error);
            assert_eq!(discriminant(&shared), discriminant(&error));
            assert_eq!(shared.retryability(), error.retryability());
            assert!(!format!("{shared:?}").contains("private"));
            let exhausted = NetError::RetryExhausted {
                max_retries: 1,
                source: Box::new(error),
            };
            let nested = shared_error(&exhausted);
            assert_eq!(discriminant(nested.cause()), discriminant(&shared));
            assert!(!format!("{nested:?}").contains("private"));
        }
    }
}
