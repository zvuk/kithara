use futures::StreamExt;
use kithara_abr::{AbrController, AbrPeerId, BandwidthSource};
use kithara_events::EventBus;
use kithara_net::{NetError, Retryability};
use kithara_platform::{
    CancelToken,
    sync::Arc,
    time::{Duration, WallInstant},
};
use kithara_test_utils::kithara;

use crate::{
    BodyStream, CancelReason, DownloaderEvent, RequestId,
    cmd::{FetchCmd, OnCompleteFn, OnResponseFn, WriterFn},
    io::IoWorker,
    peer::ResponseTarget,
    response::FetchResponse,
};

pub(crate) fn publish_cancelled(
    bus: Option<&EventBus>,
    request_id: RequestId,
    reason: CancelReason,
    bytes_transferred: u64,
) {
    if let Some(bus) = bus {
        bus.publish(DownloaderEvent::RequestCancelled {
            request_id,
            reason,
            bytes_transferred,
        });
    }
}

/// Compute pre-rounded bandwidth in bps. Guards against zero duration
/// (cache hits / instant responses) so subscribers don't repeat the
/// math or hit a div-by-zero.
fn bandwidth_bps(bytes: u64, duration: Duration) -> u64 {
    /// Bits per byte × milliseconds-per-second-power-of-ten conversion
    /// for the bps formula `bytes * 8 * 1000 / duration_ms`.
    const BITS_TIMES_MS_PER_SEC: u64 = 8_000;
    let ms = u64::try_from(duration.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    bytes.saturating_mul(BITS_TIMES_MS_PER_SEC) / ms
}

#[derive(Clone, Copy)]
pub(crate) struct Cancellation<'a> {
    pub(crate) downloader: &'a CancelToken,
    pub(crate) peer: &'a CancelToken,
    pub(crate) epoch: Option<&'a CancelToken>,
}

impl Cancellation<'_> {
    /// Determine why a fetch was cancelled.
    ///
    /// Order of checks reflects priority: peer-cancel implies the whole
    /// peer is going away; epoch-cancel is a per-fetch invalidation;
    /// downloader-shutdown is the global stop. `BeforeStart` catches the
    /// race where the cancel token was set before any fetch task ran.
    pub(crate) fn reason(self) -> CancelReason {
        if self.peer.is_cancelled() {
            CancelReason::PeerCancel
        } else if self.epoch.is_some_and(CancelToken::is_cancelled) {
            CancelReason::EpochCancel
        } else if self.downloader.is_cancelled() {
            CancelReason::DownloaderShutdown
        } else {
            CancelReason::BeforeStart
        }
    }
}

/// All the per-fetch context `deliver` needs: identity (request id, peer id,
/// abr controller), the fetch start (`started`), the body sinks (writer +
/// completion callback), the `bus` for telemetry, and the three nested cancel
/// tokens (peer, epoch, downloader) used to classify cancellation reasons.
pub(crate) struct DeliveryContext<'a> {
    pub(crate) io: IoWorker,
    pub(crate) cancellation: Cancellation<'a>,
    pub(crate) peer_id: AbrPeerId,
    pub(crate) abr: Arc<AbrController>,
    pub(crate) started: WallInstant,
    pub(crate) bus: Option<EventBus>,
    pub(crate) on_complete_cb: Option<OnCompleteFn>,
    pub(crate) on_response_cb: Option<OnResponseFn>,
    pub(crate) writer: Option<WriterFn>,
    pub(crate) target: ResponseTarget,
    pub(crate) result: Result<FetchResponse, NetError>,
}

/// Route a fetch result to its target and publish the matching
/// `DownloaderEvent` on `bus` (if any).
///
/// Collects the body on the downloader's possibly-separate worker so only `Send` bytes cross back
/// to the caller; the raw HTTP body stream is `!Send` on wasm.
/// Returns the streaming completion for the caller to run after the network deadline is disarmed.
#[kithara::probe(request_id)]
pub(crate) async fn deliver(
    request_id: RequestId,
    ctx: DeliveryContext<'_>,
) -> Option<impl FnOnce() + Send + use<>> {
    let DeliveryContext {
        target,
        result,
        writer,
        on_complete_cb,
        on_response_cb,
        abr,
        peer_id,
        started,
        bus,
        cancellation,
        io,
    } = ctx;
    let (bytes, headers, error) = match target {
        ResponseTarget::Channel(tx) => {
            let collected = match result {
                Ok(resp) => {
                    let headers = resp.headers.clone();
                    resp.body.collect().await.map(|bytes| (headers, bytes))
                }
                Err(e) => Err(e),
            };
            tx.send(collected).ok();
            return None;
        }
        ResponseTarget::Streaming => match (result, writer) {
            (Ok(resp), Some(writer)) => {
                let headers = resp.headers.clone();
                let response_headers = headers.clone();
                let writer = io
                    .submit(move || {
                        if let Some(cb) = on_response_cb {
                            cb(&response_headers);
                        }
                        writer
                    })
                    .await;
                let write_result = match writer {
                    Ok(writer) => write_body(resp.body, writer, &io).await,
                    Err(error) => Err(NetError::Decode(error.to_string())),
                };
                let elapsed = started.elapsed();
                match write_result {
                    Ok(total) => {
                        kithara::probe_event!(
                            finish_request,
                            request_id,
                            bytes_transferred = total,
                            duration = elapsed
                        );
                        if total > 0 {
                            abr.record_bandwidth(peer_id, total, elapsed, BandwidthSource::Network);
                        }
                        if let Some(bus) = bus.as_ref() {
                            bus.publish(DownloaderEvent::RequestCompleted {
                                request_id,
                                bytes_transferred: total,
                                duration: elapsed,
                                bandwidth_bps: bandwidth_bps(total, elapsed),
                            });
                        }
                        (total, Some(headers), None)
                    }
                    Err(error) => {
                        publish_failure_or_cancel(bus.as_ref(), request_id, &error, cancellation);
                        (0, Some(headers), Some(error))
                    }
                }
            }
            (Ok(resp), None) => (0, Some(resp.headers), None),
            (Err(error), _) => {
                publish_failure_or_cancel(bus.as_ref(), request_id, &error, cancellation);
                (0, None, Some(error))
            }
        },
    };
    on_complete_cb.map(move |cb| move || cb(bytes, headers.as_ref(), error.as_ref()))
}

