use std::{panic::Location, sync::atomic::AtomicBool, task::Waker, time::Duration as StdDuration};

use super::{
    Clock, Core, CvDesc, CvId, FlashInner, Registry, WaiterId,
    credit::{AsyncHandle, AsyncKey, HeldSlot, WaitGuard},
    entry::{Entry, ParkRole, Parked, WaitKind},
    gate::TaskGate,
    inner::TaskRecord,
    state::{AtomicTaskState, ParkOutcome, TaskDiag, TaskState, WakeOutcome},
    wake::{Token, Wake},
};
use crate::{
    common::time::Instant as RealInstant,
    flash::{ctx, diag, ids::ThreadKey},
    sync::Arc,
};

pub(crate) mod consts {
    /// How far, in nanoseconds, the paced clock may trail real time when a
    /// deadline is registered: a few OS timer quanta.
    pub(crate) const MAX_PACE_LAG_NANOS: u64 = 50_000_000;
}

struct PreparedCondvarWaiter {
    entry: Entry,
    granted: Arc<AtomicBool>,
    task: Option<u64>,
}

impl PreparedCondvarWaiter {
    fn new(cvid: CvId, waker: Waker) -> Self {
        let granted = Arc::new(AtomicBool::new(false));
        let task = ctx::cur_async();
        let parked = Parked::here();
        let entry = Entry::indef(
            WaitKind::Condvar(cvid),
            Wake::Task {
                waker,
                granted: Arc::clone(&granted),
                task,
            },
            parked,
        );
        Self {
            entry,
            granted,
            task: task.map(|(id, _)| id),
        }
    }
}

impl Registry {
    /// [`Self::account_woken`] for polls woken by their own deadline: they
    /// leave [`Clock::posts`] alone, so pollers alone never owe each other a
    /// stop.
    fn account_poll_woken(&mut self, woken: &[Wake]) {
        for w in woken {
            match w.task().and_then(|(id, _)| self.task_diag.get_mut(&id)) {
                Some(task) => task.grants += 1,
                None => self.active += 1,
            }
            w.mark_granted_under_lock();
        }
    }

    /// Retain each grant in its task record or as an untracked active credit
    /// before publication. Unique async receipts settle their creating owner.
    fn account_woken(&mut self, clock: &Clock, woken: &[Wake]) {
        if !woken.is_empty() {
            clock.post();
        }
        self.account_poll_woken(woken);
    }

    fn fresh_cv(&mut self) -> CvId {
        let id = self.next_cv;
        self.next_cv += 1;
        CvId(id)
    }

    fn fresh_id(&mut self) -> WaiterId {
        let id = self.next_id;
        self.next_id += 1;
        WaiterId(id)
    }

    /// Async slots that genuinely pin quiescence. A counted task normally does:
    /// its poll is queued and the clock must not jump past it. The exception is
    /// a task STRANDED behind a bridged wait — `Runnable` on a runtime with one
    /// poller, that poller blocked on the engine mid-poll. Nothing can move
    /// such a task, so counting it deadlocks the engine: the blocking wait's
    /// deadline is only reached by an advance the task forbids, and the poll
    /// that would clear it only runs once that wait returns. Counted by
    /// subtraction from `active_async`, so a holder map that ever fell behind
    /// the counter errs toward pinning.
    fn pinning_async(&self) -> usize {
        if self.active_async == 0 || self.bridged.is_empty() {
            return self.active_async;
        }
        let stranded = self
            .active_async_holders
            .keys()
            .filter(|id| {
                self.task_diag
                    .get(id)
                    .is_some_and(|task| task.diag.stranded_behind(&self.bridged))
            })
            .count();
        self.active_async.saturating_sub(stranded)
    }

    fn pinning_grants(&self) -> usize {
        self.task_diag
            .iter()
            .filter(|(id, task)| {
                task.grants != 0
                    && !task.diag.grants_unpollable_behind(
                        &self.bridged,
                        self.active_async_holders.contains_key(*id),
                    )
            })
            .map(|(_, task)| task.grants)
            .sum()
    }

    pub(super) fn remove_settled_task(&mut self, id: u64) {
        if self
            .task_diag
            .get(&id)
            .is_some_and(|task| task.grants == 0 && task.diag.state.load() == TaskState::Done)
        {
            self.task_diag.remove(&id);
        }
    }

    /// All retained credits, including grants whose owners are unpollable.
    pub(super) fn total_active(&self) -> usize {
        self.active
            + self
                .task_diag
                .values()
                .map(|task| task.grants)
                .sum::<usize>()
    }
}

/// Result of an advance attempt: the wakes to fire after releasing the `core`
/// lock via [`WakeBatch::fire`]. `#[must_use]`: a dropped batch is a lost wakeup.
#[must_use]
pub(crate) struct WakeBatch(Vec<Wake>);

