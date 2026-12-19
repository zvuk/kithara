use kithara_abr::AbrProgressSnapshot;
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
    pub(crate) fn download_head(&self) -> u32 {
        self.segments().download_head()
    }

    /// True when every fetch a rebuild from `from_seg` would enqueue is
    /// already `Loaded` - the init (if any) plus every media segment in
    /// `[from_seg, num_segments)`. In that state a rebuild only reseeds
    /// entries `dispatch` immediately skips, so it is pure churn on a
    /// fully-cached seek. A partial cache returns `false` and rebuilds, so
    /// the prefetch tail is still re-aimed at the seek target whenever a
    /// fetch is outstanding.
    pub(in crate::variant) fn fetch_plan_satisfied(&self, from_seg: u32) -> bool {
        if self.needs_init_fetch() {
            return false;
        }
        let segs_len = self.segment_end();
        (from_seg..segs_len).all(|idx| self.segment_loaded(idx))
    }

    pub(crate) fn progress(&self, reader: usize) -> Option<AbrProgressSnapshot> {
        let catalogue = self.segments();
        Some(AbrProgressSnapshot {
            reader_playback_time: catalogue.boundary_time(reader)?,
            download_head_playback_time: catalogue
                .boundary_time(catalogue.download_head() as usize)?,
        })
    }

    /// A satisfied tail can be reused only when no entries remain behind its target.
    pub(in crate::variant) fn queue_matches_plan(&self, from_seg: u32) -> bool {
        if !self.fetch_plan_satisfied(from_seg) {
            return false;
        }
        !self
            .flow
            .queue
            .lock()
            .iter()
            .any(|fetch| matches!(fetch, PlannedFetch::Segment(idx) if *idx < from_seg))
    }

    #[kithara::probe(
        variant = self.variant as u64,
        from_seg,
        old_queue_len = self.flow.queue.lock().len() as u64
    )]
    /// An empty rebuild still claims plan ownership.
    /// So an in-flight fetch cancelled by that rearm settles into a foreign plan.
    pub(crate) fn rebuild(&self, _ctx: &PlanCtx<S>, from_seg: u32) {
        if self.queue_matches_plan(from_seg) {
            self.flow.queue.lock().supersede();
            return;
        }
        self.rebuild_queue(from_seg, None);
    }

    pub(in crate::variant) fn rebuild_queue(&self, from_seg: u32, probe_seg: Option<u32>) {
        let segs_len = self.segment_end();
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
        let prefix_matches = queue.iter().all(|fetch| {
            !matches!(fetch, PlannedFetch::Segment(segment)
                if *segment < from_seg && Some(*segment) != probe_seg)
        });
        if prefix_matches
            && queue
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

    /// Also enqueues the first retained segment when the tail starts later, so
    /// the decoder factory's probe can read the container header.
    #[kithara::probe(
        variant = self.variant as u64,
        from_seg,
        old_queue_len = self.flow.queue.lock().len() as u64
    )]
    pub(crate) fn rebuild_with_decoder_probe(&self, _ctx: &PlanCtx<S>, from_seg: u32) {
        let from_seg = self.seek_readahead_start_segment(from_seg);
        self.set_segment_aware_seek_tail(from_seg);
        let first = self.segments().first_segment();
        self.rebuild_queue(from_seg, (from_seg > first).then_some(first));
    }

    /// A reader found bytes the index still vouched for, and the store could
    /// not open them. The fetch that filled the slot has already left the
    /// plan, so put it back on the plan that is current now.
    pub(in crate::variant) fn requeue_lost(&self, planned: PlannedFetch) {
        if !self.flow.queue.requeue_current(planned) {
            debug!(
                variant = self.variant,
                ?planned,
                "lost segment stayed off the plan"
            );
        }
    }

    /// Put a fetch that failed recoverably back on the plan.
    ///
    /// Freeing the slot alone loses the work because dispatch popped its entry.
    /// The peer wakes to an empty plan, so playback stops at that gap.
    /// Entries return in plan order so retired look-ahead entries cannot block nearer segments.
    /// Only absent work from the current plan revision can return.
    /// This stops seeks from resurrecting obsolete prefixes or duplicating planned fetches.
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
