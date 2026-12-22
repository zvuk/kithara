use std::collections::BTreeMap;

use kithara_assets::AssetsError;
use kithara_bufpool::HasPool;
use kithara_download::{FetchCmd, RequestPriority};
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex},
};
use kithara_storage::StorageError;
use kithara_test_utils::kithara;
use tracing::{debug, warn};

use crate::{
    consts,
    segment::{Downloading, FetchClaim, PlannedFetch, Segment},
    variant::{HlsVariant, PlanCtx, PlanRevision},
};

/// The cancellation scopes one dispatch rides. `metadata` survives seek rearming;
/// `fetch` covers owed work; `lookahead` registers individual children for
/// prefetches past it, so transitions retire them against the current debt.
pub(crate) struct DispatchTokens<'a> {
    pub(crate) metadata: CancelToken,
    pub(crate) fetch: CancelToken,
    pub(crate) lookahead: &'a Mutex<BTreeMap<u32, CancelToken>>,
}

type DispatchClaim<S> = (
    PlannedFetch,
    PlanRevision,
    Option<FetchClaim<Downloading, S>>,
);

/// What a dispatch-side get failure does to the slot.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum AcquireSettle {
    /// Back onto the plan, so `dispatch_from` tries this segment again.
    Requeue,
    /// Terminal, which is what surfaces `SegmentUnavailable` to the reader.
    Fail,
}

/// Settle an acquisition error after `failures` tries, including this one.
/// A live tmp claimant owns release, so `TmpClaimed` requeues without spending the budget.
/// Other errors spend [`crate::HlsConfig::acquire_attempt_budget`] then fail; endless requeues
/// would leave a planned slot permanently `WaitingDemand` without a visible terminal error.
const fn settle_for(err: &AssetsError, failures: u8, budget: u8) -> AcquireSettle {
    if matches!(err, AssetsError::Storage(StorageError::TmpClaimed(_))) {
        return AcquireSettle::Requeue;
    }
    if failures < budget {
        AcquireSettle::Requeue
    } else {
        AcquireSettle::Fail
    }
}

struct PrefetchWindow {
    byte_cap: Option<u64>,
    construction_end: Option<PlannedFetch>,
    segment_cap: Option<u32>,
    byte_window: u64,
}

