use std::fmt;

use super::{
    FlashInner, Registry,
    entry::{Entry, WaitKind},
    wake::Wake,
};

/// Append diagnostic detail for one parked waiter to `f`. Includes the real
/// async primitive behind `Condvar(CvId)` (recorded by
/// [`FlashInner::describe_cvid`](super::FlashInner::describe_cvid)) and the
/// parked task (id + spawn site). Both are best-effort and absent without
/// tracing or task context.
fn write_waiter_detail(
    f: &mut fmt::Formatter<'_>,
    kind: &WaitKind,
    wake: &Wake,
    reg: &Registry,
) -> fmt::Result {
    if let WaitKind::Condvar(cvid) = kind
        && let Some(d) = reg.cv_desc.get(&cvid.0)
    {
        write!(
            f,
            " prim={:?} created_at={} by {}",
            d.kind,
            d.created_at,
            d.created_on.as_deref().unwrap_or("<unnamed>"),
        )?;
    }
    if let Some((task_id, loc)) = wake.task() {
        write!(f, " task={task_id} spawned_at={loc}")?;
    }
    Ok(())
}

/// Whether a deadline-less waiter pins quiescence now. That is the only case
/// where its parking stack is diagnostic rather than noise (flash tests park
/// hundreds legitimately). One test per waiter class:
///
/// - an async waiter whose task still holds `active_async`: the clock cannot
///   advance past it, and only a signal for this waiter releases it;
/// - a SYNC waiter parked from inside an async poll (its thread is `bridged`):
///   while it waits, every task that thread owes a poll is stranded.
fn pins_quiescence(entry: &Entry, reg: &Registry) -> bool {
    if let Some((task_id, _)) = entry.wake.task() {
        return reg.active_async_holders.contains_key(&task_id);
    }
    entry
        .parked
        .as_ref()
        .is_some_and(|p| reg.bridged.contains(&p.thread))
}

impl FlashInner {
    fn write_sync_holders(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Ok(holders) = self.sync_holders.try_lock() else {
            return Ok(());
        };
        for (key, holder) in &*holders {
            if let Ok(state) = holder.state.try_lock()
                && state.running
            {
                writeln!(
                    f,
                    "  active holder thread={key:?} name={} held_for_real_ns={} resumed_from={}",
                    holder.name.as_deref().unwrap_or("<unnamed>"),
                    self.clock
                        .real_now_nanos()
                        .saturating_sub(state.resumed_at_real_ns),
                    state.resumed_from,
                )?;
            }
        }
        Ok(())
    }
}

/// Diagnostic snapshot of the engine for hang dumps. Lists counters,
/// quiescence pinners, parked waiters (with primitive and task), and recorded
/// engine primitives. Uses `try_lock` so panic/abort dumps never hang on a
/// held `core` lock.
impl fmt::Display for FlashInner {
    /// Diagnostic dump: marks each parked entry that pins the quiescence clock, and
    /// backtraces only print for a pinning waiter when `KITHARA_FLASH_SYNC_BT` was set.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let now = self.clock.now_nanos();
        let Ok(s) = self.core.try_lock() else {
            return write!(
                f,
                "virtual_now_ns={now}; engine core lock held — engine mid-operation"
            );
        };
        writeln!(
            f,
            "virtual_now_ns={now} active={} active_async={} real_io={} pace_anchor={} \
             yielders={} {}",
            s.registry.total_active(),
            s.registry.active_async,
            s.sched.real_io,
            if s.sched.pace_anchor.is_some() {
                "set"
            } else {
                "none"
            },
            s.sched.yielders.len(),
            s.sched.advance_counts,
        )?;
        for (id, loc) in &s.registry.active_async_holders {
            write!(f, "  active_async holder task={id} spawned_at={loc}")?;
            if let Some(task) = s.registry.task_diag.get(id) {
                let diag = &task.diag;
                write!(f, " state={:?} polls={}", diag.state.load(), diag.polls())?;
                if let Some(driver) = diag.driver() {
                    write!(f, " driver={driver:?}")?;
                }
            }
            writeln!(f)?;
        }
        self.write_sync_holders(f)?;
        for ((deadline, id), entry) in &s.sched.timed {
            write!(
                f,
                "  timed id={id:?} kind={:?} deadline_in_ns={}",
                entry.kind,
                deadline.saturating_sub(now),
            )?;
            write_waiter_detail(f, &entry.kind, &entry.wake, &s.registry)?;
            writeln!(f)?;
        }
        for (id, entry) in &s.sched.indef {
            write!(f, "  indef id={id:?} kind={:?}", entry.kind)?;
            write_waiter_detail(f, &entry.kind, &entry.wake, &s.registry)?;
            if let Some(parked) = entry
                .parked
                .as_ref()
                .filter(|_| entry.wake.task().is_none())
            {
                write!(f, " thread={:?}", parked.thread)?;
            }
            let pins = pins_quiescence(entry, &s.registry);
            if pins {
                write!(f, " pins_clock")?;
            }
            writeln!(f)?;
            if let Some(bt) = entry.parked.as_ref().and_then(|p| p.stack.as_ref())
                && pins
            {
                writeln!(f, "    parked at:\n{bt}")?;
            }
        }
        if !s.registry.cv_desc.is_empty() {
            writeln!(f, "  engine primitives ({}):", s.registry.cv_desc.len())?;
            for (cvid, d) in &s.registry.cv_desc {
                writeln!(
                    f,
                    "    cvid={cvid} {:?} created_at={} by {}",
                    d.kind,
                    d.created_at,
                    d.created_on.as_deref().unwrap_or("<unnamed>"),
                )?;
            }
        }
        if !s.registry.bridged.is_empty() {
            writeln!(f, "  bridged={:?}", s.registry.bridged)?;
        }
        if !s.sched.unpark_pending.is_empty() {
            writeln!(f, "  unpark_pending={:?}", s.sched.unpark_pending)?;
        }
        if !s.sched.notify_permits.is_empty() {
            writeln!(f, "  notify_permits={:?}", s.sched.notify_permits)?;
        }
        Ok(())
    }
}
