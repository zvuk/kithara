use std::{
    collections::HashSet,
    num::{NonZeroU32, NonZeroU128},
};

use kithara_command::{PublicationState, Sender, Seq, When};
use kithara_config::{ConfigOwner, LiveConfig};
use kithara_render::{
    LaneCommand, LaneFrame,
    bridge::{DeckPart, SlotMark},
};
use kithara_signal::{AudioChunkInfo, SegmentId, SessionFrame, SourceSpan};
use kithara_sync::SpeedCurve;
use kithara_warp::SourceTrajectory;
use num_traits::ToPrimitive;
use tracing::warn;

use super::{
    super::{
        factory::Track,
        outbox::{Outbox, Settled},
        publication::SpeedAdmission,
        settings::{TrackSettings, TrackSettingsChange},
    },
    core::PlayerImpl,
    geometry::{RestatedLaw, law_rate, remaining_law},
    seat::Seat,
    state::{EndPlan, Lane, LaneOperation, PlannedChange, Position, TrackStatus},
};
use crate::{Bound, PlayError, Player};

impl Track for PlayerImpl {
    fn admit(
        &mut self,
        change: TrackSettingsChange,
        at: When<SessionFrame>,
        out: &Outbox<'_>,
    ) -> Result<Option<usize>, PlayError> {
        self.observe(out);
        self.settle_lane();
        if let Some(failure) = self.preparation_failure() {
            return Err(PlayError::Lane(failure));
        }
        self.configuring(change, at, out).map(|(_, cost)| cost)
    }

    fn attached(&self) -> bool {
        Self::attached(self)
    }

    fn cue(
        &mut self,
        position: Position,
        speed: SpeedCurve,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        self.observe(out);
        self.settle_lane();
        let position = self.raw_position(position)?;
        self.segment_with(position, None, speed, out)?;
        Ok(self.segment.request_seq())
    }

    fn finish_group(&mut self, result: Result<Seq, &mut Vec<DeckPart>>) {
        match &result {
            Ok(seq) => {
                for operation in &mut self.playback_commands {
                    if operation.seq.is_none() {
                        operation.seq = Some(*seq);
                    }
                }
            }
            Err(_) => self
                .playback_commands
                .retain(|operation| operation.seq.is_some()),
        }
        let Some(attaching) = self
            .seat
            .attaching()
            .copied()
            .filter(|attach| attach.seq.is_none())
        else {
            return;
        };
        match result {
            Ok(seq) => {
                if let Some(attach) = self.seat.attaching_mut() {
                    attach.seq = Some(seq);
                    if attach.replacement {
                        attach.caller = seq;
                    }
                }
            }
            Err(parts) => {
                self.seat.vacate();
                if self.restore_attachment(parts) {
                    if self.play.is_none() {
                        self.play = attaching.play;
                    }
                    if attaching.replacement {
                        self.seat = Seat::Unseated;
                        self.reserved_ready();
                    }
                } else {
                    warn!("an aborted group did not return its original attachment PCM");
                }
            }
        }
    }

    fn lane_receipt(&mut self) -> Option<Settled<LaneFrame>> {
        self.lane_commands.receipts.pop_front()
    }

    fn planned(
        &self,
        at: SessionFrame,
        sample_rate: NonZeroU32,
    ) -> Result<(Position, f64), PlayError> {
        let (mark, span, offset) = self.planned_span()?;
        let (_, target) = self.planned_target(at)?;
        let commands = self.lane_changes(true)?;
        let mut trajectory = self.trajectory_at(mark, span, offset, sample_rate, &commands)?;
        let mut cursor = mark.lane.frame;
        for (frame, _, change) in commands
            .iter()
            .filter(|(frame, _, _)| *frame > mark.lane.frame && *frame <= target)
        {
            if frame > cursor {
                trajectory
                    .advance_by(0, sample_rate, frame - cursor)
                    .map_err(|error| PlayError::Internal(error.to_string()))?;
                cursor = frame;
            }
            project_change(&mut trajectory, &change, sample_rate)?;
        }
        if target > cursor {
            trajectory
                .advance_by(0, sample_rate, target - cursor)
                .map_err(|error| PlayError::Internal(error.to_string()))?;
        }
        let ratio = trajectory
            .at_offset(0, sample_rate, 0)
            .map_err(|error| PlayError::Internal(error.to_string()))?;
        Ok((
            self.media_from_ratio(ratio)?,
            trajectory
                .rate_at_offset(0)
                .map_err(|error| PlayError::Internal(error.to_string()))?,
        ))
    }

