use std::sync::atomic::Ordering;

use kithara_events::EventBus;
use kithara_platform::{
    CancelToken, LaneTask, SerialLane,
    sync::Arc,
    time::{Duration, Instant, WallInstant},
    tokio,
    tokio::task,
};
use kithara_test_utils::kithara;

use super::{
    downloader::DownloaderInner,
    peer::{InternalCmd, ResponseTarget, SlotEntry},
    request::{
        Cancellation, DeliveryContext, RequestContext, deliver, deliver_cancelled,
        publish_cancelled,
    },
};
use crate::{DownloaderEvent, RequestId, RequestPriority};

/// Collects slot entries and executes them via fire-and-forget spawn.
pub(super) struct BatchGroup {
    entries: Vec<SlotEntry>,
}

pub(super) struct BatchResult {
    pub(super) pending: Vec<SlotEntry>,
    pub(super) dispatched: usize,
}

#[derive(Default)]
pub(super) struct CancelledBatch(Vec<SlotEntry>);

impl CancelledBatch {
    pub(super) const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn push(&mut self, entry: SlotEntry) {
        if matches!(&entry.cmd.response, ResponseTarget::Streaming) {
            self.0.push(entry);
        } else {
            deliver_cancelled_with_event(entry.cmd, &entry.peer_cancel);
        }
    }

    pub(super) fn spawn(self, lane: &SerialLane) -> Option<LaneTask<()>> {
        (!self.is_empty()).then(|| {
            lane.spawn(move || {
                for SlotEntry { cmd, peer_cancel } in self.0 {
                    deliver_cancelled_with_event(cmd, &peer_cancel);
                }
            })
        })
    }
}

impl FromIterator<SlotEntry> for BatchGroup {
    fn from_iter<I: IntoIterator<Item = SlotEntry>>(entries: I) -> Self {
        Self {
            entries: entries.into_iter().collect(),
        }
    }
}

impl BatchGroup {
    pub(super) const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Spawn the live FIFO prefix admitted by capacity, requeue its tail and cancel dead entries.
    /// Returns actual spawns as watchdog progress, allowing newly urgent work ahead of the demand tail.
    /// Probe metrics use `name = expr` so builds without `usdt` never evaluate those expressions.
    #[kithara::flash(true)]
    #[kithara::probe(
        batch_size = self.entries.len(),
        first_request_id = self
            .entries
            .first()
            .map_or(0, |entry| entry.cmd.request_id.get())
    )]
    pub(super) fn process(
        self,
        inner: &DownloaderInner,
        cancelled: &mut CancelledBatch,
    ) -> BatchResult {
        let max = inner.config.max_concurrent;
        let inflight = inner.inflight.load(Ordering::Relaxed);
        let capacity = max.saturating_sub(inflight);
        // Reserve slots for High-priority (demand / seek) fetches so Low
        // prefetches cannot starve them. The reserve bounds total Low
        // occupancy across all process() calls (tracked by inflight_low),
        // not just this batch. Clamped so max_concurrent = 1 never deadlocks.
        let reserve = inner.config.urgent_slot_reserve.min(max.saturating_sub(1));
        let low_room = max
            .saturating_sub(reserve)
            .saturating_sub(inner.inflight_low.load(Ordering::Relaxed));
        let low_capacity = capacity.min(low_room);
        let mut dispatched = 0;
        let mut low_dispatched = 0;
        let mut pending: Vec<SlotEntry> = Vec::new();
        for entry in self.entries {
            if entry.cmd.cancel.is_cancelled() {
                cancelled.push(entry);
                continue;
            }
            let high = matches!(entry.cmd.effective_priority(), RequestPriority::High);
            let allowed = if high {
                dispatched < capacity
            } else {
                dispatched < capacity && low_dispatched < low_capacity
            };
            if allowed {
                spawn_fetch(inner, entry.cmd, entry.peer_cancel);
                dispatched += 1;
                if !high {
                    low_dispatched += 1;
                }
            } else {
                pending.push(entry);
            }
        }
        BatchResult {
            pending,
            dispatched,
        }
    }
}

