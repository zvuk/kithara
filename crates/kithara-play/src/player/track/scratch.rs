use kithara_command::{
    Batch, ChannelConfig, Inbox, Outcome, SendError, Sender, Seq, When, channel,
};
use kithara_platform::CancelToken;
use kithara_render::LaneCommand;
use kithara_signal::{SegmentId, SessionFrame};
use kithara_sync::SpeedCurve;

use super::{PlayerImpl, TrackStatus};
use crate::{
    Outbox, PlayError, TrackSettingsChange,
    player::scratch::{
        ScratchApplied, ScratchCommand, ScratchProtocol, ScratchRefusal, ScratchRequest,
        ScratchRoute, ScratchSnapshot,
    },
};

pub(super) struct ScratchLane {
    sender: Sender<ScratchProtocol>,
    parent: CancelToken,
    epoch: CancelToken,
    segment: SegmentId,
    state: ScratchSnapshot,
    grouped_retirement: bool,
    jumps: Vec<(Seq, SessionFrame)>,
    retire_at: Option<SessionFrame>,
}

impl Drop for ScratchLane {
    fn drop(&mut self) {
        self.epoch.cancel();
    }
}

impl ScratchLane {
    fn retire(&mut self, segment: SegmentId) {
        self.grouped_retirement = false;
        self.jumps.clear();
        self.retire_at = None;
        self.epoch.cancel();
        self.epoch = self.parent.child();
        self.segment = segment;
        self.state = ScratchSnapshot::default();
    }

    fn settle(&mut self, segment: SegmentId) -> Option<f32> {
        let mut warp = None;
        if self.segment != segment {
            self.retire(segment);
        }
        if self.parent.is_cancelled() {
            self.state = ScratchSnapshot::default();
        }
        for receipt in self.sender.receipts() {
            let [request] = receipt.batch().commands.as_slice() else {
                continue;
            };
            if request.cancel.is_cancelled() || request.segment != segment {
                continue;
            }
            self.state.answered = Some(receipt.seq());
            self.state.pending = self.state.pending.saturating_sub(1);
            match receipt.outcome() {
                Outcome::Applied { at, data } => {
                    if let ScratchRoute::Warp { speed } = request.route {
                        warp = Some(speed);
                    }
                    self.state.applied = Some(ScratchApplied {
                        at: *at,
                        cursor_frames: *data,
                        route: request.route,
                    });
                    self.state.rejected = None;
                }
                Outcome::Rejected(reason) => self.state.rejected = Some(*reason),
            }
        }
        warp
    }

    fn engaged(&self) -> bool {
        self.state.pending != 0
            || self.state.applied.is_some_and(|edit| {
                !matches!(edit.route, ScratchRoute::Warp { .. })
            })
    }
}

impl PlayerImpl {
    /// Bind one executor to this track. A replacement retires the old inbox.
    pub fn bind_scratch(&mut self, parent: &CancelToken) -> Inbox<ScratchProtocol> {
        let (sender, inbox) = channel(ChannelConfig::builder().targets(0).build());
        self.scratch = Some(ScratchLane {
            sender,
            parent: parent.clone(),
            epoch: parent.child(),
            segment: self.segment.id,
            state: ScratchSnapshot::default(),
            grouped_retirement: false,
            jumps: Vec::new(),
            retire_at: None,
        });
        inbox
    }

    /// Consume executor receipts and report the last confirmed handoff.
    pub fn scratch_snapshot(&mut self) -> ScratchSnapshot {
        self.settle_scratch();
        self.scratch
            .as_ref()
            .map_or_else(ScratchSnapshot::default, |lane| lane.state)
    }

    pub(super) fn settle_scratch(&mut self) {
        let segment = self.segment.id;
        let Some(speed) = self.scratch.as_mut().and_then(|lane| lane.settle(segment)) else {
            return;
        };
        self.settings
            .apply(TrackSettingsChange::Speed(speed))
            .expect("Warp routes contain a finite speed above the floor");
        self.segment.speed = speed;
        self.lane_commands.retain(|operation| {
            let replaced = match operation.command {
                LaneCommand::SetSpeed(_) => operation.segment == segment,
                LaneCommand::Segment { id, .. } => id == segment,
                _ => false,
            };
            !operation.applied || !replaced
        });
    }