    fn planned_end(&self, sample_rate: NonZeroU32) -> Result<Option<SessionFrame>, PlayError> {
        if let TrackStatus::Ended { at } = self.status {
            return Ok(Some(at));
        }
        let Some(endpoint) = self
            .extent
            .duration
            .and_then(|duration| self.extent.media_origin?.checked_add(duration))
        else {
            return Ok(None);
        };
        if !matches!(self.status, TrackStatus::Playing { .. }) {
            return Ok(None);
        }
        let (mark, span, offset) = self.planned_span()?;
        let basis = self.source_basis.ok_or(PlayError::Untimed)?;
        let endpoint = source_endpoint(basis, endpoint, sample_rate)?;
        let commands = self.lane_changes(true)?;
        let plan = EndPlan {
            source: (
                self.observed_source.map(|source| source.source_revision),
                span.render_revision(),
                span.mapping_revision(),
            ),
            basis,
            endpoint,
            speed: self.segment.speed.to_bits(),
            sample_rate,
            declick: self.geometry.declick,
        };
        let known = self.lane_commands.cached_end(&plan, mark.lane.frame);
        let end = if let Some(end) = known {
            end
        } else {
            let end = self.project_end(mark, span, offset, &plan, &commands)?;
            self.lane_commands.cache_end(plan, end);
            end
        };
        self.planned_session_end(mark, end)
    }

    fn planned_law(&self, at: SessionFrame) -> Result<SpeedCurve, PlayError> {
        let (_, target) = self.planned_target(at)?;
        let commands = self.lane_changes(true)?;
        let base = SpeedCurve::Constant(self.segment.speed);
        let mut curve = &base;
        let mut origin = f64::from(self.segment.speed);
        let mut start = 0;
        let mut law = RestatedLaw::default();
        for (frame, _, change) in commands.iter() {
            let PlannedChange::Speed(next) = change else {
                continue;
            };
            if frame > target && law.is_empty() {
                law.restate(curve, origin, target.saturating_sub(start), 0)?;
            }
            origin = law_rate(curve, origin, frame.saturating_sub(start))?;
            start = frame;
            curve = next;
            if frame > target {
                law.restate(curve, origin, 0, frame - target)?;
            }
        }
        if law.is_empty() {
            law.restate(curve, origin, target.saturating_sub(start), 0)?;
        }
        law.finish()
    }

    fn prepare_entry(&mut self, at: SessionFrame, out: &mut Outbox<'_>) -> Result<bool, PlayError> {
        self.observe(out);
        self.settle_lane();
        if let Some(failure) = self.preparation_failure() {
            return Err(PlayError::Lane(failure));
        }
        if matches!(self.status, TrackStatus::Ended { .. })
            && self.adoptions.adopts(self.segment.id)
        {
            return Ok(false);
        }
        Ok(self.entry(Bound::AtOrAfter(at), out).is_some())
    }

    fn prepared_speed(&self) -> Option<&SpeedCurve> {
        if self.pending_resume_command().is_some() {
            return None;
        }
        let consumed = self
            .resume
            .or(self.mark)
            .is_some_and(|mark| mark.lane.segment == self.segment.id && mark.lane.frame > 0);
        let operation = self
            .lane_commands
            .operations()
            .iter()
            .filter(|operation| match operation.command {
                LaneCommand::Segment { id, .. } => id == self.segment.id,
                LaneCommand::SetSpeed(_) => operation.segment == self.segment.id,
                _ => false,
            })
            .max_by_key(|operation| (operation.seq, operation.ordinal))?;
        let prepared = match &operation.command {
            LaneCommand::Segment { speed, .. } => Some(speed),
            LaneCommand::SetSpeed(speed) => match operation.when {
                When::At(at) if at.segment == self.segment.id && at.frame == 0 => Some(speed),
                _ => None,
            },
            _ => None,
        };
        prepared.filter(|curve| {
            !consumed
                || match curve {
                    SpeedCurve::Constant(_) => true,
                    SpeedCurve::Approach(curve) => {
                        curve.time_constant() == 0.0 || curve.initial() == curve.target()
                    }
                    _ => false,
                }
        })
    }

