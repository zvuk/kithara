use std::{
    io::Error as IoError,
    marker::PhantomData,
    sync::{
        Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use kithara_assets::{AssetWriter, RawWriteHandle, ReadSide, WriteSide};
use kithara_bufpool::HasPool;
use kithara_download::{OnCompleteFn, WriterFn};
use kithara_events::EventBus;
use kithara_net::NetError;
use kithara_platform::{CancelToken, sync::Arc};
use kithara_storage::ResourceStatus;
use kithara_test_utils::kithara;
use tracing::{debug, error, warn};

use crate::{
    DrmEvent, HlsEvent, HlsFailure, OtherFailure,
    segment::state::{
        Downloading, Failed, Loaded, Missing, SegmentPhase, SegmentSlotState, Unpublished,
    },
    signal::SizeSignal,
    variant::{HlsVariant, PlanRevision},
};

/// Whether the slot is unobtainable, rather than whether this download failed.
/// Reachability failures can answer later; exhausted stalled transfers must end blocking reads.
/// Cancellation belongs to an epoch rebuild, which owns re-dispatch instead of a terminal failure.
fn is_terminal_fetch_error(e: &NetError) -> bool {
    !matches!(e, NetError::Cancelled) && !e.can_answer_later()
}

/// Phantom-typed handle to a segment or init slot.
/// `S` is [`Downloading`], [`Loaded`], or [`Missing`]; per-phase fields live in `S::Data`.
/// Consume-self methods on phase-specific `impl` blocks prevent double settles or invalid [`apply_commit`](crate::variant::HlsVariant::apply_commit) calls.
pub(crate) struct FetchClaim<P, S>
where
    P: SegmentPhase<S>,
    S: HasPool<u8> + Send + Sync + 'static,
{
    data: P::Data,
    _schema: PhantomData<fn() -> S>,
}

/// Backing payload of a [`FetchClaim<Downloading>`](FetchClaim).
/// Shares the slot CAS cell, holds the `Weak` back-reference for size apply, and carries the `Drop` disarm flag.
pub(crate) struct DownloadClaim<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    slot: Arc<SegmentSlotState>,
    plan_revision: PlanRevision,
    planned: PlannedFetch,
    /// Peer-wake handle for `Drop` recovery.
    /// An unsettled dropped claim must wake the peer for requeued work after lenders are gone.
    signal: SizeSignal,
    variant: Weak<HlsVariant<S>>,
    settled: bool,
}

/// Backing payload of a [`FetchClaim<Loaded>`](FetchClaim): the committed slot
/// identity and resolved size consumed by [`HlsVariant::apply_commit`](crate::variant::HlsVariant::apply_commit).
pub(crate) struct LoadedProof {
    planned: PlannedFetch,
    final_len: u64,
}

impl<S> FetchClaim<Downloading, S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Build the owned in-flight handle after [`SegmentSlotState::try_claim`]
    /// wins the `Missing -> Downloading` CAS. `slot` shares the just-flipped
    /// CAS cell so a terminal transition can settle it; `variant` is the
    /// `Weak` back-reference for the post-commit size apply.
    pub(crate) const fn claim(
        planned: PlannedFetch,
        plan_revision: PlanRevision,
        variant: Weak<HlsVariant<S>>,
        slot: Arc<SegmentSlotState>,
        signal: SizeSignal,
    ) -> Self {
        Self {
            data: DownloadClaim {
                planned,
                plan_revision,
                variant,
                slot,
                signal,
                settled: false,
            },
            _schema: PhantomData,
        }
    }

    /// `Downloading -> Failed` terminal settle after the downloader exhausted retries.
    /// The slot parks permanently: `try_claim` skips it and waiting readers surface a terminal error.
    /// The typed `cause` names the refusal (HTTP status and `Retry-After`) when present.
    /// Unlike [`into_missing`](Self::into_missing), the slot does not return to the dispatch pool.
    pub(crate) fn into_failed(mut self, cause: Option<NetError>) -> FetchClaim<Failed, S> {
        self.data.slot.mark_failed(cause);
        self.data.settled = true;
        FetchClaim {
            data: (),
            _schema: PhantomData,
        }
    }

    /// `Downloading -> Loaded` with a post-commit size apply.
    /// `actual` is the on-disk `final_len` (success, cache hit, or race commit).
    /// `apply_commit` shrinks the layout *before* `mark_loaded` flips the slot, hiding stale estimates.
    pub(crate) fn into_loaded(mut self, actual: u64) -> FetchClaim<Loaded, S> {
        let loaded = FetchClaim {
            data: LoadedProof {
                planned: self.data.planned,
                final_len: actual,
            },
            _schema: PhantomData,
        };
        if let Some(v) = self.data.variant.upgrade() {
            v.apply_commit(&loaded);
        }
        self.data.settle_loaded();
        loaded
    }

    /// `Downloading -> Loaded` without a size apply - the resource
    /// committed by a racing writer but reported no `final_len`, so the
    /// existing layout estimate stands.
    pub(crate) fn into_loaded_no_apply(mut self) -> FetchClaim<Loaded, S> {
        self.data.settle_loaded();
        FetchClaim {
            data: LoadedProof {
                planned: self.data.planned,
                final_len: 0,
            },
            _schema: PhantomData,
        }
    }

    /// `Downloading -> Missing` recovery (recoverable failure / cancel
    /// before commit). The slot returns to the dispatch pool.
    pub(crate) fn into_missing(mut self) -> FetchClaim<Missing, S> {
        self.data.slot.mark_missing();
        self.data.settled = true;
        FetchClaim {
            data: (),
            _schema: PhantomData,
        }
    }

    pub(crate) fn into_unpublished(mut self) -> FetchClaim<Unpublished, S> {
        self.data.slot.mark_unpublished();
        if let PlannedFetch::Segment(segment) = self.data.planned
            && let Some(variant) = self.variant()
            && !variant.announces_live_media(segment)
        {
            self.data.slot.apply_publication(false);
        }
        self.data.settled = true;
        FetchClaim {
            data: (),
            _schema: PhantomData,
        }
    }

    /// Share the slot's CAS cell so the `on_slow` hook can flag the in-flight
    /// fetch slow without owning the claim. Cloned before the claim moves into
    /// the `FetchSlot`'s `on_complete`.
    pub(crate) fn slot_state(&self) -> Arc<SegmentSlotState> {
        Arc::clone(&self.data.slot)
    }

    pub(crate) fn variant(&self) -> Option<Arc<HlsVariant<S>>> {
        self.data.variant.upgrade()
    }

    delegate::delegate! {
        to self.data {
            #[field]
            pub(crate) const fn planned(&self) -> PlannedFetch;
            #[field]
            pub(crate) const fn plan_revision(&self) -> PlanRevision;
        }
    }
}