impl WakeBatch {
    /// Fire the wakes after the `core` lock is released. Firing is immediate:
    /// the advance chain runs at full virtual speed.
    pub(crate) fn fire(self) {
        for w in self.0 {
            w.fire();
        }
    }
}

impl Core {
    /// Where the next advance lands: the earliest deadline when paced or when
    /// a yielder waits for whatever comes due first, else the first one that
    /// owes a stop, else the earliest. `None` when nothing is timed.
    fn advance_target(&self, paced: bool, posts: u64) -> Option<u64> {
        let (&(earliest, _), _) = self.sched.timed.iter().next()?;
        if paced || !self.sched.yielders.is_empty() {
            return Some(earliest);
        }
        let owed = self
            .sched
            .timed
            .iter()
            .find(|(_, e)| e.role.owes_stop(posts))
            .map(|(&(deadline, _), _)| deadline);
        Some(owed.unwrap_or(earliest))
    }

    /// Bounds how far the paced clock may trail real time when a deadline is
    /// registered. A timer's overshoot carries to the next deadline, which is
    /// what keeps short timers at real pace where the OS sleeps in coarse
    /// quanta; real time banked beyond that — an op in flight long before the
    /// deadline existed — would let the deadline fire that much early.
    fn bound_pace_lag(&mut self, clock: &Clock) {
        let Some((real, virt)) = self.sched.pace_anchor else {
            return;
        };
        let now = clock.now_nanos();
        let elapsed = u64::try_from(real.elapsed().as_nanos()).unwrap_or(u64::MAX);
        if elapsed.saturating_sub(now.saturating_sub(virt)) <= consts::MAX_PACE_LAG_NANOS {
            return;
        }
        if let Some(real) =
            RealInstant::now().checked_sub(StdDuration::from_nanos(consts::MAX_PACE_LAG_NANOS))
        {
            self.sched.pace_anchor = Some((real, now));
        }
    }

    /// Real nanoseconds the deadline `min` still owes while an op is in flight.
    fn pace_owed(&self, min: u64) -> u64 {
        self.sched.pace_anchor.map_or(0, |(real, virt)| {
            let elapsed = u64::try_from(real.elapsed().as_nanos()).unwrap_or(u64::MAX);
            min.saturating_sub(virt).saturating_sub(elapsed)
        })
    }

    /// No `pinning_async` veto: a paced target exists only while a real I/O op is in flight, where
    /// the pin must not suppress it (see `try_advance`).
    pub(super) fn pace_target(&self, _clock: &Clock) -> Option<StdDuration> {
        if self.registry.active != 0 || self.registry.pinning_grants() != 0 {
            return None;
        }
        if self.sched.real_io == 0 {
            return None;
        }
        self.sched.pace_anchor?;
        let (&(min, _), _) = self.sched.timed.iter().next()?;
        Some(StdDuration::from_nanos(self.pace_owed(min)))
    }

    /// Decrement the async slot count under a held `core` lock and return the
    /// advance the quiescent edge may unblock. The caller fires it after
    /// releasing the lock.
    fn release_async(&mut self, clock: &Clock) -> WakeBatch {
        debug_assert!(
            self.registry.active_async > 0,
            "async release without a matching acquire"
        );
        self.registry.active_async -= 1;
        self.try_advance(clock)
    }

    /// Pop every timed waiter due at `min` plus all yielders and account
    /// them. Polls woken by their own deadline are accounted apart so they
    /// leave [`Clock::posts`] alone.
    fn release_due(&mut self, clock: &Clock, min: u64) -> Vec<Wake> {
        let mut woken: Vec<Wake> = Vec::new();
        let mut polls: Vec<Wake> = Vec::new();
        while let Some((&(d, _), _)) = self.sched.timed.iter().next() {
            if d > min {
                break;
            }
            if let Some((_, entry)) = self.sched.timed.pop_first() {
                match entry.role {
                    ParkRole::Poll(_) => polls.push(entry.wake),
                    ParkRole::Deadline | ParkRole::Backstop => woken.push(entry.wake),
                }
            }
        }
        woken.extend(std::mem::take(&mut self.sched.yielders).into_values());
        self.registry.account_woken(clock, &woken);
        self.registry.account_poll_woken(&polls);
        woken.extend(polls);
        woken
    }

    /// Drain eligible grants while holding core; each batch removes waiters.
    /// Unpollable grants retain credit without preventing a bridge deadline.
    /// The caller fires the accumulated wakes only after unlocking.
    pub(super) fn try_advance(&mut self, clock: &Clock) -> WakeBatch {
        let WakeBatch(mut woken) = self.try_advance_once(clock);
        if woken.is_empty() {
            return WakeBatch(woken);
        }
        loop {
            let WakeBatch(next) = self.try_advance_once(clock);
            if next.is_empty() {
                return WakeBatch(woken);
            }
            woken.extend(next);
        }
    }