impl PrefetchWindow {
    fn new<S>(
        variant: &HlsVariant<S>,
        ctx: &PlanCtx<S>,
        construction_end: Option<PlannedFetch>,
        prefetch_base: u64,
    ) -> Self
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let byte_window = ctx
            .config
            .look_ahead_bytes
            .unwrap_or(consts::DEFAULT_LOOK_AHEAD_BYTES);
        let byte_cap = construction_end
            .is_none()
            .then(|| prefetch_base.saturating_add(byte_window));
        let segment_cap = construction_end
            .is_none()
            .then(|| variant.prefetch_segment_cap(ctx, prefetch_base))
            .flatten();
        Self {
            byte_cap,
            construction_end,
            segment_cap,
            byte_window,
        }
    }

    fn pop_next<S>(
        &self,
        variant: &Arc<HlsVariant<S>>,
        ctx: &PlanCtx<S>,
    ) -> Result<DispatchClaim<S>, Option<u64>>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let catalogue = variant.segments();
        let claim = |planned, revision| {
            let entry = match planned {
                PlannedFetch::Init => variant.init(),
                PlannedFetch::Segment(index) => {
                    catalogue.segment(index as usize).map(AsRef::as_ref)
                }
            }?;
            entry.state().try_claim(
                planned,
                revision,
                Arc::downgrade(variant),
                ctx.signal.clone(),
            )
        };
        let mut queue = variant.flow.queue.lock();
        match queue.front().copied() {
            None => Err(None),
            Some(PlannedFetch::Init) => queue.pop_front_with(claim).ok_or(None),
            Some(PlannedFetch::Segment(seg_idx)) => {
                if self
                    .construction_end
                    .is_some_and(|end| PlannedFetch::Segment(seg_idx) > end)
                {
                    return Err(None);
                }
                if let Some(cap) = self.byte_cap
                    && let Some(seg_off) = variant
                        .descriptor(seg_idx as usize)
                        .map(|descriptor| descriptor.byte_range.start)
                    && seg_off > cap
                {
                    return Err(Some(seg_off.saturating_sub(self.byte_window)));
                }
                if let Some(cap) = self.segment_cap
                    && seg_idx > cap
                {
                    return Err(variant.segment_window_entry_byte(ctx, seg_idx));
                }
                queue.pop_front_with(claim).ok_or(None)
            }
        }
    }
}

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn build_fetch_cmd(
        self: &Arc<Self>,
        ctx: &PlanCtx<S>,
        entry: &Segment,
        handle: FetchClaim<Downloading, S>,
        cancel: CancelToken,
    ) -> Option<FetchCmd> {
        let resource_handle = entry.resource(&self.resources.scope);
        let acquired = resource_handle.acquire(entry.content());
        kithara::probe_event!(segment_resource_acquired, acquired = acquired.is_ok());
        let resource = match acquired {
            Ok(r) => {
                entry.state().clear_acquire_failures();
                r
            }
            Err(err) => {
                self.settle_unacquirable(ctx, entry, handle, &err);
                return None;
            }
        };
        self.build_cmd(
            resource_handle.url().clone(),
            resource,
            handle,
            ctx.signal.clone(),
            &ctx.lane,
            cancel,
        )
    }

    #[kithara::probe(
        variant = self.variant as u64,
        budget = budget as u64,
        queue_len = self.flow.queue.lock().len() as u64,
        queue_head = self.flow.queue.lock().front().map_or(u64::MAX, |f| match f {
            PlannedFetch::Init => u64::MAX - 1,
            PlannedFetch::Segment(idx) => u64::from(*idx),
        }),
        cap = construction_end.map_or(u64::MAX, |end| match end {
            PlannedFetch::Init => u64::MAX - 1,
            PlannedFetch::Segment(index) => u64::from(index),
        })
    )]
    /// Emits prioritized fetches within construction and look-ahead bounds.
    ///
    /// Owed fetches ride `tokens.fetch`.
    /// Prefetches past the owed window ride `tokens.lookahead`, so transitions retire them without hurting playback.
    /// (The owed window holds the playing segment and next; init prefix counts as segment 0.)
    ///
    /// Construction bounds are hard debt: look-ahead caps step aside until the build finishes.
    /// Popped entries already requeued by a dropped claim are never double-planned.
    #[kithara::hang_watchdog]
    pub(crate) fn dispatch_from(
        self: &Arc<Self>,
        ctx: &PlanCtx<S>,
        budget: usize,
        position: impl Fn() -> u64,
        construction_end: Option<PlannedFetch>,
        audible: bool,
        tokens: DispatchTokens<'_>,
    ) -> Vec<FetchCmd> {
        let current_position = position;
        let position = current_position();
        let DispatchTokens {
            metadata,
            fetch: cancel,
            lookahead,
        } = tokens;
        lookahead.lock().retain(|segment, _| {
            self.segments()
                .segment(*segment as usize)
                .is_some_and(|entry| entry.state().is_downloading())
        });
        let mut out: Vec<FetchCmd> = Vec::new();
        let mut deferred: Vec<(PlannedFetch, PlanRevision)> = Vec::new();
        let wait_end = self.read_wait_end();
        let wait_segment = wait_end
            .and_then(|end| self.find_at_offset(end.saturating_sub(1)))
            .map(|(segment, _, _)| segment);
        self.prioritize_waiting_segment(wait_segment);
        let construction_end = construction_end
            .map(|end| wait_segment.map_or(end, |segment| end.max(PlannedFetch::Segment(segment))));
        let owed_through = audible
            .then(|| self.demand_segment_at_offset(position))
            .flatten()
            .max(wait_segment);
        let mut remaining = budget;
        self.dispatch_size_demands(ctx, &mut out, &mut remaining, &metadata);
        let prefetch_base = position
            .max(self.prefetch_anchor())
            .max(wait_end.unwrap_or_default().saturating_sub(1));
        let window = PrefetchWindow::new(self, ctx, construction_end, prefetch_base);
        let mut resume_at: Option<u64> = None;
        while remaining > 0 {
            hang_tick!();
            let (planned, plan_revision, handle) = match window.pop_next(self, ctx) {
                Ok(item) => item,
                Err(defer_at) => {
                    resume_at = defer_at;
                    break;
                }
            };
            hang_reset!();
            let catalogue = self.segments();
            let entry = match planned {
                PlannedFetch::Init => self.init(),
                PlannedFetch::Segment(seg_idx) => {
                    catalogue.segment(seg_idx as usize).map(AsRef::as_ref)
                }
            };
            let Some(entry) = entry else {
                continue;
            };
            let Some(handle) = handle else {
                if should_defer(entry) {
                    deferred.push((planned, plan_revision));
                }
                continue;
            };
            if let Some(actual) = entry.committed_len(&self.resources.scope) {
                handle.into_loaded(actual);
                ctx.signal.fire();
                continue;
            }
            let cmd = match planned {
                PlannedFetch::Init => self.build_fetch_cmd(ctx, entry, handle, cancel.clone()),
                PlannedFetch::Segment(seg_idx) => {
                    let beyond_owed = is_beyond_owed(seg_idx, audible, owed_through);
                    let token = token_for_segment(seg_idx, beyond_owed, &cancel, lookahead);
                    self.emit_fetch_cmd(ctx, seg_idx, handle, token)
                }
            };
            let Some(mut cmd) = cmd else {
                if should_defer(entry) {
                    deferred.push((planned, plan_revision));
                }
                continue;
            };
            if is_owed_planned(planned, audible, owed_through) {
                cmd.set_priority(RequestPriority::High);
            }
            out.push(cmd);
            remaining -= 1;
        }
        requeue_deferred(self, deferred);
        self.defer_prefetch_until(resume_at.unwrap_or(consts::NO_PREFETCH_DEFERRAL));
        if self.take_prefetch_resume_at(current_position()) {
            ctx.signal.wake_peer();
        }
        out
    }

    #[kithara::probe(
        segment_index = u64::from(seg_idx),
        variant = self.variant as u64
    )]
    fn emit_fetch_cmd(
        self: &Arc<Self>,
        ctx: &PlanCtx<S>,
        seg_idx: u32,
        handle: FetchClaim<Downloading, S>,
        cancel: CancelToken,
    ) -> Option<FetchCmd> {
        let catalogue = self.segments();
        let entry = catalogue.segment(seg_idx as usize)?;
        self.build_fetch_cmd(ctx, entry, handle, cancel)
    }

    fn prefetch_segment_cap(&self, ctx: &PlanCtx<S>, prefetch_base: u64) -> Option<u32> {
        let window = look_ahead_segments(ctx)?;
        let base = self.descriptor_after_byte(prefetch_base)?.segment_index;
        Some(base.saturating_add(window.saturating_sub(1)))
    }

    fn prioritize_waiting_segment(&self, wait_segment: Option<u32>) {
        if let Some(segment) = wait_segment
            && let Some(entry) = self.segments().segment(segment as usize)
            && !entry.state().is_loaded()
            && !entry.state().is_failed()
            && !entry.state().is_downloading()
            && !entry.state().is_unpublished()
        {
            self.flow.queue.lock().prioritize_segment(segment);
        }
    }

    fn segment_window_entry_byte(&self, ctx: &PlanCtx<S>, seg_idx: u32) -> Option<u64> {
        let window = look_ahead_segments(ctx)?;
        let entry = seg_idx.saturating_sub(window.saturating_sub(1));
        self.descriptor(entry as usize)
            .map(|descriptor| descriptor.byte_range.start)
    }

    /// Settle a claim whose resource could not be got, per
    /// [`settle_for`].
    fn settle_unacquirable(
        &self,
        ctx: &PlanCtx<S>,
        entry: &Segment,
        handle: FetchClaim<Downloading, S>,
        err: &AssetsError,
    ) {
        let failures = entry.state().note_acquire_failure();
        match settle_for(err, failures, ctx.config.acquire_attempt_budget) {
            AcquireSettle::Requeue => {
                debug!(
                    variant = self.variant,
                    planned = ?handle.planned(),
                    failures,
                    error = %err,
                    "resource not acquirable yet; requeued"
                );
                let _ = handle.into_missing();
            }
            AcquireSettle::Fail => {
                warn!(
                    variant = self.variant,
                    planned = ?handle.planned(),
                    failures,
                    error = %err,
                    "resource cannot be acquired; settling as failed"
                );
                let _ = handle.into_failed(None);
                ctx.signal.fire();
            }
        }
    }
}

