use kithara_command::{
    Batch, ChannelConfig, Inbox, Outcome, Rejection, SendError, Sender, Seq, When, channel,
};
use kithara_platform::CancelToken;
use kithara_render::{LaneCommand, LaneFrame};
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

struct Gesture {
    seq: Seq,
    start: SessionFrame,
    cancel: CancelToken,
}

impl Drop for Gesture {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct Answer {
    seq: Seq,
    start: SessionFrame,
    rejected: Option<Rejection<ScratchRefusal>>,
}

pub(super) struct ScratchLane {
    sender: Sender<ScratchProtocol>,
    parent: CancelToken,
    segment: SegmentId,
    pending: Vec<Gesture>,
    active: Option<(Gesture, ScratchApplied)>,
    answer: Option<Answer>,
    grouped_retirement: bool,
    jumps: Vec<(Seq, SessionFrame)>,
}

impl ScratchLane {
    fn retire(&mut self, segment: SegmentId) {
        self.grouped_retirement = false;
        self.jumps.clear();
        self.pending.clear();
        self.active = None;
        self.answer = None;
        self.segment = segment;
    }

    fn retire_through(&mut self, landing: SessionFrame) {
        self.pending.retain(|edit| edit.start > landing);
        if self
            .active
            .as_ref()
            .is_some_and(|(edit, _)| edit.start <= landing)
        {
            self.active = None;
        }
        if self
            .answer
            .as_ref()
            .is_some_and(|answer| answer.start <= landing)
        {
            self.answer = None;
        }
        self.jumps.retain(|&(_, at)| at > landing);
    }

    fn snapshot(&self) -> ScratchSnapshot {
        ScratchSnapshot {
            pending: self.pending.len(),
            applied: self.active.as_ref().map(|(_, applied)| *applied),
            answered: self.answer.as_ref().map(|answer| answer.seq),
            rejected: self.answer.as_ref().and_then(|answer| answer.rejected),
        }
    }

    fn settle(&mut self, segment: SegmentId) -> Option<(SessionFrame, f32)> {
        let mut warp = None;
        if self.segment != segment || self.parent.is_cancelled() {
            self.retire(segment);
        }
        for receipt in self.sender.receipts() {
            let seq = receipt.seq();
            let Some(index) = self.pending.iter().position(|edit| edit.seq == seq) else {
                continue;
            };
            let edit = self.pending.swap_remove(index);
            let [request] = receipt.batch().commands.as_slice() else {
                continue;
            };
            if edit.cancel.is_cancelled() || request.segment != segment {
                continue;
            }
            let start = edit.start;
            let rejected = match receipt.outcome() {
                Outcome::Applied { at, data } => {
                    if let ScratchRoute::Warp { speed } = request.route {
                        warp = Some((*at, speed));
                    }
                    let applied = ScratchApplied {
                        at: *at,
                        cursor_frames: *data,
                        route: request.route,
                    };
                    self.active = Some((edit, applied));
                    None
                }
                Outcome::Rejected(reason) => Some(*reason),
            };
            self.answer = Some(Answer {
                seq,
                start,
                rejected,
            });
        }
        warp
    }

    fn engaged(&self) -> bool {
        !self.pending.is_empty()
            || self
                .active
                .as_ref()
                .is_some_and(|(_, edit)| !matches!(edit.route, ScratchRoute::Warp { .. }))
    }
}

impl PlayerImpl {
    /// Bind one executor to this track. A replacement retires the old inbox.
    pub fn bind_scratch(&mut self, parent: &CancelToken) -> Inbox<ScratchProtocol> {
        let (sender, inbox) = channel(ChannelConfig::builder().targets(0).build());
        self.scratch = Some(ScratchLane {
            sender,
            parent: parent.clone(),
            segment: self.segment.id,
            pending: Vec::new(),
            active: None,
            answer: None,
            grouped_retirement: false,
            jumps: Vec::new(),
        });
        inbox
    }

    /// Consume executor receipts and report the last confirmed handoff.
    pub fn scratch_snapshot(&mut self) -> ScratchSnapshot {
        self.settle_lane();
        self.scratch
            .as_ref()
            .map_or_else(ScratchSnapshot::default, ScratchLane::snapshot)
    }

    pub(super) fn settle_scratch(&mut self) {
        let segment = self.segment.id;
        let Some(lane) = &mut self.scratch else {
            return;
        };
        let Some((at, speed)) = lane.settle(segment) else {
            return;
        };
        let mut later_speed = false;
        self.segment.speed = speed;
        self.lane_commands
            .retain(|operation| match operation.command {
                LaneCommand::SetSpeed(_) if operation.segment == segment => {
                    let start = lane
                        .jumps
                        .iter()
                        .find(|(seq, _)| *seq == operation.seq)
                        .map(|(_, landing)| *landing - self.geometry.declick)
                        .or_else(|| {
                            let frame = operation.frame_for(segment)?;
                            self.mark?.session_at(LaneFrame { segment, frame })
                        });
                    let keep = start.map_or(!operation.applied, |start| start >= at);
                    later_speed |= keep && operation.applied;
                    keep
                }
                LaneCommand::Segment { id, .. } => !operation.applied || id != segment,
                _ => true,
            });
        if !later_speed {
            self.settings
                .apply(TrackSettingsChange::Speed(speed))
                .expect("invariant: Warp speed is finite and at or above the floor");
        }
    }

    pub(super) fn schedule_scratch_exit(&mut self, seq: Seq, at: SessionFrame) {
        if let Some(lane) = &mut self.scratch
            && lane.engaged()
        {
            lane.jumps.push((seq, at));
        }
    }

    pub(super) fn reject_scratch_exit(&mut self, seq: Seq) {
        if let Some(lane) = &mut self.scratch {
            lane.jumps.retain(|&(queued, _)| queued != seq);
        }
    }

    pub(super) fn advance_scratch(&mut self, now: SessionFrame) {
        let Some(lane) = &self.scratch else {
            return;
        };
        if !lane.jumps.is_empty()
            && let Some(landing) = self.scratch_landing(&lane.jumps, now)
            && let Some(lane) = &mut self.scratch
        {
            lane.retire_through(landing);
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
        let route = ScratchRoute::try_from(command)?;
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
        let lane = self.scratch.as_ref().ok_or(ScratchRefusal::Uncached)?;
        if lane.parent.is_cancelled() {
            return Err(ScratchRefusal::Retired.into());
        }
        let mut exits = self.confirmed_scratch_exits(at)?;
        let lane = self.scratch.as_mut().ok_or(ScratchRefusal::Uncached)?;
        let cancel = lane.parent.child();
        let request = ScratchRequest {
            item: self.item,
            segment: self.segment.id,
            route,
            cancel: cancel.clone(),
        };
        let batch = Batch {
            basis: Vec::new(),
            commands: vec![request],
        };
        let seq = lane.sender.send(when, batch).map_err(|error| match error {
            SendError::Full(_) => PlayError::Full("scratch"),
            SendError::Target(_) | SendError::Closed(_) => PlayError::Closed,
        })?;
        exits.retain(|exit| !lane.jumps.contains(exit));
        lane.jumps.extend(exits);
        lane.pending.push(Gesture {
            seq,
            start: at,
            cancel,
        });
        Ok(Some(seq))
    }
}