    fn seek_applied(&mut self, seq: Seq) -> Option<bool> {
        self.settle_lane();
        self.lane_commands
            .operations()
            .iter()
            .find(|operation| operation.seq == seq)
            .map_or(Some(false), |operation| operation.applied.then_some(true))
    }

    fn source_closed(&self) -> bool {
        matches!(self.lane, Lane::None)
    }

    fn source_request(&self) -> Option<Seq> {
        match &self.lane {
            Lane::Opening(_) | Lane::RetiringOpen(_) => self.loading.as_ref().map(|load| load.seq),
            _ => self.lane.release_seq(),
        }
    }

    delegate::delegate! {
        to self {
            fn wants_output(&self) -> bool;
            /// Whether a published tempo child still awaits its lane receipt or
            /// the owner's turn, so a conflicting command would be refused.
            #[call(tempo_custody)]
            fn holds_tempo_custody(&self) -> bool;
            /// Lane work other than a published tempo child that still awaits a receipt.
            #[call(pending_outside_tempo)]
            fn pending_outside_tempo(&self) -> bool;
            /// Arbitrates that custody against an entry about to commit: an
            /// unpublished candidate yields to it, a published one stands.
            #[call(arbitrate_custody)]
            fn arbitrate_tempo_custody(&mut self) -> bool;
            #[call(projected_settings)]
            fn projected(&self) -> TrackSettings;
        }
    }
}

impl PlayerImpl {
    pub(super) fn consumed_speed(&self) -> Result<f32, PlayError> {
        let frame = match self
            .resume
            .or(self.mark)
            .filter(|mark| mark.lane.segment == self.segment.id)
        {
            Some(mark) => mark.lane.frame,
            None if matches!(
                self.status,
                TrackStatus::Loading | TrackStatus::Loaded | TrackStatus::Paused { .. }
            ) =>
            {
                0
            }
            None => return Err(PlayError::Untimed),
        };
        let segment = self.segment.id;
        let declick = self
            .geometry
            .declick
            .get()
            .to_u64()
            .ok_or(PlayError::Untimed)?;
        let operations = self.lane_commands.operations();
        let first = operations.partition_point(|operation| operation.frame_for(segment).is_none());
        let known = &operations[first..];
        let mut current: Option<HashSet<Seq>> = None;
        let mut is_projected = |operation: &LaneOperation| -> bool {
            if operation.applied || operation.basis.is_empty() {
                return true;
            }
            let pending = current.get_or_insert_with(|| {
                self.lane
                    .sender()
                    .into_iter()
                    .flat_map(Sender::current_pending)
                    .collect()
            });
            pending.contains(&operation.seq)
        };
        let maximum = u64::MAX - declick;
        let overflow = known.partition_point(|operation| {
            operation.frame_for(segment).is_some_and(|at| at <= maximum)
        });
        if known[overflow..].iter().any(|operation| {
            matches!(operation.command, LaneCommand::Jump { .. }) && is_projected(operation)
        }) {
            return Err(PlayError::Untimed);
        }
        let through = known.partition_point(|operation| {
            operation.frame_for(segment).is_some_and(|at| at <= frame)
        });
        let prefix = &known[..through];
        let mut anchor_index = None;
        for (index, operation) in prefix.iter().enumerate().rev() {
            let Some(curve) = speed_curve(&operation.command) else {
                continue;
            };
            if !is_projected(operation) {
                continue;
            }
            let resets_origin = match curve {
                SpeedCurve::Constant(_)
                | SpeedCurve::Approach(_)
                | SpeedCurve::ApproachSteps(_) => true,
                SpeedCurve::Steps(steps) => steps.first().is_some_and(|(at, _)| *at == 0),
                SpeedCurve::Ramp { .. } => false,
            };
            if resets_origin {
                anchor_index = Some(index);
                break;
            }
        }
        let rate = self.lane_rate();
        let mut trajectory = SourceTrajectory::new(self.segment.speed);
        let mut start = 0;
        for operation in &prefix[anchor_index.unwrap_or(0)..] {
            let Some(next) = speed_curve(&operation.command) else {
                continue;
            };
            if !is_projected(operation) {
                continue;
            }
            let Some(at) = operation.frame_for(segment) else {
                continue;
            };
            if at > start {
                trajectory
                    .advance_by(0, rate, at - start)
                    .map_err(|error| PlayError::Internal(error.to_string()))?;
            }
            trajectory
                .replace(next.clone())
                .map_err(|error| PlayError::Internal(error.to_string()))?;
            start = at;
        }
        if frame > start {
            trajectory
                .advance_by(0, rate, frame - start)
                .map_err(|error| PlayError::Internal(error.to_string()))?;
        }
        trajectory
            .rate_at_offset(0)
            .map_err(|error| PlayError::Internal(error.to_string()))?
            .to_f32()
            .ok_or(PlayError::Untimed)
    }

