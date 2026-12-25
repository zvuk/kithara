use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

use crate::{
    backend::tokio::runtime::{Handle, RuntimeFlavor},
    flash::ids::ThreadKey,
};

/// Per-task quiescence states. The task occupies one `active_async` slot in
/// any non-quiescent state ([`Runnable`](TaskState::Runnable),
/// [`Running`](TaskState::Running), [`RunningNotified`](TaskState::RunningNotified)).
/// It releases the slot only on transition to [`Parked`](TaskState::Parked),
/// completion, or drop.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TaskState {
    Parked = 0,
    Runnable = 1,
    Running = 2,
    RunningNotified = 3,
    Done = 4,
}

/// Typed atomic over [`TaskState`]: the gate FSM cell. The orderings are fixed
/// per operation (CAS `AcqRel`/`Acquire`, swap `AcqRel`, store `Release`, load
/// `Acquire`) - exactly the orderings the untyped `AtomicU8` sites used.
pub(super) struct AtomicTaskState(AtomicU8);

impl AtomicTaskState {
    fn new(initial: TaskState) -> Self {
        Self(AtomicU8::new(initial as u8))
    }

    /// CAS `current -> new`; `true` iff it transitioned.
    pub(super) fn compare_exchange(&self, current: TaskState, new: TaskState) -> bool {
        self.0
            .compare_exchange(
                current as u8,
                new as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(super) fn load(&self) -> TaskState {
        Self::unpack(self.0.load(Ordering::Acquire))
    }

    pub(super) fn store(&self, new: TaskState) {
        self.0.store(new as u8, Ordering::Release);
    }

    pub(super) fn swap(&self, new: TaskState) -> TaskState {
        Self::unpack(self.0.swap(new as u8, Ordering::AcqRel))
    }

    /// Only `TaskState` discriminants are ever stored in the cell backing this value; any other
    /// byte pattern is unreachable.
    fn unpack(v: u8) -> TaskState {
        match v {
            0 => TaskState::Parked,
            1 => TaskState::Runnable,
            2 => TaskState::Running,
            3 => TaskState::RunningNotified,
            4 => TaskState::Done,
            _ => unreachable!("BUG: invalid TaskState discriminant {v}"),
        }
    }
}

/// Outcome of trying a gate park ([`super::FlashInner::gate_park`]).
pub(super) enum ParkOutcome {
    /// `Running -> Parked`: the slot was released (a quiescent edge).
    Parked,
    /// A wake landed mid-poll (`RunningNotified`), so the CAS failed: the gate
    /// stays runnable, keeping the slot for the re-poll that wake scheduled.
    WokenMidPoll,
}

/// Outcome of waking a parked gate ([`super::FlashInner::gate_wake_parked`]).
pub(super) enum WakeOutcome {
    /// `Parked -> Runnable`: the slot is held again; forward the runtime waker.
    Resumed,
    /// The state left `Parked` between the load and the CAS; the caller's wake
    /// loop re-reads and handles the current state lock-free.
    NotParked,
}

/// What a pinning task is doing, shared between
/// [`TaskGate`](super::gate::TaskGate) and the registry for hang dumps.
///
/// The state cell is the gate's own FSM cell - the dump reads the same word
/// the transitions CAS. The poll count rises once per claimed poll. That
/// separates a spinning task from one stranded `Runnable` after a missed
/// re-poll: both show `active_async=1` and otherwise look identical.
pub(super) struct TaskDiag {
    pub(super) state: AtomicTaskState,
    /// The runtime that drove that last poll polls on exactly ONE thread
    /// (`current_thread`). Then [`driver`](Self::driver) is not only the last
    /// poller but the only thread that can deliver the next poll. That
    /// separates a stuck task from one waiting its turn. Sampled per poll, so
    /// it always describes the runtime that owes
    /// the poll, even for a task spawned onto a handle from another runtime.
    sole_poller: AtomicBool,
    /// Raw [`ThreadKey`] of the thread that entered this task's last poll,
    /// written lock-free at the gate. Meaningful only once `polls > 0`, which
    /// publishes it.
    driver: AtomicU64,
    polls: AtomicU64,
}

/// A task is `Runnable` from the moment it is spawned, before its first poll -
/// not the cell's zero value, so this cannot be derived.
impl Default for TaskDiag {
    fn default() -> Self {
        Self {
            state: AtomicTaskState::new(TaskState::Runnable),
            polls: AtomicU64::new(0),
            driver: AtomicU64::new(0),
            sole_poller: AtomicBool::new(false),
        }
    }
}

impl TaskDiag {
    /// The thread that entered this task's last poll, once it has been polled.
    pub(super) fn driver(&self) -> Option<ThreadKey> {
        (self.polls() > 0).then(|| ThreadKey::from(self.driver.load(Ordering::Relaxed)))
    }

    /// Record the thread claiming this poll and whether its runtime has any
    /// other thread that could deliver the next one. The count bumps LAST
    /// (`Release`, paired with `polls()`'s `Acquire`), so non-zero readers see
    /// the matching driver, not a stale one.
    pub(super) fn enter_poll(&self, driver: ThreadKey) {
        self.driver.store(driver.raw(), Ordering::Relaxed);
        self.sole_poller
            .store(sole_poller_runtime(), Ordering::Relaxed);
        self.polls.fetch_add(1, Ordering::Release);
    }

    /// A grant is unpollable behind a sole bridged driver or its own blocked
    /// poll. An running poll still owns its slot, even before driver publish.
    pub(super) fn grants_unpollable_behind(
        &self,
        bridged: &BTreeSet<ThreadKey>,
        owns_slot: bool,
    ) -> bool {
        self.driver()
            .is_some_and(|driver| bridged.contains(&driver))
            && match self.state.load() {
                TaskState::Parked | TaskState::Runnable => self.sole_poller.load(Ordering::Relaxed),
                TaskState::Running | TaskState::RunningNotified => !owns_slot,
                TaskState::Done => false,
            }
    }

    /// Polls this task has entered (claimed at the gate), not polls the runtime
    /// tried.
    pub(super) fn polls(&self) -> u64 {
        self.polls.load(Ordering::Acquire)
    }

    /// True when this task holds its slot as `Runnable` while the sole thread
    /// that can deliver its poll is inside a bridged wait. Nothing can move
    /// such a task: see
    /// [`Registry::pinning_async`](super::Registry::pinning_async).
    pub(super) fn stranded_behind(&self, bridged: &BTreeSet<ThreadKey>) -> bool {
        self.driver()
            .is_some_and(|driver| bridged.contains(&driver))
            && self.sole_poller.load(Ordering::Relaxed)
            && self.state.load() == TaskState::Runnable
    }
}

/// Whether the runtime driving the current poll polls its tasks on one
/// thread. A `current_thread` runtime's tasks poll only on its `block_on`
/// thread. While that thread blocks inside a poll (a bridged wait), nothing
/// can poll them, stalling the clock. Anything else (multi-thread or no
/// runtime) reads as multi-poller, the pinning default, so another worker
/// can still poll.
fn sole_poller_runtime() -> bool {
    matches!(
        Handle::try_current().map(|h| h.runtime_flavor()),
        Ok(RuntimeFlavor::CurrentThread)
    )
}