    /// Releases yielders immediately when timed parks are only edge backstops.
    /// Otherwise advances to the next owed stop, waking its waiting yielders too.
    /// Ordinary sleeps owe a stop; a gate poll owes one once something it may
    /// observe happened after it last checked ([`ParkRole::Poll`]). A yielder
    /// beside a poll is not released in place: it waits for the poll's
    /// deadline, which is where the work it yields to becomes visible.
    fn try_advance_once(&mut self, clock: &Clock) -> WakeBatch {
        let paced = self.sched.real_io != 0 && self.sched.pace_anchor.is_some();
        if self.registry.active != 0
            || (!paced && self.registry.pinning_async() != 0)
            || self.registry.pinning_grants() != 0
        {
            self.sched.advance_counts.blocked += 1;
            return WakeBatch(Vec::new());
        }
        if !self.sched.yielders.is_empty()
            && self
                .sched
                .timed
                .values()
                .all(|e| e.role == ParkRole::Backstop)
        {
            let woken: Vec<Wake> = std::mem::take(&mut self.sched.yielders)
                .into_values()
                .collect();
            self.sched.advance_counts.yield_releases += 1;
            self.registry.account_woken(clock, &woken);
            return WakeBatch(woken);
        }
        let Some(min) = self.advance_target(paced, clock.posts()) else {
            self.sched.advance_counts.no_deadline += 1;
            return WakeBatch(Vec::new());
        };
        if paced {
            if self.pace_owed(min) > 0 {
                if let Some(t) = &self.sched.pacer_wake
                    && t.id() != std::thread::current().id()
                {
                    t.unpark();
                }
                self.sched.advance_counts.paced_wait += 1;
                return WakeBatch(Vec::new());
            }
        }
        debug_assert!(
            min >= clock.now_nanos(),
            "virtual clock must not move backward"
        );
        clock.store(min);
        self.sched.advance_counts.advances += 1;
        #[cfg(test)]
        self.sched.advance_log.push(min);
        WakeBatch(self.release_due(clock, min))
    }
}

/// Sync OS-thread wait surface: id mint, parks, sleep, unpark and the
/// cooperative sync yield.
impl FlashInner {
    /// Record the provenance of an engine-backed primitive (its kind + creation
    /// site) under its `cvid`, so the hang dump can label that primitive's parked
    /// waiters. A no-op unless sync tracing is on ([`diag::trace_enabled`]) — the
    /// `bool` check happens BEFORE the `core` lock, so primitive constructors can
    /// call this unconditionally right after [`Self::next_condvar_id`] for ~zero
    /// cost when tracing is off.
    pub(in crate::flash) fn describe_cvid(
        &self,
        cvid: CvId,
        kind: diag::PrimKind,
        loc: &'static Location<'static>,
    ) {
        if !diag::trace_enabled() {
            return;
        }
        let created_on = std::thread::current().name().map(str::to_owned);
        self.core.lock().registry.cv_desc.insert(
            cvid.0,
            CvDesc {
                kind,
                created_on,
                created_at: loc,
            },
        );
    }

    /// Allocate a fresh condvar id (one per [`crate::sync::Condvar`] under sim).
    pub(in crate::flash) fn next_condvar_id(&self) -> CvId {
        self.core.lock().registry.fresh_cv()
    }

    /// Test-harness convenience: park for `Duration` from the current virtual
    /// instant. Reads the clock under the `core` lock and registers the deadline
    /// in the SAME critical section, so no advance can slip between read and
    /// insert. Production parks use [`FlashInner::park_timed_unparkable`];
    /// condvar waits use the `register_*` API.
    #[cfg(test)]
    pub(in crate::flash) fn park_for(&self, d: crate::flash::Duration) {
        let delta = crate::flash::duration_to_nanos(d);
        let token = Token::new();
        let mut s = self.core.lock();
        let wait = self.enter_wait_locked(&mut s);
        let deadline = self.clock.now_nanos().saturating_add(delta);
        let id = s.registry.fresh_id();
        s.bound_pace_lag(&self.clock);
        s.sched.timed.insert(
            (deadline, id),
            Entry::timed(WaitKind::Timed, Wake::Sync(Arc::clone(&token))),
        );
        let adv = s.try_advance(&self.clock);
        drop(s);
        adv.fire();
        token.wait();
        wait.mark_running();
    }

    /// Unparkable thread park: block until the virtual clock reaches `now + d` OR
    /// [`FlashInner::unpark`] targets `thread_id`. Computes the deadline and
    /// registers the entry + `active -= 1` in ONE `core` hold, so no advance can
    /// slip between reading the clock and inserting. A pending `unpark` (one that
    /// arrived while this thread was running) is consumed here and returns
    /// immediately without parking or touching `active`.
    ///
    /// If a wake already landed before parking, returns without touching credit accounting, since
    /// the thread never entered a wait.
    pub(in crate::flash) fn park_timed_unparkable(
        &self,
        d: crate::flash::Duration,
        thread_id: ThreadKey,
        role: ParkRole,
    ) {
        let delta = crate::flash::duration_to_nanos(d);
        let token = Token::new();
        let mut s = self.core.lock();
        if s.sched.unpark_pending.remove(&thread_id) {
            return;
        }
        let wait = self.enter_wait_locked(&mut s);
        let deadline = self.clock.now_nanos().saturating_add(delta);
        let id = s.registry.fresh_id();
        if role == ParkRole::Deadline {
            s.bound_pace_lag(&self.clock);
        }
        s.sched.timed.insert(
            (deadline, id),
            Entry::with_role(
                WaitKind::Thread(thread_id),
                Wake::Sync(Arc::clone(&token)),
                role,
            ),
        );
        let adv = s.try_advance(&self.clock);
        drop(s);
        adv.fire();
        token.wait();
        wait.resume();
    }