impl<S> FetchClaim<Loaded, S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    delegate::delegate! {
        to self.data {
            #[field]
            pub(crate) const fn final_len(&self) -> u64;
            #[field]
            pub(crate) const fn planned(&self) -> PlannedFetch;
        }
    }
}

/// The `Drop` safety net lives on the concrete payload because `Drop` cannot specialize `FetchClaim<Downloading>`.
/// Dropping an unsettled claim reverts the slot to `Missing`; transitions set `settled` first.
///
/// Reverting the slot alone loses the work because dispatch popped the plan entry.
/// Without re-queueing, the reader waits forever on the gap.
/// So the work returns to the plan and the peer wakes to take it.
impl<S> Drop for DownloadClaim<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Logs at debug rather than warn.
    /// Cancelled or superseded fetches drop claims on every seek and switch, firing thousands of times.
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        self.slot.mark_missing();
        let requeued = self.return_to_plan();
        kithara::probe_event!(segment_claim_released);
        debug!(
            target: "kithara_hls::settle",
            planned = ?self.planned,
            requeued,
            "Downloading claim dropped without settle — slot reverted to Missing"
        );
    }
}

impl<S> DownloadClaim<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Put the fetch back on the plan and wake the peer.
    /// Dispatch popped the plan entry, so a `Missing` slot alone describes unowned work.
    fn return_to_plan(&self) -> bool {
        let requeued = self
            .variant
            .upgrade()
            .is_some_and(|variant| variant.requeue_planned(self.planned, self.plan_revision));
        self.signal.wake_peer();
        requeued
    }

    /// Land the slot `Loaded`. An eviction that overtook this settle leaves it
    /// `Missing` instead, and the fetch is owed again just as a dropped
    /// claim's is.
    fn settle_loaded(&mut self) {
        self.settled = true;
        if self.slot.mark_loaded() {
            return;
        }
        let requeued = self.return_to_plan();
        debug!(
            target: "kithara_hls::settle",
            planned = ?self.planned,
            requeued,
            "resource evicted before its fetch settled; slot returned to Missing"
        );
    }
}

