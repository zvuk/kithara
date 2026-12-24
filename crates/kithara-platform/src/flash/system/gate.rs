use std::{
    panic::Location,
    task::{Wake, Waker},
};

use super::{
    FLASH,
    credit::{self, HeldSlot},
    state::{AtomicTaskState, ParkOutcome, TaskDiag, TaskState, WakeOutcome},
};
use crate::{sync::Arc, system::lock::Mutex};

/// Per-task gate for quiescence accounting. Tracks whether the task occupies
/// an `active_async` slot and intercepts every wake as the inner future's
/// `Waker`. A woken task stays counted from wake until its next poll. This
/// closes the wake->poll window left by per-poll wrappers so the clock cannot
/// jump past runnable tasks. All wakes route through it: engine wakes, the
/// real-I/O reactor, `JoinHandle`, and raw channels.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(in crate::flash) struct TaskGate {
    #[field(get(vis = "pub(in crate::flash)", doc = "Returns this task's spawn site."))]
    loc: &'static Location<'static>,
    /// This task's FSM cell and poll count, shared with the engine's registry so
    /// a hang dump reads the live state - see [`TaskDiag`].
    diag: Arc<TaskDiag>,
    /// The runtime's waker for this task, refreshed each poll. The gate forwards
    /// to it on wake so the real poll is re-scheduled.
    runtime_waker: Mutex<Option<Waker>>,
    /// Stable engine identity of this task's `active_async` slot: the id minted by
    /// [`crate::flash::participate`] and the spawn-site [`Location`]. Every slot
    /// release ([`park`](Self::park) / [`complete`](Self::complete) /
    /// [`on_drop`](Self::on_drop)) and wake ([`Wake::wake_by_ref`])
    /// carry them, so the engine's holder map names WHICH task pins quiescence.
    #[field(get(
        vis = "pub(in crate::flash)",
        doc = "Returns this task's active_async slot id."
    ))]
    id: u64,
}

impl TaskGate {
    /// A fresh gate starts `Runnable`. A spawned task is queued to poll, so it
    /// occupies a slot at once. [`crate::flash::participate`] gets the slot,
    /// mints `id`, passes spawn `loc`, and keeps a registry handle to `diag`.
    pub(super) fn new(id: u64, loc: &'static Location<'static>, diag: Arc<TaskDiag>) -> Arc<Self> {
        Arc::new(Self {
            id,
            loc,
            diag,
            runtime_waker: Mutex::default(),
        })
    }

    /// A second handle to this task's diagnostics, for the engine's registry.
    pub(super) fn diag(&self) -> Arc<TaskDiag> {
        Arc::clone(&self.diag)
    }

    fn forward(&self) {
        let w = self.runtime_waker.lock().clone();
        if let Some(w) = w {
            w.wake();
        }
    }

    /// Poll returned `Pending`: `RUNNING` -> `PARKED` releases the slot (a
    /// quiescent edge). A mid-poll wake leaves `RUNNING_NOTIFIED`, so CAS fails
    /// and keeps `RUNNABLE` with the slot. The transition and counter move
    /// atomically under the engine lock; see [`super::FlashInner::gate_park`].
    /// Both [`ParkOutcome`] arms are handled under that lock, needing no action
    /// here.
    pub(in crate::flash) fn park(&self) {
        let _: ParkOutcome = FLASH.gate_park(self.state(), self.id);
    }

    /// This task's live FSM cell.
    fn state(&self) -> &AtomicTaskState {
        &self.diag.state
    }

    pub(in crate::flash) fn store_runtime_waker(&self, w: &Waker) {
        let mut g = self.runtime_waker.lock();
        match g.as_ref() {
            Some(existing) if existing.will_wake(w) => {}
            _ => *g = Some(w.clone()),
        }
    }

    /// Poll entry: claim the poll iff the task is `RUNNABLE` (it holds a slot and
    /// was genuinely queued). Returns `false` for any other state (a duplicate
    /// or stale schedule). Runtime polls can outnumber wakes when several
    /// `forward`s race a `park`. The caller must then return
    /// `Pending` without polling the inner future or touching the slot, so the
    /// `active_async` accounting stays balanced. The slot is already held from
    /// spawn or the waking transition, so a successful claim changes no counter.
    pub(in crate::flash) fn try_enter_poll(&self) -> bool {
        let entered = self
            .state()
            .compare_exchange(TaskState::Runnable, TaskState::Running);
        if entered {
            self.diag.enter_poll(credit::current_thread_key());
        }
        entered
    }

    delegate::delegate! {
        to FLASH {
            /// Poll returned `Ready`: the task is done - its slot is held for its
            /// joiner. The `DONE` store and the move happen together under the
            /// engine lock.
            #[call(gate_complete)]
            pub(in crate::flash) fn complete(&self, [ self.state() ], [ self.id ]) -> HeldSlot;
            /// Drop: hold the slot for the joiner iff the task still occupies one
            /// (`RUNNABLE`/`RUNNING`/`RUNNING_NOTIFIED`). `PARKED` and `DONE` hold
            /// none.
            #[call(gate_drop)]
            pub(in crate::flash) fn on_drop(&self, [ self.state() ], [ self.id ]) -> Option<HeldSlot>;
        }
    }
}

impl Wake for TaskGate {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    /// Gets the slot again before the real poll runs, keeping the wake-to-poll
    /// window counted so the clock cannot pass this task. Already-runnable and
    /// done states no-op.
    fn wake_by_ref(self: &Arc<Self>) {
        loop {
            match self.state().load() {
                TaskState::Parked => {
                    match FLASH.gate_wake_parked(self.state(), self.id, self.loc) {
                        WakeOutcome::Resumed => {
                            self.forward();
                            return;
                        }
                        WakeOutcome::NotParked => {}
                    }
                }
                TaskState::Running => {
                    if self
                        .state()
                        .compare_exchange(TaskState::Running, TaskState::RunningNotified)
                    {
                        self.forward();
                        return;
                    }
                }
                TaskState::Runnable | TaskState::RunningNotified => {
                    self.forward();
                    return;
                }
                TaskState::Done => return,
            }
        }
    }
}