    /// Virtual `thread::sleep`: block until the virtual clock reaches `now + d`. A
    /// pure timed waiter ([`WaitKind::Timed`]) — woken SOLELY by the engine crossing
    /// its deadline, never by an `unpark` (a `thread::sleep` cannot be cut short,
    /// unlike [`FlashInner::park_timed_unparkable`]). Computes the deadline and
    /// registers the entry + accounts the wait in ONE `core` hold, so no advance
    /// can slip between reading the clock and inserting. Same accounting as
    /// `park_for` — the firer `active += 1`'s the woken entry,
    /// [`FlashInner::resume_after_wait`] settles it.
    pub(in crate::flash) fn sleep_timed(&self, d: crate::flash::Duration) {
        let delta = crate::flash::duration_to_nanos(d);
        let token = Token::new();
        let mut s = self.core.lock();
        let wait = self.enter_wait_locked(&mut s);
        let deadline = self.clock.now_nanos().saturating_add(delta);
        let id = s.registry.fresh_id();
        s.bound_pace_lag(&self.clock);
        s.sched.timed.insert(
            (deadline, id),
            Entry::timed(WaitKind::Timed, Wake::Sync(Arc::clone(&token))),
        );
        let adv = s.try_advance(&self.clock);
        drop(s);
        adv.fire();
        token.wait();
        wait.resume();
    }

    /// Wake a thread parked in [`FlashInner::park_timed_unparkable`]. If it is
    /// currently parked, remove its timed entry, `active += 1`, and fire its
    /// token after releasing the `core` lock. If it is not parked, set
    /// `unpark_pending` so its next park returns at once (mirrors std `unpark`'s
    /// one-token semantics).
    pub(in crate::flash) fn unpark(&self, thread_id: ThreadKey) {
        let mut s = self.core.lock();
        let key = s
            .sched
            .timed
            .iter()
            .find(|(_, e)| e.kind == WaitKind::Thread(thread_id))
            .map(|(&k, _)| k);
        if let Some(key) = key
            && let Some(entry) = s.sched.timed.remove(&key)
        {
            s.registry
                .account_woken(&self.clock, std::slice::from_ref(&entry.wake));
            drop(s);
            entry.wake.fire();
            return;
        }
        s.sched.unpark_pending.insert(thread_id);
    }

    /// Sim cooperative yield (`thread::yield_now` under `flash`). A busy-poll loop
    /// that calls this RELINQUISHES the engine: it parks as a yield-waiter (dropping
    /// its `active` credit) so the virtual clock can advance past it, and is woken on
    /// the next clock advance to re-check. Without this a spin loop holds
    /// `active != 0` forever, freezing the very clock it polls against — a livelock
    /// (the loop waits for time its own spinning prevents from advancing). Falls
    /// back to a real OS yield ONLY when nothing could ever wake it (no timed
    /// waiter), so a sibling's pure-CPU progress is never blocked behind a wait that
    /// can never fire. Accounting mirrors [`FlashInner::park_timed_unparkable`]:
    /// `enter_wait_locked` drops the credit, the firer re-adds `active`, and the
    /// woken thread `mark_running`s.
    pub(in crate::flash) fn yield_until_advance(&self) {
        let token = Token::new();
        let mut s = self.core.lock();
        if s.sched.timed.is_empty() {
            drop(s);
            std::thread::yield_now();
            return;
        }
        let wait = self.enter_wait_locked(&mut s);
        let id = s.registry.fresh_id();
        s.sched.yielders.insert(id, Wake::Sync(Arc::clone(&token)));
        let adv = s.try_advance(&self.clock);
        drop(s);
        adv.fire();
        token.wait();
        wait.resume();
    }
}

