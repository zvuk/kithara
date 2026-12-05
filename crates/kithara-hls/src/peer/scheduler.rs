use std::{
    mem,
    pin::Pin,
    task::{Context, Poll, ready},
};

use kithara_bufpool::HasPool;
use kithara_download::FetchCmd;
use kithara_platform::{LaneTask, SerialLane, sync::Arc};

use crate::{stream::HlsCoord, variant::PlanCtx};

struct AcquiredBatch {
    turns: SessionTurns,
    commands: Vec<FetchCmd>,
    lane: SerialLane,
}

impl Drop for AcquiredBatch {
    /// An uncollected result may be dropped on a reader or runtime thread; its commands
    /// own resource writers and must be released on the lane.
    fn drop(&mut self) {
        if !self.commands.is_empty() {
            let commands = mem::take(&mut self.commands);
            drop(self.lane.spawn(move || drop(commands)));
        }
    }
}

struct Acquisition {
    generation: u64,
    task: LaneTask<AcquiredBatch>,
}

#[derive(Default)]
pub(super) struct Dispatch {
    turns: SessionTurns,
    acquisition: Option<Acquisition>,
    quiet_at: Option<u64>,
}

impl Dispatch {
    pub(super) fn poll<S>(
        &mut self,
        cx: &mut Context<'_>,
        coord: &Arc<HlsCoord<S>>,
        ctx: PlanCtx<S>,
        budget: usize,
    ) -> Poll<Option<Vec<FetchCmd>>>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        // The registry owns the priority queue even if capacity fell while
        // acquisition was running. Capacity limits only new acquisitions here.
        if let Some(batch) = ready!(self.collect(cx)) {
            return Poll::Ready(Some(batch));
        }
        let generation = coord.dispatch_generation();
        if budget == 0 || self.quiet_at == Some(generation) {
            return Poll::Pending;
        }

        let mut turns = mem::take(&mut self.turns);
        let owner = Arc::clone(coord);
        kithara_test_utils::kithara::probe_event!(acquisition_queued);
        let lane = ctx.lane.clone();
        let task = lane.spawn(move || {
            let mut commands = if owner.cancel.is_cancelled() {
                Vec::new()
            } else {
                turns.dispatch(&owner, &ctx, budget)
            };
            if owner.cancel.is_cancelled() {
                commands.clear();
            }
            let lane = ctx.lane.clone();
            AcquiredBatch {
                turns,
                commands,
                lane,
            }
        });
        self.acquisition = Some(Acquisition { generation, task });
        if let Some(batch) = ready!(self.collect(cx)) {
            return Poll::Ready(Some(batch));
        }
        if coord.dispatch_generation() != generation {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }

    fn collect(&mut self, cx: &mut Context<'_>) -> Poll<Option<Vec<FetchCmd>>> {
        let Some(acquisition) = &mut self.acquisition else {
            return Poll::Ready(None);
        };
        let result = ready!(Pin::new(&mut acquisition.task).poll(cx));
        let generation = acquisition.generation;
        self.acquisition = None;
        kithara_test_utils::kithara::probe_event!(acquisition_collected);
        match result {
            Ok(mut acquired) => {
                self.turns = mem::take(&mut acquired.turns);
                if !acquired.commands.is_empty() {
                    return Poll::Ready(Some(mem::take(&mut acquired.commands)));
                }
            }
            Err(error) => tracing::error!(%error, "HLS acquisition task failed"),
        }
        self.quiet_at = Some(generation);
        Poll::Ready(None)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionSlot {
    Active,
    Incoming,
}

impl SessionSlot {
    const fn other(self) -> Self {
        match self {
            Self::Active => Self::Incoming,
            Self::Incoming => Self::Active,
        }
    }
}

#[derive(Default)]
struct SessionTurns {
    incoming: bool,
}

impl SessionTurns {
    fn next(&mut self, has_incoming: bool) -> SessionSlot {
        let incoming = self.incoming && has_incoming;
        self.incoming = has_incoming && !self.incoming;
        if incoming {
            SessionSlot::Incoming
        } else {
            SessionSlot::Active
        }
    }

    /// Serve both resident sessions within one poll's budget. A one-command
    /// budget alternates; a larger budget serves active, incoming, then active.
    fn dispatch<S>(&mut self, coord: &HlsCoord<S>, ctx: &PlanCtx<S>, budget: usize) -> Vec<FetchCmd>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let mut cmds: Vec<FetchCmd> = Vec::new();
        let prefetch_budget = ctx.config.download_batch_size.max(1).min(budget);
        if let Some(commands) = coord.dispatch_inactive(ctx, prefetch_budget) {
            return commands;
        }
        let has_incoming = coord.has_incoming();
        if has_incoming && prefetch_budget == 1 {
            let first = self.next(true);
            cmds.extend(dispatch_session(coord, ctx, first, 1));
            if cmds.len() < prefetch_budget {
                cmds.extend(dispatch_session(coord, ctx, first.other(), 1));
            }
            return cmds;
        }
        self.incoming = false;
        let active_budget = if has_incoming && prefetch_budget > 1 {
            prefetch_budget - 1
        } else {
            prefetch_budget
        };
        cmds.extend(coord.dispatch_active(ctx, active_budget));
        let mut remaining = prefetch_budget.saturating_sub(cmds.len());
        if has_incoming && remaining > 0 {
            cmds.extend(coord.dispatch_incoming(ctx, remaining));
            remaining = prefetch_budget.saturating_sub(cmds.len());
        }
        if remaining > 0 {
            cmds.extend(coord.dispatch_active(ctx, remaining));
        }
        if cmds.is_empty() {
            tracing::trace!(
                has_incoming = coord.has_incoming(),
                budget = prefetch_budget,
                "hls peer parked without commands"
            );
        }
        cmds
    }
}

fn dispatch_session<S>(
    coord: &HlsCoord<S>,
    ctx: &PlanCtx<S>,
    slot: SessionSlot,
    budget: usize,
) -> Vec<FetchCmd>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    match slot {
        SessionSlot::Active => coord.dispatch_active(ctx, budget),
        SessionSlot::Incoming => coord.dispatch_incoming(ctx, budget),
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{SessionSlot, SessionTurns};

    #[kithara::test]
    fn one_slot_scheduler_alternates_active_and_incoming() {
        let mut turns = SessionTurns::default();

        assert_eq!(turns.next(true), SessionSlot::Active);
        assert_eq!(turns.next(true), SessionSlot::Incoming);
        assert_eq!(turns.next(true), SessionSlot::Active);
        assert_eq!(turns.next(true), SessionSlot::Incoming);
    }

    #[kithara::test]
    fn one_slot_scheduler_resets_when_no_incoming_session_exists() {
        let mut turns = SessionTurns::default();
        assert_eq!(turns.next(true), SessionSlot::Active);
        assert_eq!(turns.next(true), SessionSlot::Incoming);

        assert_eq!(turns.next(false), SessionSlot::Active);
        assert_eq!(turns.next(true), SessionSlot::Active);
    }
}