fn should_defer(entry: &Segment) -> bool {
    !entry.state().is_loaded() && !entry.state().is_failed() && !entry.state().is_unpublished()
}

fn is_owed_planned(planned: PlannedFetch, audible: bool, owed_through: Option<u32>) -> bool {
    match planned {
        PlannedFetch::Init => true,
        PlannedFetch::Segment(seg_idx) => {
            !audible || owed_through.is_some_and(|last| seg_idx <= last)
        }
    }
}

fn is_beyond_owed(seg_idx: u32, audible: bool, owed_through: Option<u32>) -> bool {
    audible && owed_through.is_some_and(|last| seg_idx > last.saturating_add(1))
}

fn token_for_segment(
    seg_idx: u32,
    beyond_owed: bool,
    cancel: &CancelToken,
    lookahead: &Mutex<BTreeMap<u32, CancelToken>>,
) -> CancelToken {
    if beyond_owed {
        let token = cancel.child();
        lookahead.lock().insert(seg_idx, token.clone());
        token
    } else {
        cancel.clone()
    }
}

fn requeue_deferred<S>(variant: &HlsVariant<S>, deferred: Vec<(PlannedFetch, PlanRevision)>)
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    if deferred.is_empty() {
        return;
    }
    let mut queue = variant.flow.queue.lock();
    for (planned, revision) in deferred {
        queue.requeue_if_current(planned, revision);
    }
}