/// Async-yield and condvar waiter surface: registers plus the condvar signal.
impl FlashInner {
    /// Register a TIMED condvar waiter (woken by the deadline OR a signal for
    /// `cvid`). The caller holds the DOMAIN guard when calling this (lock order
    /// domain -> core). Accounts the wait via
    /// [`enter_wait_locked`](FlashInner::enter_wait_locked), evaluates the
    /// advance rule, and returns the token to block on plus the advance-due
    /// tokens the caller must fire AFTER releasing the domain guard, plus the
    /// [`WaitGuard`] the caller consumes (`resume()`) once `token.wait()`
    /// returns — the condvar bracket spans modules, so the obligation travels
    /// in the return tuple into the wrapper's off-lock closure.
    pub(in crate::flash) fn register_condvar_timed(
        &self,
        deadline_nanos: u64,
        cvid: CvId,
    ) -> (Arc<Token>, WakeBatch, WaitGuard<'_>) {
        let token = Token::new();
        let mut s = self.core.lock();
        let wait = self.enter_wait_locked(&mut s);
        let deadline_nanos = deadline_nanos.max(self.clock.now_nanos());
        let id = s.registry.fresh_id();
        s.bound_pace_lag(&self.clock);
        s.sched.timed.insert(
            (deadline_nanos, id),
            Entry::timed(WaitKind::Condvar(cvid), Wake::Sync(Arc::clone(&token))),
        );
        let adv = s.try_advance(&self.clock);
        drop(s);
        (token, adv, wait)
    }

    /// Register an UNTIMED condvar waiter (no deadline; woken only by a signal for
    /// `cvid`). Same return shape and accounting as [`FlashInner::register_condvar_timed`].
    pub(in crate::flash) fn register_condvar_untimed(
        &self,
        cvid: CvId,
    ) -> (Arc<Token>, WakeBatch, WaitGuard<'_>) {
        let token = Token::new();
        let parked = Parked::here();
        let mut s = self.core.lock();
        let wait = self.enter_wait_locked(&mut s);
        let id = s.registry.fresh_id();
        s.sched.indef.insert(
            id,
            Entry::indef(
                WaitKind::Condvar(cvid),
                Wake::Sync(Arc::clone(&token)),
                parked,
            ),
        );
        let adv = s.try_advance(&self.clock);
        drop(s);
        (token, adv, wait)
    }

    /// Register a yield waiter and return its receipt plus the wakes to fire
    /// after unlocking. A grant retains one active credit until consume/drop;
    /// the task's separate async slot belongs to its gate.
    pub(in crate::flash) fn register_yield_async(&self, waker: Waker) -> (AsyncHandle, WakeBatch) {
        let granted = Arc::new(AtomicBool::new(false));
        let task = ctx::cur_async();
        let mut s = self.core.lock();
        let id = s.registry.fresh_id();
        s.sched.yielders.insert(
            id,
            Wake::Task {
                waker,
                granted: Arc::clone(&granted),
                task,
            },
        );
        let adv = s.try_advance(&self.clock);
        drop(s);
        (
            AsyncHandle {
                owner: self.pacer.owner(),
                granted,
                key: AsyncKey::Yield(id),
                task: task.map(|(id, _)| id),
            },
            adv,
        )
    }

    /// Wake condvar waiters for `cvid`: `all == true` wakes every matching waiter
    /// (`notify_all`), `all == false` wakes at most one (`notify_one`). Scans BOTH
    /// `timed` and `indef`, removes each woken entry, `active += 1` per woken
    /// entry, and fires their tokens after releasing the `core` lock.
    pub(in crate::flash) fn signal_condvar(&self, cvid: CvId, all: bool) {
        self.signal_cvid_waiters(cvid, all, true);
    }
}

/// Async sleep/notify waiter registers.
impl FlashInner {
    /// Register an UNTIMED async `Notify` waiter for `cvid`, OR consume a stored
    /// permit. Returns `(handle, to_wake)`; `handle` is `None` when a permit was
    /// waiting (the caller resolves at once without parking).
    pub(in crate::flash) fn register_notify_async(
        &self,
        cvid: CvId,
        waker: Waker,
    ) -> (Option<AsyncHandle>, WakeBatch) {
        let prepared = PreparedCondvarWaiter::new(cvid, waker);
        let mut s = self.core.lock();
        if s.sched.notify_permits.remove(&cvid) {
            return (None, WakeBatch(Vec::new()));
        }
        let (id, adv) = self.insert_indef_entry(&mut s, prepared.entry);
        drop(s);
        (
            Some(self.indef_async_handle(id, prepared.granted, prepared.task)),
            adv,
        )
    }

    /// Register a sleep relative to the clock read under core, so its deadline
    /// cannot fall below the clock. Its handle removes an ungranted waiter on
    /// drop or settles the retained active credit after grant.
    pub(in crate::flash) fn register_sleep_async(
        &self,
        delta_nanos: u64,
        waker: Waker,
    ) -> (AsyncHandle, WakeBatch) {
        let granted = Arc::new(AtomicBool::new(false));
        let task = ctx::cur_async();
        let mut s = self.core.lock();
        let deadline_nanos = self.clock.now_nanos().saturating_add(delta_nanos);
        let id = s.registry.fresh_id();
        let key = (deadline_nanos, id);
        s.bound_pace_lag(&self.clock);
        s.sched.timed.insert(
            key,
            Entry::timed(
                WaitKind::Timed,
                Wake::Task {
                    waker,
                    granted: Arc::clone(&granted),
                    task,
                },
            ),
        );
        let adv = s.try_advance(&self.clock);
        drop(s);
        (
            AsyncHandle {
                owner: self.pacer.owner(),
                granted,
                key: AsyncKey::Timed(key),
                task: task.map(|(id, _)| id),
            },
            adv,
        )
    }
}