/// One unit of pending fetch work for the variant.
/// `Init` is the only non-segment entry; `rebuild` places it first so init fetches precede media.
/// The queue keeps plan order (`Init` first, segments ascending).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PlannedFetch {
    Init,
    Segment(u32),
}

/// Fetch ownership and epoch state settled back into one variant slot.
/// Its weak variant reference does not extend the variant lifetime.
pub(crate) struct FetchSlot<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Sole commit owner (non-`Clone`); consumed in `settle`.
    pub(crate) writer: AssetWriter<S>,
    pub(crate) cancel: CancelToken,
    pub(crate) bus: EventBus,
    pub(crate) handle: FetchClaim<Downloading, S>,
    /// Clone-able streaming-write handle for the fetch body closure.
    pub(crate) raw: RawWriteHandle,
    /// Unified reader-wake handle, fired through [`SizeSignal::fire`] on every terminal settle.
    /// Off-RT readers in `wait_range(_, None)` re-probe immediately.
    /// The RT audio worker re-ticks right after commit instead of waiting for its 10 ms poll.
    pub(crate) signal: SizeSignal,
}

impl<S> From<FetchSlot<S>> for OnCompleteFn
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn from(slot: FetchSlot<S>) -> Self {
        Box::new(move |bytes_written, _headers, err| slot.settle(bytes_written, err))
    }
}

impl<S> FetchSlot<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// On success, commits the resource.
    /// `bytes_written` feeds `final_len`, which [`ProcessedResource::commit`] needs to run post-write decryption (`None` skips it).
    /// After commit, read back `final_len` and shrink the variant layout.
    /// PKCS7 removes up to 16 bytes for DRM segments, so HEAD estimates are upper bounds.
    ///
    /// Consumes the slot (`OnCompleteFn` is `FnOnce`): the owned
    /// [`FetchClaim<Downloading>`](FetchClaim) handle is moved into exactly one
    /// terminal transition, so the slot state can never be double-driven.
    fn settle(self, bytes_written: u64, err: Option<&NetError>) {
        let signal = self.signal.clone();
        self.settle_inner(bytes_written, err);
        signal.fire();
        signal.wake_peer();
    }

    /// A cancelled fetch still owns its slot, since eviction never takes one from its claim, so it
    /// settles it. The work returns to the plan unstamped, since stamping would fail the next
    /// writer's first `write_at`.
    fn settle_cancelled(self, bytes_written: u64) {
        let Self { handle, writer, .. } = self;
        debug!(
            target: "kithara_hls::settle",
            planned = ?handle.planned(),
            bytes_written,
            "stale (cancelled)"
        );
        let planned = handle.planned();
        let plan_revision = handle.plan_revision();
        let variant = handle.variant();
        writer.abandon();
        handle.into_missing();
        if let Some(variant) = variant {
            let _ = variant.requeue_planned(planned, plan_revision);
        }
    }

    /// The segment is requeued onto the plan so a peer refetches it, unless the error is terminal.
    fn settle_failure(self, e: &NetError) {
        let Self {
            handle,
            writer,
            bus,
            ..
        } = self;
        debug!(target: "kithara_hls::settle", err = %e, "fail-path");
        if let PlannedFetch::Segment(segment) = handle.planned()
            && matches!(e, NetError::Status { status, .. } if status.get() == 404)
            && handle
                .variant()
                .is_some_and(|variant| variant.announces_live_media(segment))
        {
            debug!(target: "kithara_hls::settle", planned = ?handle.planned(), "live media waits for publication");
            writer.abandon();
            handle.into_unpublished();
            return;
        }
        writer.fail(e.to_string());
        if is_terminal_fetch_error(e) {
            error!(
                target: "kithara_hls::settle",
                err = %e,
                "terminal fetch failure — slot parked Failed, will not re-dispatch"
            );
            bus.publish(HlsEvent::Error {
                error: HlsFailure::Other(OtherFailure::net("segment fetch failed", e.clone())),
            });
            handle.into_failed(Some(e.clone()));
        } else {
            let planned = handle.planned();
            let plan_revision = handle.plan_revision();
            let variant = handle.variant();
            handle.into_missing();
            if let Some(variant) = variant {
                let _ = variant.requeue_planned(planned, plan_revision);
            }
        }
    }

    fn settle_inner(self, bytes_written: u64, err: Option<&NetError>) {
        if self.cancel.is_cancelled() {
            self.settle_cancelled(bytes_written);
            return;
        }
        match err {
            None => self.settle_success(bytes_written),
            Some(e) => self.settle_failure(e),
        }
    }

    /// Reads `final_len` back off the committed reader rather than trusting `bytes_written`, since
    /// PKCS7 unpadding shrinks DRM segments below their announced size.
    fn settle_success(self, bytes_written: u64) {
        let Self {
            handle,
            writer,
            bus,
            ..
        } = self;
        let planned = handle.planned();
        let variant = handle.variant();
        match writer.commit(Some(bytes_written)) {
            Ok(reader) => {
                debug!(target: "kithara_hls::settle", bytes_written, "success");
                let actual = match reader.status() {
                    ResourceStatus::Committed { final_len: Some(n) } => n,
                    _ => bytes_written,
                };
                handle.into_loaded(actual);
            }
            Err(e) => {
                warn!(
                    target: "kithara_hls::settle",
                    bytes_written,
                    err = %e,
                    "HLS resource commit failed"
                );
                if let Some((variant_idx, segment_index)) =
                    decrypt_failure_site(planned, variant.as_ref())
                {
                    bus.publish(DrmEvent::SegmentDecryptFailed {
                        segment_index,
                        variant: variant_idx,
                        detail: e.to_string(),
                    });
                }
                handle.into_missing();
            }
        }
    }

    pub(crate) fn writer(&self) -> WriterFn {
        let raw = self.raw.clone();
        let offset = Arc::new(AtomicU64::new(0));
        Box::new(move |chunk: &[u8]| {
            let pos = offset.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            let written = raw.write_at(pos, chunk).map_err(IoError::other);
            kithara::probe_event!(
                segment_body_written,
                offset = pos,
                bytes = chunk.len(),
                succeeded = written.is_ok()
            );
            written
        })
    }
}