async fn write_body(
    mut body: BodyStream,
    mut writer: WriterFn,
    io: &IoWorker,
) -> Result<u64, NetError> {
    let mut total = 0;
    let result = loop {
        let Some(chunk) = body.next().await else {
            break Ok(total);
        };
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => break Err(error),
        };
        let length = chunk.len() as u64;
        let (next_writer, written) = io
            .submit(move || {
                let written = writer(&chunk);
                (writer, written)
            })
            .await
            .map_err(|error| NetError::Decode(error.to_string()))?;
        writer = next_writer;
        if let Err(error) = written {
            break Err(NetError::Decode(error.to_string()));
        }
        total += length;
    };
    io.submit(move || drop(writer))
        .await
        .map_err(|error| NetError::Decode(error.to_string()))?;
    result
}

/// Publish `RequestFailed` (network error) or `RequestCancelled`
/// (cancel token fired) depending on the error variant.
fn publish_failure_or_cancel(
    bus: Option<&EventBus>,
    request_id: RequestId,
    err: &NetError,
    cancellation: Cancellation<'_>,
) {
    if matches!(err, NetError::Cancelled) {
        let reason = cancellation.reason();
        let bytes_transferred = 0_u64;
        kithara::probe_event!(
            abort_request,
            request_id,
            reason,
            bytes_transferred,
            was_in_flight = true
        );
        publish_cancelled(bus, request_id, reason, bytes_transferred);
    } else {
        let retryable = err.retryability() == Retryability::Transient;
        kithara::probe_event!(fail_request, request_id, retryable);
        if let Some(bus) = bus {
            bus.publish(DownloaderEvent::RequestFailed {
                request_id,
                retryable,
                error: err.clone(),
            });
        }
    }
}

/// Route a cancellation to its target. Does NOT publish events — use
/// [`crate::batch::deliver_cancelled_with_event`] for that.
///
/// The oneshot is the channel path's completion signal, matching `deliver`,
/// which never calls `on_complete` for a `Channel` target. Only the streaming
/// path owns a claim through its callback.
pub(crate) fn deliver_cancelled(target: ResponseTarget, mut cmd: FetchCmd) {
    let err = NetError::Cancelled;
    match target {
        ResponseTarget::Channel(tx) => {
            tx.send(Err(err)).ok();
        }
        ResponseTarget::Streaming => {
            if let Some(cb) = cmd.take_on_complete() {
                cb(0, None, Some(&err));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bytes::Bytes;
    use futures::StreamExt;
    use kithara_platform::{
        CancelToken,
        sync::{Arc, Mutex},
        time::Duration,
        tokio::{sync::oneshot, task},
    };
    use kithara_test_utils::kithara;

    use super::{BodyStream, IoWorker, WriterFn, write_body};

    #[kithara::test(tokio, native, flash(false), timeout(Duration::from_secs(5)))]
    async fn body_writes_preserve_order_and_backpressure() {
        let polled = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&polled);
        let chunks = futures::stream::iter([
            Ok(Bytes::from_static(b"first")),
            Ok(Bytes::from_static(b"second")),
        ])
        .inspect(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
        });
        let chunks =
            kithara_net::ByteStream::new(kithara_net::Headers::default(), Box::pin(chunks));
        let body = BodyStream::wrap_http(chunks, CancelToken::never().into(), None);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let observed_writes = Arc::clone(&writes);
        let (entered, started) = oneshot::channel();
        let mut entered = Some(entered);
        let (release, released) = std::sync::mpsc::channel();
        let writer: WriterFn = Box::new(move |chunk| {
            writes.lock().push(chunk.to_vec());
            if let Some(entered) = entered.take() {
                let _ = entered.send(());
                released.recv().map_err(std::io::Error::other)?;
            }
            Ok(())
        });
        let io = IoWorker::default();
        let transfer = task::spawn(async move { write_body(body, writer, &io).await });
        started.await.expect("first write started");
        assert_eq!(
            polled.load(Ordering::SeqCst),
            1,
            "the body polled past an unfinished write"
        );
        release.send(()).expect("release first write");
        assert_eq!(
            transfer.await.expect("transfer task").expect("body writes"),
            11
        );
        assert_eq!(
            *observed_writes.lock(),
            vec![b"first".to_vec(), b"second".to_vec()]
        );
    }
}