/// Async task slot accounting: the spawn-time acquire plus the gate FSM
/// transitions coupled to the counter under the `core` lock.
impl FlashInner {
    /// Acquire a Runnable task slot and install its canonical grant record.
    /// The gate shares diagnostics with that record, which remains after Done
    /// until its final grant receipt settles.
    pub(in crate::flash) fn async_acquire(&self, loc: &'static Location<'static>) -> Arc<TaskGate> {
        let mut s = self.core.lock();
        let id = s.registry.next_task_id;
        s.registry.next_task_id += 1;
        s.registry.active_async += 1;
        s.registry.active_async_holders.insert(id, loc);
        let gate = TaskGate::new(id, loc, Arc::new(TaskDiag::default()));
        s.registry.task_diag.insert(
            id,
            TaskRecord {
                diag: gate.diag(),
                grants: 0,
            },
        );
        gate
    }

    /// Gate completion under the `core` lock: mark `Done` and move the slot into
    /// a [`HeldSlot`] for the task's joiner, atomically (the counterpart of
    /// [`FlashInner::gate_park`]'s release arm for a poll that returned Ready).
    pub(super) fn gate_complete(&self, state: &AtomicTaskState, id: u64) -> HeldSlot {
        let mut s = self.core.lock();
        state.store(TaskState::Done);
        s.registry.remove_settled_task(id);
        s.hold_async(id)
    }

    /// Gate drop under the `core` lock: swap to `Done`; the slot, iff the task
    /// still held one (its prior state was counted — `Runnable`/`Running`/
    /// `RunningNotified`), moves into a [`HeldSlot`] for the task's joiner.
    pub(super) fn gate_drop(&self, state: &AtomicTaskState, id: u64) -> Option<HeldSlot> {
        let mut s = self.core.lock();
        let previous = state.swap(TaskState::Done);
        s.registry.remove_settled_task(id);
        match previous {
            TaskState::Runnable | TaskState::Running | TaskState::RunningNotified => {
                Some(s.hold_async(id))
            }
            TaskState::Parked | TaskState::Done => None,
        }
    }

    /// Gate park under the `core` lock: atomically CAS `Running`→`Parked` and release
    /// the async slot, or — a wake landed mid-poll, so the state is `RunningNotified`
    /// and the CAS fails ([`ParkOutcome::WokenMidPoll`]) — store `Runnable`, keeping
    /// the slot for the re-poll the wake already scheduled. Holding the lock across
    /// the CAS and the counter update is what closes the wake→poll race: a concurrent
    /// [`FlashInner::gate_wake_parked`] acquire can no longer interleave between a
    /// lock-free CAS and a separately-locked release, which would leave a re-runnable
    /// task uncounted and over-release on its next park. Returns the fully-handled
    /// outcome (callers need no further action on either arm).
    pub(super) fn gate_park(&self, state: &AtomicTaskState, id: u64) -> ParkOutcome {
        let mut s = self.core.lock();
        if state.compare_exchange(TaskState::Running, TaskState::Parked) {
            s.registry.active_async_holders.remove(&id);
            let adv = s.release_async(&self.clock);
            drop(s);
            adv.fire();
            ParkOutcome::Parked
        } else {
            state.store(TaskState::Runnable);
            ParkOutcome::WokenMidPoll
        }
    }

    /// Wake a PARKED gate under the `core` lock: CAS `Parked`→`Runnable` and acquire
    /// the slot atomically. Returns [`WakeOutcome::Resumed`] when it transitioned
    /// (the caller then forwards the runtime waker), [`WakeOutcome::NotParked`] if
    /// the state was not `Parked` (the caller's wake loop re-reads and handles the
    /// current state lock-free). Coupling the acquire to the CAS under the lock is
    /// the counterpart to [`FlashInner::gate_park`]'s release.
    pub(super) fn gate_wake_parked(
        &self,
        state: &AtomicTaskState,
        id: u64,
        loc: &'static Location<'static>,
    ) -> WakeOutcome {
        let mut s = self.core.lock();
        if state.compare_exchange(TaskState::Parked, TaskState::Runnable) {
            self.clock.post();
            s.registry.active_async += 1;
            s.registry.active_async_holders.insert(id, loc);
            WakeOutcome::Resumed
        } else {
            WakeOutcome::NotParked
        }
    }
}

/// Async waiter registration plus the notify/channel signal surface.
impl FlashInner {
    fn indef_async_handle(
        &self,
        id: WaiterId,
        granted: Arc<AtomicBool>,
        task: Option<u64>,
    ) -> AsyncHandle {
        AsyncHandle {
            owner: self.pacer.owner(),
            granted,
            key: AsyncKey::Indef(id),
            task,
        }
    }