fn decrypt_failure_site<S>(
    planned: PlannedFetch,
    variant: Option<&Arc<HlsVariant<S>>>,
) -> Option<(u32, u32)>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let PlannedFetch::Segment(segment_index) = planned else {
        return None;
    };
    let variant = variant?;
    if !variant.is_encrypted_segment(segment_index) {
        return None;
    }
    let variant_idx = variant.variant_index_u32()?;
    Some((variant_idx, segment_index))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use kithara_net::NetError;
    use kithara_test_utils::kithara;

    use super::is_terminal_fetch_error;

    fn status(code: u16) -> NetError {
        NetError::Status {
            status: NonZeroU16::new(code).expect("non-zero status"),
            url: None,
            body: None,
            retry_after_secs: None,
        }
    }

    /// Retryability determines whether a segment is obtainable later, not the outage shape.
    /// Dead transports and "not now" responses keep the slot; only permanent answers park it.
    #[kithara::test]
    #[case::transport_gone(NetError::Network("connection closed".to_string()), false)]
    // A body that stopped arriving ends here: the blocking read above this layer
    // has no other bound, which `audio_new_bounded_failure_when_first_segment_withheld`
    // pins.
    #[case::body_stopped_arriving(NetError::Timeout, true)]
    #[case::server_busy(status(503), false)]
    #[case::too_many_requests(status(429), false)]
    #[case::missing_segment(status(404), true)]
    #[case::undecodable_body(NetError::Decode("bad box".to_string()), true)]
    fn exhausted_budget_defers_to_its_cause(#[case] cause: NetError, #[case] terminal: bool) {
        let exhausted = NetError::RetryExhausted {
            max_retries: 3,
            source: Box::new(cause),
        };
        assert_eq!(is_terminal_fetch_error(&exhausted), terminal);
    }

    /// A cancel marks an epoch rebuild, which owns the re-dispatch.
    #[kithara::test]
    fn cancel_keeps_the_slot() {
        assert!(!is_terminal_fetch_error(&NetError::Cancelled));
    }
}