    fn lane_changes(&self, future: bool) -> Result<LaneChanges<'_>, PlayError> {
        let segment = self.segment.id;
        let declick = self
            .geometry
            .declick
            .get()
            .to_u64()
            .ok_or(PlayError::Untimed)?;
        let (operations, current) = self.projected_operations();
        let first = operations.partition_point(|operation| operation.frame_for(segment).is_none());
        let known = &operations[first..];
        let maximum = u64::MAX - declick;
        let overflow = known.partition_point(|operation| {
            operation.frame_for(segment).is_some_and(|at| at <= maximum)
        });
        let unresolved = operations[..first]
            .iter()
            .take(if future { first } else { 0 })
            .filter(|operation| operation.is_projected(&current))
            .filter(|operation| {
                operation.segment == segment
                    && matches!(operation.when, When::Next | When::Deferred)
                    && matches!(
                        operation.command,
                        LaneCommand::SetSpeed(_) | LaneCommand::Jump { .. }
                    )
            })
            .map(|operation| ((operation.seq, operation.ordinal), PlayError::NotReady));
        let oversized = known[overflow..]
            .iter()
            .filter(|operation| operation.is_projected(&current))
            .filter(|operation| matches!(operation.command, LaneCommand::Jump { .. }))
            .map(|operation| ((operation.seq, operation.ordinal), PlayError::Untimed));
        if let Some((_, error)) = unresolved.chain(oversized).min_by_key(|(order, _)| *order) {
            return Err(error);
        }
        Ok(LaneChanges {
            operations: known,
            current,
            segment,
            declick,
        })
    }

    fn planned_session_end(
        &self,
        mark: SlotMark,
        end: u64,
    ) -> Result<Option<SessionFrame>, PlayError> {
        mark.session_at(LaneFrame {
            segment: self.segment.id,
            frame: end,
        })
        .map(Some)
        .ok_or(PlayError::Untimed)
    }

    fn lane_rate(&self) -> NonZeroU32 {
        self.observed_source
            .or(self.source_basis)
            .map_or(NonZeroU32::MIN, |source| source.spec.sample_rate)
    }

    fn media_from_ratio(&self, ratio: (u128, NonZeroU128)) -> Result<Position, PlayError> {
        let source = self.observed_source.ok_or(PlayError::Untimed)?;
        let origin = self.extent.media_origin.ok_or(PlayError::Untimed)?;
        let span = SourceSpan::try_from((
            ratio.0,
            ratio.1.get(),
            ratio.1,
            source.spec.sample_rate,
            1,
        ))
        .map_err(|()| PlayError::Untimed)?;
        let raw = span.position_at(0).ok_or(PlayError::Untimed)?;
        Ok(self.content_position_from(origin, raw))
    }

    pub(super) fn continued_speed(&self) -> Result<SpeedCurve, PlayError> {
        let frame = match self
            .resume
            .or(self.mark)
            .filter(|mark| mark.lane.segment == self.segment.id)
        {
            Some(mark) => mark.lane.frame,
            None if matches!(
                self.status,
                TrackStatus::Loading | TrackStatus::Loaded | TrackStatus::Paused { .. }
            ) =>
            {
                0
            }
            None => return Ok(SpeedCurve::Constant(self.projected_settings().speed())),
        };
        let commands = self.lane_changes(false)?;
        let base = SpeedCurve::Constant(self.segment.speed);
        let mut curve = base.clone();
        let mut origin = f64::from(self.segment.speed);
        let mut start = 0;
        for (at, _, change) in commands.iter().filter(|(at, _, _)| *at <= frame) {
            let PlannedChange::Speed(next) = change else {
                continue;
            };
            origin = law_rate(&curve, origin, at.saturating_sub(start))?;
            start = at;
            curve = next.clone();
        }
        remaining_law(&curve, origin, frame.saturating_sub(start))
    }

    fn planned_span(&self) -> Result<(SlotMark, SourceSpan, u64), PlayError> {
        let mark = self.mark.ok_or(PlayError::Untimed)?;
        let source = self.observed_source.ok_or(PlayError::Untimed)?;
        if mark.lane.segment != self.segment.id || source.segment != self.segment.id {
            return Err(PlayError::Untimed);
        }
        let span = source
            .source_geometry()
            .ok_or_else(|| PlayError::Internal("invalid PCM source geometry".into()))?;
        let offset = mark
            .lane
            .frame
            .checked_sub(source.lane_frame)
            .filter(|offset| *offset <= span.output_frames())
            .ok_or(PlayError::Untimed)?;
        if span.position_at(offset) != Some(mark.position)
            || span.render_revision() != source.render_revision
            || span.mapping_revision() != source.mapping_revision
        {
            return Err(PlayError::Untimed);
        }
        Ok((mark, span, offset))
    }

    fn planned_target(&self, at: SessionFrame) -> Result<(SlotMark, u64), PlayError> {
        let mark = self.mark.ok_or(PlayError::Untimed)?;
        if mark.lane.segment != self.segment.id
            || !matches!(self.status, TrackStatus::Playing { .. })
        {
            return Err(PlayError::Untimed);
        }
        let elapsed = at.frames_since(mark.session).ok_or(PlayError::Untimed)?;
        let target = mark
            .lane
            .frame
            .checked_add(elapsed)
            .ok_or(PlayError::Untimed)?;
        Ok((mark, target))
    }

    /// Walks the accepted plan from the observed mark to the lane frame
    /// where the source reaches its endpoint.
    fn project_end(
        &self,
        mark: SlotMark,
        span: SourceSpan,
        offset: u64,
        plan: &EndPlan,
        commands: &LaneChanges<'_>,
    ) -> Result<u64, PlayError> {
        let sample_rate = plan.sample_rate;
        let mut trajectory = self.trajectory_at(mark, span, offset, sample_rate, commands)?;
        let mut cursor = mark.lane.frame;
        for (at, _, change) in commands.iter().filter(|(at, _, _)| *at > mark.lane.frame) {
            if let Some(offset) = trajectory
                .first_at_or_after(0, sample_rate, plan.endpoint, Some(at - cursor))
                .map_err(|error| PlayError::Internal(error.to_string()))?
            {
                return cursor.checked_add(offset).ok_or(PlayError::Untimed);
            }
            trajectory
                .advance_by(0, sample_rate, at - cursor)
                .map_err(|error| PlayError::Internal(error.to_string()))?;
            cursor = at;
            project_change(&mut trajectory, &change, sample_rate)?;
        }
        let offset = trajectory
            .first_at_or_after(0, sample_rate, plan.endpoint, None)
            .map_err(|error| PlayError::Internal(error.to_string()))?
            .ok_or(PlayError::Untimed)?;
        cursor.checked_add(offset).ok_or(PlayError::Untimed)
    }

    fn projected_operations(&self) -> (&[LaneOperation], HashSet<Seq>) {
        let operations = self.lane_commands.operations();
        let mut current = HashSet::new();
        if operations
            .iter()
            .any(|operation| !operation.is_projected(&current))
        {
            current.extend(
                self.lane
                    .sender()
                    .into_iter()
                    .flat_map(Sender::current_pending),
            );
        }
        (operations, current)
    }

    pub(super) fn projected_settings(&self) -> TrackSettings {
        let (operations, current) = self.projected_operations();
        let mut pending: Vec<_> = self.settings.pending().collect();
        pending.sort_by_key(|&(seq, when, _)| (when, seq));
        let mut settings = *self.settings.config();
        for (seq, _, change) in pending {
            if operations
                .iter()
                .any(|operation| operation.seq == seq && operation.is_projected(&current))
            {
                settings.apply_change(change);
            }
        }
        if let Some((_, target)) = self
            .loading
            .as_ref()
            .and_then(|loading| loading.speed.as_ref())
        {
            settings.apply_change(TrackSettingsChange::Speed(*target));
        }
        settings
    }

    fn trajectory_at(
        &self,
        mark: SlotMark,
        span: SourceSpan,
        offset: u64,
        sample_rate: NonZeroU32,
        commands: &LaneChanges<'_>,
    ) -> Result<SourceTrajectory, PlayError> {
        let mut trajectory = SourceTrajectory::new(self.segment.speed);
        let mut cursor = 0;
        for (at, _, change) in commands.iter().filter(|(at, _, _)| *at <= mark.lane.frame) {
            trajectory
                .advance_by(0, sample_rate, at - cursor)
                .map_err(|error| PlayError::Internal(error.to_string()))?;
            cursor = at;
            project_change(&mut trajectory, &change, sample_rate)?;
        }
        trajectory
            .advance_by(0, sample_rate, mark.lane.frame - cursor)
            .map_err(|error| PlayError::Internal(error.to_string()))?;
        trajectory
            .reanchor(0, sample_rate, source_ratio(span, offset, sample_rate)?)
            .map_err(|error| PlayError::Internal(error.to_string()))?;
        Ok(trajectory)
    }

    pub(super) fn speed_unanswered(&self) -> bool {
        match &self.lane_commands.admission {
            Some(SpeedAdmission::Awaiting(_)) => true,
            Some(SpeedAdmission::Preparing(candidate)) => candidate.prior.is_some(),
            None => false,
        }
    }

    /// Whether a lane command other than a published tempo child is still open.
    pub(super) fn pending_outside_tempo(&self) -> bool {
        let published = |seq: Seq| match &self.lane_commands.admission {
            Some(SpeedAdmission::Awaiting(accepted)) => *accepted == seq,
            Some(SpeedAdmission::Preparing(candidate)) => {
                candidate.seq == seq || candidate.prior == Some(seq)
            }
            None => false,
        };
        self.loading
            .as_ref()
            .is_some_and(|loading| loading.speed.is_some())
            || self
                .lane_commands
                .operations()
                .iter()
                .any(|operation| !operation.applied && !published(operation.seq))
    }

    /// Whether a published tempo child still stands between this track and a
    /// conflicting command. True while its lane receipt has not arrived, or
    /// votes published it before the track took its owner turn.
    pub(super) fn tempo_custody(&self) -> bool {
        self.speed_unanswered()
            || matches!(
                &self.lane_commands.admission,
                Some(SpeedAdmission::Preparing(candidate))
                    if candidate.decision.state() == PublicationState::Published
            )
    }
}