    pub(super) fn schedule_scratch_exit(&mut self, seq: Seq, at: SessionFrame) {
        if let Some(lane) = self.scratch.as_mut().filter(|lane| lane.engaged()) {
            lane.jumps.push((seq, at));
        }
    }

    pub(super) fn settle_scratch_exit(&mut self, seq: Seq, applied: bool) {
        let Some(lane) = &mut self.scratch else {
            return;
        };
        if let Some(index) = lane.jumps.iter().position(|&(queued, _)| queued == seq) {
            let (_, at) = lane.jumps.swap_remove(index);
            if applied {
                lane.retire_at = Some(lane.retire_at.map_or(at, |prior| prior.min(at)));
            }
        }
    }

    pub(super) fn advance_scratch(&mut self, now: SessionFrame) {
        if let Some(lane) = &mut self.scratch
            && lane.retire_at.is_some_and(|at| at <= now)
        {
            lane.retire(self.segment.id);
        }
    }

    pub(super) fn retire_scratch(&mut self) {
        if let Some(lane) = &mut self.scratch {
            lane.retire(self.segment.id);
        }
    }

    pub(super) fn supersede_scratch(&mut self, grouped: bool) {
        if let Some(lane) = &mut self.scratch {
            if grouped {
                lane.grouped_retirement = true;
            } else {
                lane.retire(self.segment.id);
            }
        }
    }

    pub(super) fn finish_scratch_group(&mut self, accepted: bool) {
        if let Some(lane) = &mut self.scratch
            && std::mem::take(&mut lane.grouped_retirement)
            && accepted
        {
            lane.retire(self.segment.id);
        }
    }

    pub(super) fn scratching(&self) -> bool {
        self.scratch.as_ref().is_some_and(ScratchLane::engaged)
    }

    /// Schedule a platter, stationary scrub, or WIDE tempo edit.
    /// Scratch sequence numbers belong to the bound inbox. Read its last
    /// result with [Self::scratch_snapshot]. Ordinary Warp edits use lane receipts.
    ///
    /// # Errors
    /// Returns a timing, speed, transport, cache, or queue refusal.
    pub fn apply_scratch(
        &mut self,
        command: ScratchCommand,
        at: SessionFrame,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let route = command.route()?;
        self.observe(out);
        self.settle_lane();
        if let Some(failure) = self.preparation_failure() {
            return Err(PlayError::Lane(failure));
        }
        let when = When::At(at);
        if let ScratchRoute::Warp { speed } = route
            && self.scratch.is_none()
        {
            return self.set_speed(SpeedCurve::Constant(speed), when, out);
        }
        self.check_when(when, out)?;
        if out.is_grouped()
            || self.playback_commands.iter().any(|op| !op.obsolete)
            || !matches!(self.status, TrackStatus::Playing { .. })
            || self.lane_commands.admission.is_some()
            || self.pending_outside_tempo()
        {
            return Err(PlayError::NotReady);
        }
        let lane = self.scratch.as_mut().ok_or(ScratchRefusal::Uncached)?;
        if lane.retire_at.is_some() {
            return Err(PlayError::NotReady);
        }
        if lane.epoch.is_cancelled() {
            return Err(ScratchRefusal::Retired.into());
        }
        let request = ScratchRequest {
            item: self.item,
            segment: self.segment.id,
            route,
            cancel: lane.epoch.clone(),
        };
        let batch = Batch {
            basis: Vec::new(),
            commands: vec![request],
        };
        let seq = lane.sender.send(when, batch).map_err(|error| match error {
            SendError::Full(_) => PlayError::Full("scratch"),
            SendError::Target(_) | SendError::Closed(_) => PlayError::Closed,
        })?;
        lane.state.pending += 1;
        Ok(Some(seq))
    }
}
