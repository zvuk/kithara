use std::{
    collections::VecDeque,
    ops::{Deref, Range},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use arc_swap::{ArcSwap, Guard};
use kithara_platform::sync::{Arc, Mutex, MutexGuard, Retired};

use crate::segment::PlannedFetch;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PlanRevision(u64);

/// The planner owns queued work and its dispatch handoff membership.
pub(in crate::variant) struct PlanQueue {
    init_planned: AtomicBool,
    revision: AtomicU64,
    segments_planned: ArcSwap<Membership>,
    state: Mutex<PlanState>,
}

struct Membership {
    first: usize,
    flags: Box<[AtomicBool]>,
}

impl Membership {
    fn new(window: Range<usize>) -> Self {
        Self {
            first: window.start,
            flags: window.map(|_| AtomicBool::new(false)).collect(),
        }
    }

    fn flag(&self, index: u32) -> Option<&AtomicBool> {
        self.flags.get((index as usize).checked_sub(self.first)?)
    }
}

struct PlanState {
    queue: VecDeque<PlannedFetch>,
    retired: Retired<Membership>,
}

impl PlanQueue {
    pub(in crate::variant) fn new(queue_capacity: usize, num_segments: usize) -> Self {
        Self {
            state: Mutex::new(PlanState {
                queue: VecDeque::with_capacity(queue_capacity),
                retired: Retired::default(),
            }),
            revision: AtomicU64::new(0),
            init_planned: AtomicBool::new(false),
            segments_planned: ArcSwap::from_pointee(Membership::new(0..num_segments)),
        }
    }

    pub(in crate::variant) fn advance_window(&self, window: Range<u32>) {
        let mut state = self.state.lock();
        let previous_end = {
            let members = self.segments_planned.load();
            members.first + members.flags.len()
        };
        state.queue.retain(|planned| match planned {
            PlannedFetch::Init => true,
            PlannedFetch::Segment(index) => window.contains(index),
        });
        for index in window
            .clone()
            .filter(|index| *index as usize >= previous_end)
        {
            let fetch = PlannedFetch::Segment(index);
            if !state.queue.contains(&fetch) {
                state.queue.push_back(fetch);
            }
        }
        let members = Membership::new(window.start as usize..window.end as usize);
        for &planned in &state.queue {
            Self::mark(&self.init_planned, &members, planned, true);
        }
        let displaced = self.segments_planned.swap(Arc::new(members));
        state.retired.retire(displaced);
    }

    /// Put `planned` back on the plan that is current while this lock is held.
    pub(in crate::variant) fn requeue_current(&self, planned: PlannedFetch) -> bool {
        let mut guard = self.lock();
        let revision = PlanRevision(guard.revision.load(Ordering::Relaxed));
        guard.requeue_if_current(planned, revision)
    }

    pub(in crate::variant) fn lock(&self) -> PlanGuard<'_> {
        let state = self.state.lock();
        PlanGuard {
            state,
            revision: &self.revision,
            init_planned: &self.init_planned,
            segments_planned: self.segments_planned.load(),
        }
    }

    fn mark(
        init_planned: &AtomicBool,
        segments_planned: &Membership,
        planned: PlannedFetch,
        value: bool,
    ) {
        match planned {
            PlannedFetch::Init => init_planned.store(value, Ordering::Release),
            PlannedFetch::Segment(idx) => {
                if let Some(flag) = segments_planned.flag(idx) {
                    flag.store(value, Ordering::Release);
                }
            }
        }
    }

    /// Probe queued work and dispatch handoffs without the queue lock.
    /// Callers check slot state after this `Acquire` load of membership.
    pub(in crate::variant) fn planned(&self, planned: PlannedFetch) -> bool {
        match planned {
            PlannedFetch::Init => self.init_planned.load(Ordering::Acquire),
            PlannedFetch::Segment(idx) => self
                .segments_planned
                .load()
                .flag(idx)
                .is_some_and(|flag| flag.load(Ordering::Acquire)),
        }
    }

    #[cfg(test)]
    pub(in crate::variant) fn revision(&self) -> PlanRevision {
        PlanRevision(self.revision.load(Ordering::Relaxed))
    }
}

/// Read access is `Deref` to the deque; mutation goes through the guard's
/// own methods so membership covers each entry until dispatch claims it.
pub(in crate::variant) struct PlanGuard<'a> {
    init_planned: &'a AtomicBool,
    revision: &'a AtomicU64,
    segments_planned: Guard<Arc<Membership>>,
    state: MutexGuard<'a, PlanState>,
}

impl Deref for PlanGuard<'_> {
    type Target = VecDeque<PlannedFetch>;

    fn deref(&self) -> &Self::Target {
        &self.state.queue
    }
}