    /// Insert an untimed entry under an already-held `core` lock, then try an advance.
    fn insert_indef_entry(&self, s: &mut Core, entry: Entry) -> (WaiterId, WakeBatch) {
        let id = s.registry.fresh_id();
        s.sched.indef.insert(id, entry);
        let adv = s.try_advance(&self.clock);
        (id, adv)
    }

    /// Register an UNTIMED async channel waiter for `cvid`. Unlike
    /// [`FlashInner::register_notify_async`] this NEVER consumes a permit: a sim
    /// channel (`tokio::sync::mpsc`/`oneshot`) holds its own queue as the source of
    /// truth, so the engine waiter is a pure wakeup with no permit bookkeeping. The
    /// caller must register WHILE holding the channel's own queue lock so a
    /// concurrent producer cannot signal-with-no-waiter between the empty-check and
    /// the park (no lost wakeup). Returns `(handle, advance)`; fire the advance
    /// after dropping the queue lock.
    pub(in crate::flash) fn register_channel_async(
        &self,
        cvid: CvId,
        waker: Waker,
    ) -> (AsyncHandle, WakeBatch) {
        let prepared = PreparedCondvarWaiter::new(cvid, waker);
        let mut s = self.core.lock();
        let (id, adv) = self.insert_indef_entry(&mut s, prepared.entry);
        drop(s);
        (
            self.indef_async_handle(id, prepared.granted, prepared.task),
            adv,
        )
    }

    /// Signal a sim channel `cvid`: wake one (`all == false`) or every
    /// (`all == true`) parked waiter. Unlike [`FlashInner::signal_notify`] it stores
    /// NO permit when none is parked — the channel's queue already holds the
    /// produced item (or the closed flag), and the next receiver/sender poll
    /// re-checks that queue (or the live-count) directly, so a missed signal is
    /// harmless. `all` is for the close edges (a dropped receiver wakes every
    /// blocked sender; a dropped last sender wakes the receiver).
    pub(in crate::flash) fn signal_channel(&self, cvid: CvId, all: bool) {
        self.signal_cvid_waiters(cvid, all, false);
    }

    /// Wake waiters keyed by `cvid`. When `scan_timed`, scans both `timed` and
    /// `indef` (condvar); otherwise only `indef` (channel). Accounts woken
    /// entries and fires off-lock.
    fn signal_cvid_waiters(&self, cvid: CvId, all: bool, scan_timed: bool) {
        let mut s = self.core.lock();
        if scan_timed {
            if s.sched.timed.is_empty() && s.sched.indef.is_empty() {
                return;
            }
        } else if s.sched.indef.is_empty() {
            return;
        }
        if !all {
            let Some(entry) = s.take_one_cvid_waiter(cvid, scan_timed) else {
                return;
            };
            s.registry
                .account_woken(&self.clock, std::slice::from_ref(&entry.wake));
            drop(s);
            entry.wake.fire();
            return;
        }
        let woken = s.take_all_cvid_waiters(cvid, scan_timed);
        if woken.is_empty() {
            return;
        }
        s.registry.account_woken(&self.clock, &woken);
        drop(s);
        for w in woken {
            w.fire();
        }
    }

    /// Signal an async `Notify` for `cvid`: wake at most one waiter; if none are
    /// parked, store a permit so the next `notified()` resolves at once (tokio
    /// `notify_one` semantics).
    pub(in crate::flash) fn signal_notify(&self, cvid: CvId) {
        let mut s = self.core.lock();
        let woken_key = s
            .sched
            .indef
            .iter()
            .find(|(_, e)| e.kind == WaitKind::Condvar(cvid))
            .map(|(&k, _)| k);
        let mut woken: Vec<Wake> = Vec::new();
        if let Some(key) = woken_key
            && let Some(entry) = s.sched.indef.remove(&key)
        {
            woken.push(entry.wake);
        }
        if woken.is_empty() {
            s.sched.notify_permits.insert(cvid);
        } else {
            s.registry.account_woken(&self.clock, &woken);
        }
        drop(s);
        for t in woken {
            t.fire();
        }
    }
}

impl Core {
    /// Remove every `WaitKind::Condvar(cvid)` waiter. When `scan_timed`, drains
    /// matching `timed` entries before `indef`.
    fn take_all_cvid_waiters(&mut self, cvid: CvId, scan_timed: bool) -> Vec<Wake> {
        let timed_keys: Vec<(u64, WaiterId)> = if scan_timed {
            self.sched
                .timed
                .iter()
                .filter(|(_, e)| e.kind == WaitKind::Condvar(cvid))
                .map(|(&k, _)| k)
                .collect()
        } else {
            Vec::new()
        };
        let indef_keys: Vec<WaiterId> = self
            .sched
            .indef
            .iter()
            .filter(|(_, e)| e.kind == WaitKind::Condvar(cvid))
            .map(|(&k, _)| k)
            .collect();
        let mut woken: Vec<Wake> = Vec::with_capacity(timed_keys.len() + indef_keys.len());
        for key in timed_keys {
            if let Some(entry) = self.sched.timed.remove(&key) {
                woken.push(entry.wake);
            }
        }
        for key in indef_keys {
            if let Some(entry) = self.sched.indef.remove(&key) {
                woken.push(entry.wake);
            }
        }
        woken
    }

