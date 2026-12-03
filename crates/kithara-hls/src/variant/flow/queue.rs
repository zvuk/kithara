use kithara_bufpool::HasPool;
use kithara_test_utils::kithara;
use tracing::debug;

use crate::{
    segment::PlannedFetch,
    variant::{HlsVariant, PlanCtx, PlanRevision},
};

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Index of the first non-`Loaded` segment — interpreted as the
    /// "download head" by the ABR controller. Returns `num_segments()`
    /// when every segment is `Loaded`. Scans linearly; cheap because it
    /// only runs from `Abr::progress` (ABR tick cadence).
    pub(crate) fn download_head(&self) -> u32 {
        let head = self
            .segments
            .iter()
            .position(|s| !s.state().is_loaded())
            .unwrap_or(self.segments.len());
        u32::try_from(head).unwrap_or(u32::MAX)
    }

    /// True when every fetch a rebuild from `from_seg` would enqueue is
    /// already `Loaded` — the init (if any) plus every media segment in
    /// `[from_seg, num_segments)`. In that state a rebuild only reseeds
    /// entries `dispatch` immediately skips, so it is pure churn on a
    /// fully-cached seek. A partial cache returns `false` and rebuilds, so
    /// the prefetch tail is still re-aimed at the seek target whenever a
    /// fetch is actually outstanding.
    pub(in crate::variant) fn fetch_plan_satisfied(&self, from_seg: u32) -> bool {
        if self.needs_init_fetch() {
            return false;
        }
        let segs_len = self.num_segments();
        (from_seg..segs_len).all(|idx| self.segment_loaded(idx))
    }

    /// True when a rebuild from `from_seg` would change nothing.
    ///
    /// Two conditions, and both are needed. Everything the rebuild would
    /// enqueue is already `Loaded`, so it would only reseed entries `dispatch`
    /// skips — that is [`Self::fetch_plan_satisfied`]. *And* the queue holds no
    /// fetch for an unloaded segment behind `from_seg`. Those are entries a previous
    /// request plan left there; they are not part of the plan a rebuild would produce,
    /// and `fetch_plan_satisfied` never sees them because it only inspects
    /// `[from_seg, num_segments)`. Its "dispatch skips them" argument does not
    /// cover them either — nothing says a segment behind the new target is
    /// loaded — so skipping the rebuild while they linger keeps dispatching
    /// prefix fetches the seek target does not want.
    pub(in crate::variant) fn queue_matches_plan(&self, from_seg: u32) -> bool {
        if !self.fetch_plan_satisfied(from_seg) {
            return false;
        }
        !self
            .flow
            .queue
            .lock()
            .iter()
            .any(|fetch| {
                matches!(fetch, PlannedFetch::Segment(idx) if *idx < from_seg && !self.segment_loaded(*idx))
            })
    }

    #[kithara::probe(
        variant = self.variant as u64,
        from_seg,
        old_queue_len = self.flow.queue.lock().len() as u64
    )]
    /// A rebuild with nothing to re-plan still claims plan ownership, so a fetch the triggering
    /// rearm cancelled in flight settles into a foreign plan instead of resurrecting a prefix
    /// behind the target.
    pub(crate) fn rebuild(&self, _ctx: &PlanCtx<S>, from_seg: u32) {
        if self.queue_matches_plan(from_seg) {
            self.flow.queue.lock().supersede();
            return;
        }
        self.rebuild_queue(from_seg, None);
    }

    pub(in crate::variant) fn rebuild_queue(&self, from_seg: u32, probe_seg: Option<u32>) {
        let segs_len = self.num_segments();
        let init = self
            .needs_init_fetch()
            .then_some(PlannedFetch::Init)
            .into_iter();
        let probe = probe_seg
            .filter(|probe| *probe < from_seg)
            .map(PlannedFetch::Segment)
            .into_iter();
        let tail = (from_seg..segs_len).map(PlannedFetch::Segment);
        let plan = init.chain(probe).chain(tail);
        let pending = |planned: &PlannedFetch| match *planned {
            PlannedFetch::Init => self.needs_init_fetch(),
            PlannedFetch::Segment(segment) => !self.segment_loaded(segment),
        };
        let mut queue = self.flow.queue.lock();
        if queue
            .iter()
            .copied()
            .filter(pending)
            .eq(plan.clone().filter(pending))
        {
            queue.supersede();
            return;
        }
        queue.replace_with(plan);
        drop(queue);
        kithara::probe_event!(rebuild_queue);
        debug!(
            variant = self.variant,
            from_seg, probe_seg, segs_len, "fetch plan rebuilt"
        );
    }

    /// Same as [`Self::rebuild`] but also enqueues `seg 0` when `from_seg > 0`, so the
    /// decoder factory's probe has the container header to construct the codec.
    #[kithara::probe(
        variant = self.variant as u64,
        from_seg,
        old_queue_len = self.flow.queue.lock().len() as u64
    )]
    pub(crate) fn rebuild_with_decoder_probe(&self, _ctx: &PlanCtx<S>, from_seg: u32) {
        let from_seg = self.seek_readahead_start_segment(from_seg);
        self.set_segment_aware_seek_tail(from_seg);
        self.rebuild_queue(from_seg, (from_seg > 0).then_some(0));
    }

    /// Put a fetch that failed recoverably back on the plan.
    ///
    /// Freeing the slot is only half of it: dispatch popped the entry when it
    /// sent the fetch, so a slot returned to `Missing` describes work nobody
    /// holds. The peer then wakes to an empty plan and asks for nothing, and
    /// the segment is never fetched again — playback stops at that gap even
    /// once the network is back. In plan order, not at the front: dispatch
    /// bounds read the queue head, and a retired look-ahead entry parked
    /// there would wall off every nearer segment behind it. Only work from
    /// the current plan revision may return, and only when absent, so a seek
    /// cannot resurrect an obsolete prefix or duplicate a fetch that its
    /// replacement plan already contains.
    pub(crate) fn requeue_planned(&self, planned: PlannedFetch, revision: PlanRevision) -> bool {
        let requeued = self.flow.queue.lock().requeue_if_current(planned, revision);
        if !requeued {
            debug!(
                variant = self.variant,
                ?planned,
                "requeue refused: plan superseded or entry already queued"
            );
        }
        requeued
    }
}