/// Spawn an HTTP fetch task for one command.
fn spawn_fetch(inner: &DownloaderInner, internal: InternalCmd, peer_cancel: CancelToken) {
    let client = inner.config.client.clone();
    let soft_timeout = inner.config.soft_timeout;
    let inflight = inner.inflight.clone();
    let inflight_low = inner.inflight_low.clone();
    let is_low = !matches!(internal.effective_priority(), RequestPriority::High);
    let lane = inner.lane.clone();
    let fetch_waker = inner.fetch_waker.clone();
    let abr = Arc::clone(&inner.abr);
    let downloader_cancel = inner.cancel.clone();
    let peer_id = internal.peer_id;
    let request_id = internal.request_id;
    let wait_in_queue = Instant::now().saturating_duration_since(internal.enqueued_at);
    let started = WallInstant::now();
    let mut cmd = internal.cmd;
    let writer = cmd.take_writer();
    let on_complete_cb = cmd.take_on_complete();
    let on_response_cb = cmd.on_response.take();
    let on_slow_cb = cmd.on_slow.take();
    let bus = internal.bus;
    let cancel = internal.cancel.clone();
    let epoch_cancel = cmd.cancel.clone();

    kithara::probe_event!(start_request, request_id, wait_in_queue);
    inflight.fetch_add(1, Ordering::Relaxed);
    if is_low {
        inflight_low.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(bus) = bus.as_ref() {
        bus.publish(DownloaderEvent::RequestStarted {
            request_id,
            wait_in_queue,
        });
    }

    task::spawn(async move {
        let slow_bus = bus.clone();
        let fetch = async move {
            let result = RequestContext::new(&client, &cancel, request_id, bus.as_ref())
                .establish(cmd)
                .await;
            deliver(
                request_id,
                DeliveryContext {
                    result,
                    writer,
                    on_complete_cb,
                    on_response_cb,
                    abr,
                    peer_id,
                    started,
                    bus,
                    target: internal.response,
                    cancellation: Cancellation {
                        peer: &peer_cancel,
                        epoch: epoch_cancel.as_ref(),
                        downloader: &downloader_cancel,
                    },
                },
            )
            .await
        };
        let complete = with_soft_timeout(
            fetch,
            soft_timeout,
            slow_bus.as_ref(),
            request_id,
            on_slow_cb,
        )
        .await;
        if let Some(complete) = complete
            && let Err(error) = lane.spawn(complete).await
        {
            tracing::error!(?request_id, %error, "streaming completion failed");
        }
        inflight.fetch_sub(1, Ordering::Relaxed);
        if is_low {
            inflight_low.fetch_sub(1, Ordering::Relaxed);
        }
        fetch_waker.wake();
    });
}

/// Race `fut` against a `soft_timeout` timer. When the timer wins, publish
/// [`DownloaderEvent::LoadSlow`] on `bus` (if any) and keep waiting for
/// `fut` to complete. Does not abort the underlying request.
#[kithara::probe(request_id)]
async fn with_soft_timeout<F, T>(
    fut: F,
    soft: Duration,
    bus: Option<&EventBus>,
    request_id: RequestId,
    on_slow: Option<crate::cmd::OnSlowFn>,
) -> T
where
    F: Future<Output = T>,
{
    tokio::pin!(fut);
    let started = Instant::now();
    tokio::select! {
        r = &mut fut => r,
        () = kithara_platform::time::sleep(soft) => {
            if let Some(bus) = bus {
                bus.publish(DownloaderEvent::LoadSlow {
                    request_id,
                    elapsed: started.elapsed(),
                });
            }
            if let Some(on_slow) = on_slow {
                on_slow();
            }
            fut.await
        }
    }
}

/// Cancel an [`InternalCmd`] before it ever spawned a task. Publishes
/// `RequestCancelled { reason: BeforeStart }` (or whichever token is
/// already cancelled — the classifier takes care of that) on the
/// command's bus.
///
/// Streaming commands reach this only from the blocking pool.
fn deliver_cancelled_with_event(internal: InternalCmd, peer_cancel: &CancelToken) {
    let request_id = internal.request_id;
    let bus = internal.bus.clone();
    let epoch_cancel = internal.cmd.cancel.clone();
    let placeholder_inner = CancelToken::never();
    let reason = Cancellation {
        peer: peer_cancel,
        epoch: epoch_cancel.as_ref(),
        downloader: &placeholder_inner,
    }
    .reason();
    kithara::probe_event!(
        abort_request,
        request_id,
        reason,
        bytes_transferred = 0_u64,
        was_in_flight = false
    );
    deliver_cancelled(internal.response, internal.cmd);
    publish_cancelled(bus.as_ref(), request_id, reason, 0);
}