    /// Remove one `WaitKind::Condvar(cvid)` waiter. When `scan_timed`, prefers
    /// `timed` over `indef`.
    fn take_one_cvid_waiter(&mut self, cvid: CvId, scan_timed: bool) -> Option<Entry> {
        if scan_timed {
            self.sched
                .timed
                .iter()
                .find(|(_, e)| e.kind == WaitKind::Condvar(cvid))
                .map(|(&k, _)| k)
                .and_then(|key| self.sched.timed.remove(&key))
                .or_else(|| self.take_one_cvid_waiter(cvid, false))
        } else {
            self.sched
                .indef
                .iter()
                .find(|(_, e)| e.kind == WaitKind::Condvar(cvid))
                .map(|(&k, _)| k)
                .and_then(|key| self.sched.indef.remove(&key))
        }
    }
}

/// Test-only coordinator that holds a RUNNING slot in `active` for its lifetime,
/// so the engine cannot advance until it is dropped. The harness uses it to
/// batch many waiters: hold it, let every worker register + park (each park
/// bootstraps to `Parked` without touching `active`), then drop it as the single
/// `active -> 0` edge so the advance sees the full multiset at once.
///
/// Production has NO coordinator: a real root bootstraps lazily on its first
/// wrapped wait. This exists only to make the harness's deliberately-batched
/// scenarios deterministic; it is the test-side stand-in for the old explicit
/// `register_participant`. Borrows its engine instance, so it works on local
/// instances too.
#[cfg(test)]
#[must_use]
pub(crate) struct TestHold<'a> {
    flash: &'a FlashInner,
}

/// The async counterpart: a task occupying its `active_async` slot across an
/// await, the way one mid-flight over a real I/O op does. Production acquires
/// the slot through the spawn gate, which is wired to the process engine, so a
/// pure-scheduler test on a LOCAL instance has no other way to express a held
/// slot.
#[cfg(test)]
#[must_use]
pub(crate) struct TestHoldAsync<'a> {
    flash: &'a FlashInner,
}

#[cfg(test)]
impl FlashInner {
    pub(in crate::flash) fn advance_log(&self) -> Vec<u64> {
        self.core.lock().sched.advance_log.clone()
    }

    /// Test-only: number of currently parked cooperative-yield waiters.
    pub(in crate::flash) fn diag_yield_count(&self) -> usize {
        self.core.lock().sched.yielders.len()
    }

    /// Test-only: number of currently parked untimed waiters.
    pub(in crate::flash) fn indef_count(&self) -> usize {
        self.core.lock().sched.indef.len()
    }

    pub(in crate::flash) fn test_hold(&self) -> TestHold<'_> {
        self.core.lock().registry.active += 1;
        TestHold { flash: self }
    }

    pub(in crate::flash) fn test_hold_async(&self) -> TestHoldAsync<'_> {
        self.core.lock().registry.active_async += 1;
        TestHoldAsync { flash: self }
    }

    /// Test-only: number of currently parked timed waiters.
    pub(in crate::flash) fn timed_count(&self) -> usize {
        self.core.lock().sched.timed.len()
    }

    delegate::delegate! {
        to self.core {
            /// Test-only: retained credits, including stranded task grants.
            #[expr($.registry.total_active())]
            #[call(lock)]
            pub(in crate::flash) fn active_count(&self) -> usize;
            /// Test-only: number of async tasks the engine currently counts as
            /// non-quiescent (runnable or running). A task woken but not yet re-polled MUST
            /// be counted here, or the clock can advance past it.
            #[expr($.registry.active_async)]
            #[call(lock)]
            pub(in crate::flash) fn async_active_count(&self) -> usize;
        }
    }
}

#[cfg(test)]
impl Drop for TestHold<'_> {
    fn drop(&mut self) {
        let mut s = self.flash.core.lock();
        debug_assert!(s.registry.active > 0, "TestHold drop without matching hold");
        s.registry.active -= 1;
        let adv = s.try_advance(&self.flash.clock);
        drop(s);
        adv.fire();
    }
}

#[cfg(test)]
impl Drop for TestHoldAsync<'_> {
    fn drop(&mut self) {
        let mut s = self.flash.core.lock();
        debug_assert!(
            s.registry.active_async > 0,
            "TestHoldAsync drop without matching hold"
        );
        s.registry.active_async -= 1;
        let adv = s.try_advance(&self.flash.clock);
        drop(s);
        adv.fire();
    }
}