struct LaneChanges<'a> {
    operations: &'a [LaneOperation],
    current: HashSet<Seq>,
    segment: SegmentId,
    declick: u64,
}

impl<'a> LaneChanges<'a> {
    fn indexed(
        &self,
    ) -> impl DoubleEndedIterator<Item = (u64, Seq, usize, PlannedChange<'a>)> + Clone + '_ {
        let segment = self.segment;
        let declick = self.declick;
        self.operations.iter().filter_map(move |operation| {
            if !operation.is_projected(&self.current) {
                return None;
            }
            let frame = operation.frame_for(segment)?;
            let (at, change) = if let Some(curve) = speed_curve(&operation.command) {
                (frame, PlannedChange::Speed(curve))
            } else if let LaneCommand::Jump { to } = &operation.command {
                (frame + declick, PlannedChange::Jump(*to))
            } else {
                return None;
            };
            Some((at, operation.seq, operation.ordinal, change))
        })
    }

    fn iter(&self) -> impl Iterator<Item = (u64, Seq, PlannedChange<'a>)> + '_ {
        let mut speeds = self
            .indexed()
            .filter(|(_, _, _, change)| matches!(change, PlannedChange::Speed(_)))
            .peekable();
        let mut pending = self
            .indexed()
            .filter(|(_, _, _, change)| matches!(change, PlannedChange::Jump(_)));
        let mut following = pending.clone().peekable();
        let declick = self.declick;
        let mut jumps = std::iter::from_fn(move || {
            loop {
                let current = pending.next()?;
                while following
                    .peek()
                    .is_some_and(|next| (next.0, next.1) <= (current.0, current.1))
                {
                    following.next();
                }
                if following
                    .peek()
                    .is_none_or(|next| next.0 - declick >= current.0)
                {
                    return Some(current);
                }
            }
        })
        .peekable();
        std::iter::from_fn(move || {
            let speed_first = match (speeds.peek(), jumps.peek()) {
                (Some(speed), Some(jump)) => {
                    (speed.0, speed.1, speed.2) <= (jump.0, jump.1, jump.2)
                }
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => return None,
            };
            let (at, seq, _, change) = if speed_first {
                speeds.next()?
            } else {
                jumps.next()?
            };
            Some((at, seq, change))
        })
    }
}

fn speed_curve(command: &LaneCommand) -> Option<&SpeedCurve> {
    match command {
        LaneCommand::SetSpeed(curve) | LaneCommand::Segment { speed: curve, .. } => Some(curve),
        _ => None,
    }
}

fn source_ratio(
    span: SourceSpan,
    offset: u64,
    rate: NonZeroU32,
) -> Result<(u128, NonZeroU128), PlayError> {
    span.scaled_from(
        (0, NonZeroU128::MIN),
        (0, NonZeroU128::MIN),
        (
            u128::from(rate.get()),
            NonZeroU128::from(span.sample_rate()),
        ),
    )
    .and_then(|span| span.source_ratio_at(offset))
    .ok_or(PlayError::Untimed)
}

fn source_endpoint(
    basis: AudioChunkInfo,
    endpoint: Position,
    rate: NonZeroU32,
) -> Result<(u128, NonZeroU128), PlayError> {
    let (numerator, denominator) = kithara_audio::source_lattice_position(&basis, endpoint)
        .map_err(|error| PlayError::Internal(error.to_string()))?;
    let point = SourceSpan::try_from((
        numerator,
        denominator.get(),
        denominator,
        basis.spec.sample_rate,
        1,
    ))
    .map_err(|()| PlayError::Untimed)?;
    source_ratio(point, 0, rate)
}

fn project_change(
    trajectory: &mut SourceTrajectory,
    change: &PlannedChange<'_>,
    sample_rate: NonZeroU32,
) -> Result<(), PlayError> {
    match change {
        PlannedChange::Speed(next) => {
            trajectory
                .replace((*next).clone())
                .map_err(|error| PlayError::Internal(error.to_string()))?;
        }
        PlannedChange::Jump(to) => {
            trajectory.reset();
            let numerator = to
                .as_nanos()
                .checked_mul(u128::from(sample_rate.get()))
                .ok_or(PlayError::Untimed)?;
            let denominator = NonZeroU128::new(1_000_000_000).ok_or(PlayError::Untimed)?;
            trajectory
                .reanchor(0, sample_rate, (numerator, denominator))
                .map_err(|error| PlayError::Internal(error.to_string()))?;
        }
    }
    Ok(())
}