fn look_ahead_segments<S>(ctx: &PlanCtx<S>) -> Option<u32>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let window = ctx.look_ahead_segments?;
    Some(u32::try_from(window.max(1)).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use std::{io, path::PathBuf};

    use super::*;

    #[kithara::test(tokio)]
    async fn dispatch_claim_keeps_demand_owned_through_queue_removal() {
        use kithara_stream::SourcePhase;

        use crate::variant::{
            PlaylistTail, VariantParts,
            tests::{make_seg, test_ctx},
        };

        let ctx = test_ctx(1);
        let variant = VariantParts {
            init: None,
            segments: vec![make_seg(0, 100, &ctx.scope)],
            codec: None,
            container: None,
        }
        .into_variant(0, &ctx, PlaylistTail::Complete);
        variant.rebuild(&ctx, 0);
        let catalogue = variant.segments();
        let entry = catalogue.segment(0).expect("segment");
        let (_, _, handle) = variant
            .flow
            .queue
            .lock()
            .pop_front_with(|planned, revision| {
                assert!(!entry.state().is_downloading());
                assert_eq!(
                    variant.phase_at(0..1),
                    SourcePhase::WaitingDemand,
                    "queue removal must retain demand until the slot claim"
                );
                let handle = entry
                    .state()
                    .try_claim(
                        planned,
                        revision,
                        Arc::downgrade(&variant),
                        ctx.signal.clone(),
                    )
                    .expect("claim");
                assert_eq!(variant.phase_at(0..1), SourcePhase::WaitingDemand);
                handle
            })
            .expect("planned entry");
        assert!(!variant.fetch_is_planned(PlannedFetch::Segment(0)));
        assert!(variant.segment_has_demand(0));
        assert_eq!(variant.phase_at(0..1), SourcePhase::WaitingDemand);
        let _ = handle.into_failed(None);
    }

    fn tmp_claimed() -> AssetsError {
        AssetsError::Storage(StorageError::TmpClaimed(PathBuf::from("seg.m4s.tmp")))
    }

    fn other() -> AssetsError {
        AssetsError::Io(io::Error::from(io::ErrorKind::IsADirectory))
    }

    /// The holder of a claimed tmp always settles and releases it, so this
    /// retry resolves on its own but long it takes.
    #[kithara::test]
    fn a_claimed_tmp_requeues_without_a_budget() {
        for failures in [1, consts::BUDGET, u8::MAX] {
            assert_eq!(
                settle_for(&tmp_claimed(), failures, consts::BUDGET),
                AcquireSettle::Requeue,
                "a live writer's tmp must never fail the slot ({failures} failures)"
            );
        }
    }

    /// Every other error gets retried, because the momentary ones are
    /// indistinguishable from the standing ones at the point of failure.
    #[kithara::test]
    fn another_error_retries_inside_the_budget() {
        for failures in 1..consts::BUDGET {
            assert_eq!(
                settle_for(&other(), failures, consts::BUDGET),
                AcquireSettle::Requeue,
                "failure {failures} of {BUDGET} must not be terminal",
                BUDGET = consts::BUDGET
            );
        }
    }

    /// And is given up on once the budget is spent, so a standing obstruction
    /// reaches the reader instead of parking the decode gate for good.
    #[kithara::test]
    fn another_error_fails_the_slot_once_the_budget_is_spent() {
        assert_eq!(
            settle_for(&other(), consts::BUDGET, consts::BUDGET),
            AcquireSettle::Fail
        );
    }

    /// Saturating the counter must not wrap back under the budget and hand a
    /// standing obstruction a fresh set of retries.
    #[kithara::test]
    fn a_saturated_counter_stays_terminal() {
        assert_eq!(
            settle_for(&other(), u8::MAX, consts::BUDGET),
            AcquireSettle::Fail
        );
    }

    /// The budget is a config field, not a constant.
    /// Callers can raise it for extra rounds or zero it to settle on the first failure.
    #[kithara::test]
    fn the_budget_comes_from_the_caller() {
        assert_eq!(
            settle_for(&other(), consts::BUDGET, consts::BUDGET + 1),
            AcquireSettle::Requeue,
            "a raised budget must grant the extra round"
        );
    }

    #[kithara::test]
    fn a_zero_budget_settles_on_the_first_failure() {
        assert_eq!(settle_for(&other(), 1, 0), AcquireSettle::Fail);
    }
}