impl PlanGuard<'_> {
    #[cfg(test)]
    pub(in crate::variant) fn clear(&mut self) {
        self.replace_with(std::iter::empty());
    }

    #[cfg(test)]
    pub(in crate::variant) fn pop_front(&mut self) -> Option<(PlannedFetch, PlanRevision)> {
        self.pop_front_with(|_, _| ())
            .map(|(planned, revision, ())| (planned, revision))
    }

    /// Keep demand published until the dispatcher claims the removed entry.
    pub(in crate::variant) fn pop_front_with<R>(
        &mut self,
        claim: impl FnOnce(PlannedFetch, PlanRevision) -> R,
    ) -> Option<(PlannedFetch, PlanRevision, R)> {
        let planned = self.state.queue.pop_front()?;
        let revision = PlanRevision(self.revision.load(Ordering::Relaxed));
        let claimed = claim(planned, revision);
        PlanQueue::mark(self.init_planned, &self.segments_planned, planned, false);
        Some((planned, revision, claimed))
    }

    /// Promote reader demand without superseding the plan or preceding its init.
    pub(in crate::variant) fn prioritize_segment(&mut self, segment: u32) {
        let planned = PlannedFetch::Segment(segment);
        if let Some(at) = self
            .state
            .queue
            .iter()
            .position(|queued| *queued == planned)
        {
            self.state.queue.remove(at);
        }
        let at = usize::from(self.state.queue.front() == Some(&PlannedFetch::Init));
        self.state.queue.insert(at, planned);
        PlanQueue::mark(self.init_planned, &self.segments_planned, planned, true);
    }

    #[cfg(test)]
    pub(in crate::variant) fn push_back(&mut self, planned: PlannedFetch) {
        self.state.queue.push_back(planned);
        PlanQueue::mark(self.init_planned, &self.segments_planned, planned, true);
    }

    pub(in crate::variant) fn push_front(&mut self, planned: PlannedFetch) {
        self.state.queue.push_front(planned);
        PlanQueue::mark(self.init_planned, &self.segments_planned, planned, true);
    }

    pub(in crate::variant) fn replace_with(&mut self, plan: impl Iterator<Item = PlannedFetch>) {
        self.supersede();
        self.state.queue.clear();
        self.init_planned.store(false, Ordering::Relaxed);
        for flag in &self.segments_planned.flags {
            flag.store(false, Ordering::Relaxed);
        }
        for planned in plan {
            self.state.queue.push_back(planned);
            PlanQueue::mark(self.init_planned, &self.segments_planned, planned, true);
        }
    }

    /// Re-enter work popped off a still-current plan.
    /// Keeps plan order (`Init` first, segments ascending) instead of taking the front.
    /// Putting a retired look-ahead entry at head would block nearer segments behind it.
    /// Refuses superseded plans and skips entries already present.
    pub(in crate::variant) fn requeue_if_current(
        &mut self,
        planned: PlannedFetch,
        revision: PlanRevision,
    ) -> bool {
        if PlanRevision(self.revision.load(Ordering::Relaxed)) != revision
            || self.state.queue.contains(&planned)
            || matches!(planned, PlannedFetch::Segment(index) if self.segments_planned.flag(index).is_none())
        {
            return false;
        }
        let at = self
            .state
            .queue
            .iter()
            .position(|queued| *queued > planned)
            .unwrap_or(self.state.queue.len());
        self.state.queue.insert(at, planned);
        PlanQueue::mark(self.init_planned, &self.segments_planned, planned, true);
        true
    }

    /// Declare a new plan identity without touching the queue.
    /// Every rebuild supersedes, even unchanged plans.
    /// So a fetch cancelled by that rearm settles into a foreign plan and stays off it.
    pub(in crate::variant) fn supersede(&mut self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    fn plan() -> PlanQueue {
        PlanQueue::new(8, 4)
    }

    #[kithara::test(native)]
    fn live_window_moves_membership_without_reusing_retired_slots() {
        let queue = plan();
        queue
            .lock()
            .replace_with([PlannedFetch::Segment(0), PlannedFetch::Segment(3)].into_iter());
        let held = queue.segments_planned.load_full();
        let retired = Arc::downgrade(&held);
        let revision = queue.revision();
        queue.advance_window(2..6);
        assert!(
            !queue
                .lock()
                .requeue_if_current(PlannedFetch::Segment(0), revision)
        );
        assert!(!queue.planned(PlannedFetch::Segment(0)));
        assert!(queue.planned(PlannedFetch::Segment(3)));
        assert!(queue.planned(PlannedFetch::Segment(4)));
        assert!(queue.planned(PlannedFetch::Segment(5)));
        queue.lock().pop_front();
        assert!(!queue.planned(PlannedFetch::Segment(3)));
        queue.advance_window(4..8);
        assert!(retired.upgrade().is_some());
        drop(held);
        queue.advance_window(5..9);
        assert!(retired.upgrade().is_none());
        assert!(queue.planned(PlannedFetch::Segment(5)));
        assert_eq!(
            queue.lock().iter().copied().collect::<Vec<_>>(),
            (5..9).map(PlannedFetch::Segment).collect::<Vec<_>>()
        );
    }

    #[kithara::test(native)]
    fn a_replaced_plan_is_visible_without_the_lock() {
        let queue = plan();

        queue
            .lock()
            .replace_with([PlannedFetch::Init, PlannedFetch::Segment(2)].into_iter());

        assert!(queue.planned(PlannedFetch::Init));
        assert!(queue.planned(PlannedFetch::Segment(2)));
        assert!(!queue.planned(PlannedFetch::Segment(1)));
    }

    #[kithara::test(native)]
    fn a_popped_fetch_leaves_the_mirror() {
        let queue = plan();
        queue
            .lock()
            .replace_with([PlannedFetch::Segment(1)].into_iter());

        assert_eq!(
            queue.lock().pop_front().map(|(planned, _)| planned),
            Some(PlannedFetch::Segment(1))
        );

        assert!(!queue.planned(PlannedFetch::Segment(1)));
    }

    #[kithara::test(native)]
    fn a_requeued_fetch_reenters_the_mirror() {
        let queue = plan();

        queue.lock().push_front(PlannedFetch::Segment(3));

        assert!(queue.planned(PlannedFetch::Segment(3)));
    }

    #[kithara::test(native)]
    fn a_segment_outside_the_map_is_never_planned() {
        let queue = plan();

        queue.lock().push_front(PlannedFetch::Segment(40));

        assert!(!queue.planned(PlannedFetch::Segment(40)));
        assert_eq!(
            queue.lock().pop_front().map(|(planned, _)| planned),
            Some(PlannedFetch::Segment(40))
        );
    }

    #[kithara::test(native)]
    fn reader_priority_preserves_init_membership_and_plan_identity() {
        let queue = plan();
        queue.lock().replace_with(
            [
                PlannedFetch::Init,
                PlannedFetch::Segment(0),
                PlannedFetch::Segment(1),
                PlannedFetch::Segment(2),
            ]
            .into_iter(),
        );
        let revision = queue.revision();

        queue.lock().prioritize_segment(2);
        queue.lock().prioritize_segment(2);

        assert_eq!(queue.revision(), revision);
        assert_eq!(
            queue.lock().iter().copied().collect::<Vec<_>>(),
            vec![
                PlannedFetch::Init,
                PlannedFetch::Segment(2),
                PlannedFetch::Segment(0),
                PlannedFetch::Segment(1),
            ]
        );
        assert!(queue.planned(PlannedFetch::Init));
        for segment in 0..3 {
            assert!(queue.planned(PlannedFetch::Segment(segment)));
        }
        assert!(!queue.planned(PlannedFetch::Segment(3)));
        queue.lock().pop_front();
        queue.lock().pop_front();
        assert!(!queue.planned(PlannedFetch::Segment(2)));
    }

    #[kithara::test(native)]
    fn reader_priority_inserts_missing_demand_once() {
        let queue = plan();
        queue
            .lock()
            .replace_with([PlannedFetch::Segment(0), PlannedFetch::Segment(1)].into_iter());
        let revision = queue.revision();

        queue.lock().prioritize_segment(3);
        queue.lock().prioritize_segment(3);

        assert_eq!(queue.revision(), revision);
        assert_eq!(
            queue.lock().iter().copied().collect::<Vec<_>>(),
            vec![
                PlannedFetch::Segment(3),
                PlannedFetch::Segment(0),
                PlannedFetch::Segment(1),
            ]
        );
        assert!(queue.planned(PlannedFetch::Segment(3)));
        queue.lock().pop_front();
        assert!(!queue.planned(PlannedFetch::Segment(3)));
    }

    #[kithara::test(native)]
    fn a_replaced_plan_rejects_a_stale_requeue() {
        let queue = plan();
        queue
            .lock()
            .replace_with([PlannedFetch::Segment(1)].into_iter());
        let (planned, revision) = queue.lock().pop_front().expect("planned fetch");

        queue
            .lock()
            .replace_with([PlannedFetch::Segment(3)].into_iter());

        assert!(!queue.lock().requeue_if_current(planned, revision));
        assert_eq!(
            queue.lock().iter().copied().collect::<Vec<_>>(),
            vec![PlannedFetch::Segment(3)]
        );
    }

    #[kithara::test(native)]
    fn a_requeued_fetch_reenters_in_plan_order() {
        let queue = plan();
        queue
            .lock()
            .replace_with([PlannedFetch::Segment(0), PlannedFetch::Segment(3)].into_iter());
        let (near, revision) = queue.lock().pop_front().expect("near fetch");
        let (far, _) = queue.lock().pop_front().expect("far fetch");

        assert!(queue.lock().requeue_if_current(near, revision));
        assert!(queue.lock().requeue_if_current(far, revision));

        assert_eq!(
            queue.lock().iter().copied().collect::<Vec<_>>(),
            vec![PlannedFetch::Segment(0), PlannedFetch::Segment(3)],
            "a returning far entry must not park in front of a nearer one"
        );
    }
}
