use std::{num::NonZeroUsize, task::Context};

use kithara_audio::TrackFailureKind;
use kithara_command::{
    Batch, Outcome, Publication, PublicationState, Receipt, Rejection, Seq, Target, When,
};
use kithara_config::{ConfigOwner, LiveConfig};
use kithara_render::{
    LaneApplied, LaneCommand, LaneFrame, LaneProtocol, LaneTarget,
    bridge::{FadeDir, PlaybackFault},
};
use kithara_signal::SessionFrame;
use kithara_sync::SpeedCurve;
use tracing::warn;

use super::{
    super::{
        outbox::{Outbox, Settled, rejection},
        publication::{SpeedAdmission, SpeedCandidate},
        settings::{TrackSettings, TrackSettingsChange, TrackSettingsExec},
    },
    core::PlayerImpl,
    geometry::check_curve,
    state::{Configuring, LaneOperation, PlaybackAction, TrackStatus},
};
use crate::PlayError;

impl PlayerImpl {
    fn accept_published_speed(&mut self) {
        if !matches!(&self.lane_commands.admission, Some(SpeedAdmission::Preparing(candidate)) if candidate.decision.state() == PublicationState::Published)
        {
            return;
        }
        let Some(SpeedAdmission::Preparing(mut candidate)) = self.lane_commands.admission.take()
        else {
            return;
        };
        let when = When::At(candidate.at);
        let batch = Batch {
            basis: std::mem::take(&mut candidate.batch.basis),
            commands: std::mem::take(&mut candidate.batch.commands),
        };
        record_lane_batch(self, candidate.seq, batch, when);
        self.settings.track(
            candidate.seq,
            when,
            TrackSettingsChange::Speed(candidate.target),
        );
        self.lane_commands.admission = Some(SpeedAdmission::Awaiting(candidate.seq));
    }

    pub(super) fn admit_speed(
        &mut self,
        mut speed: SpeedCurve,
        at: SessionFrame,
        out: &Outbox<'_>,
        participant: Option<kithara_command::Participant>,
    ) -> Result<Option<Seq>, PlayError> {
        let target = check_curve(&mut speed)?;
        if stopping_or_fading_out(self, participant.as_ref().map(|_| at), out) {
            return Err(PlayError::NotReady);
        }
        let when = When::At(at);
        speed_admission(self, when, out)?;
        let When::At(at) = self.lane_when(when, out)? else {
            unreachable!("an exact admission has an exact lane frame");
        };
        self.propose_speed(speed, target, at, out, participant)
            .map(Some)
    }

    /// Arbitrates that custody against an entry that is about to commit.
    /// An unpublished candidate yields to it and can no longer publish behind it.
    /// A published candidate stands.
    /// One CAS decides the two, so the answer holds for whatever the entry does next.
    pub(super) fn arbitrate_custody(&mut self) -> bool {
        self.cancel_speed();
        self.tempo_custody()
    }

    /// Withdraws the candidate, or accepts it when its votes already published it.
    pub(super) fn cancel_speed(&mut self) {
        match self.lane_commands.admission.take() {
            Some(SpeedAdmission::Preparing(candidate))
                if candidate.decision.withdraw().is_err() =>
            {
                self.lane_commands.admission = Some(SpeedAdmission::Preparing(candidate));
                self.accept_published_speed();
            }
            Some(SpeedAdmission::Preparing(candidate)) => {
                let prior = candidate.prior;
                drop(candidate);
                notify_lane(self);
                if let Some(prior) = prior {
                    self.lane_commands.admission = Some(SpeedAdmission::Awaiting(prior));
                }
            }
            accepted => self.lane_commands.admission = accepted,
        }
    }

    pub(super) fn configure(
        &mut self,
        change: TrackSettingsChange,
        at: When<SessionFrame>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        match self.configuring(change, at, out)?.0 {
            Configuring::Apply(change) => {
                self.settings.apply(change)?;
                Ok(None)
            }
            Configuring::Unchanged => Ok(None),
            Configuring::Send(when, TrackSettingsChange::Speed(speed)) => {
                self.execute_speed(SpeedCurve::Constant(speed), speed, when, out)
            }
            Configuring::Send(when, change) => {
                let seq = self.send_lane(LaneCommand::from(change), when)?;
                self.settings.track(seq, when, change);
                Ok(Some(seq))
            }
        }
    }

    pub(super) fn configuring(
        &self,
        change: TrackSettingsChange,
        at: When<SessionFrame>,
        out: &Outbox<'_>,
    ) -> Result<(Configuring, Option<usize>), PlayError> {
        if configuration_blocked(self)
            || (self.scratching() && matches!(change, TrackSettingsChange::Speed(_)))
        {
            return Err(PlayError::NotReady);
        }
        if self.lane.sender().is_none() {
            if !matches!(at, When::Next) {
                return Err(PlayError::Untimed);
            }
            return Ok((Configuring::Apply(TrackSettings::check(change)?), None));
        }
        if !matches!(self.status, TrackStatus::Playing { .. }) && at != When::Next {
            return Err(PlayError::Untimed);
        }
        let when = self.lane_when(at, out)?;
        let change = TrackSettings::check(change)?;
        if unchanged(self, change, when) {
            return Ok((Configuring::Unchanged, None));
        }
        if matches!(change, TrackSettingsChange::Speed(_)) {
            let cost = speed_admission(self, at, out)?;
            return Ok((Configuring::Send(when, change), cost));
        }
        self.check_lane_room()?;
        Ok((Configuring::Send(when, change), Some(0)))
    }

    pub(super) fn check_lane_room(&self) -> Result<(), PlayError> {
        if self.lane.sender().is_none() {
            return Err(PlayError::NotReady);
        }
        if self.lane_room() == 0 {
            return Err(PlayError::Full("lane"));
        }
        Ok(())
    }

    pub(super) fn preparation_closed(&self) -> bool {
        matches!(
            self.status,
            TrackStatus::Failed { .. } | TrackStatus::Released
        ) || self.preparation_failure().is_some()
    }

    pub(super) fn preparation_failure(&self) -> Option<TrackFailureKind> {
        if let TrackStatus::Failed {
            fault: PlaybackFault::Source(failure),
            ..
        } = self.status
        {
            return Some(failure);
        }
        match self.segment.request_verdict() {
            Some(Err(Rejection::Refused(failure))) => Some(failure),
            _ => None,
        }
    }

    fn propose_speed(
        &mut self,
        speed: SpeedCurve,
        target: f32,
        at: LaneFrame,
        out: &Outbox<'_>,
        shared: Option<kithara_command::Participant>,
    ) -> Result<Seq, PlayError> {
        if self.adoptions.cancelling()
            || matches!(
                self.lane_commands.admission,
                Some(SpeedAdmission::Preparing(_))
            )
        {
            return Err(PlayError::NotReady);
        }
        let prior = match &self.lane_commands.admission {
            Some(SpeedAdmission::Awaiting(seq)) => Some(*seq),
            _ => None,
        };
        let lane = self.lane.sender_mut().ok_or(PlayError::NotReady)?;
        let batch = Batch {
            basis: vec![(
                LaneTarget::Speed,
                lane.basis(LaneTarget::Speed, When::At(at)),
            )],
            commands: vec![LaneCommand::SetSpeed(speed)],
        };
        let (owner, participant) = if let Some(participant) = shared {
            (None, participant)
        } else {
            let (owner, mut participants) = Publication::new(NonZeroUsize::MIN);
            let participant = participants
                .pop()
                .ok_or_else(|| PlayError::Internal("missing speed admission participant".into()))?;
            (Some(owner), participant)
        };
        let decision = participant.guard();
        lane.hold(out.waker().clone());
        let (seq, batch) = Outbox::lane(lane, When::At(at), batch, Some(participant))?;
        if owner.as_ref().is_some_and(|owner| {
            owner
                .poll_ready(&mut Context::from_waker(out.waker()))
                .is_ready()
        }) {
            out.waker().wake_by_ref();
        }
        self.lane_commands.admission = Some(SpeedAdmission::Preparing(SpeedCandidate {
            seq,
            at,
            epoch: out.pass().and_then(|pass| pass.deck.epoch),
            batch,
            target,
            decision,
            owner,
            prior,
        }));
        Ok(seq)
    }

    pub(super) fn publish_speed(&mut self, out: &Outbox<'_>) {
        let Some(admission) = self.lane_commands.admission.take() else {
            return;
        };
        let mut candidate = match admission {
            SpeedAdmission::Preparing(candidate) => candidate,
            accepted @ SpeedAdmission::Awaiting(_) => {
                self.lane_commands.admission = Some(accepted);
                return;
            }
        };
        if candidate.at.segment != self.segment.id
            || candidate.epoch != out.pass().and_then(|pass| pass.deck.epoch)
            || !matches!(self.status, TrackStatus::Playing { .. })
            || self.preparation_closed()
            || (candidate.owner.is_some() && stopping_or_fading_out(self, None, out))
        {
            let prior = candidate.prior;
            drop(candidate);
            notify_lane(self);
            restore_awaiting_prior(self, prior);
            return;
        }
        match candidate.decision.state() {
            PublicationState::Preparing => {
                self.lane_commands.admission = Some(SpeedAdmission::Preparing(candidate));
            }
            PublicationState::Ready if candidate.owner.is_none() => {
                self.lane_commands.admission = Some(SpeedAdmission::Preparing(candidate));
            }
            PublicationState::Ready
                if candidate
                    .owner
                    .as_mut()
                    .is_some_and(|owner| owner.publish().is_ok()) =>
            {
                self.lane_commands.admission = Some(SpeedAdmission::Preparing(candidate));
                self.accept_published_speed();
                notify_lane(self);
            }
            PublicationState::Published => {
                self.lane_commands.admission = Some(SpeedAdmission::Preparing(candidate));
                self.accept_published_speed();
            }
            _ => {
                let prior = candidate.prior;
                drop(candidate);
                notify_lane(self);
                restore_awaiting_prior(self, prior);
            }
        }
    }

    pub(super) fn send_lane(
        &mut self,
        command: LaneCommand,
        when: When<LaneFrame>,
    ) -> Result<Seq, PlayError> {
        self.send_lane_batch(vec![command], when)
    }

    pub(super) fn send_lane_batch(
        &mut self,
        commands: Vec<LaneCommand>,
        when: When<LaneFrame>,
    ) -> Result<Seq, PlayError> {
        submit_lane_batch(
            self,
            Batch {
                commands,
                basis: Vec::new(),
            },
            when,
        )
    }

    pub(super) fn send_speed_programme(
        &mut self,
        commands: Vec<LaneCommand>,
        when: When<LaneFrame>,
    ) -> Result<Seq, PlayError> {
        let lane = self.lane.sender().ok_or(PlayError::NotReady)?;
        let basis = vec![(LaneTarget::Speed, lane.basis(LaneTarget::Speed, when))];
        submit_lane_batch(self, Batch { basis, commands }, when)
    }

    pub(super) fn set_speed(
        &mut self,
        mut speed: SpeedCurve,
        at: When<SessionFrame>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if let SpeedCurve::Constant(speed) = speed {
            return self.configure(TrackSettingsChange::Speed(speed), at, out);
        }
        let final_speed = check_curve(&mut speed)?;
        speed_admission(self, at, out)?;
        let when = self.lane_when(at, out)?;
        self.execute_speed(speed, final_speed, when, out)
    }

    pub(super) fn settle_lane(&mut self) {
        self.accept_published_speed();
        let accepting = self.lane.sender().is_some();
        while let Some(receipt) = self.lane.receipt() {
            self.settle_lane_receipt(&receipt, accepting);
        }
        self.settle_scratch();
        if !accepting {
            return;
        }
        let current = self.segment.id;
        let adoptions = &self.adoptions;
        self.lane_commands.retain(|operation| {
            if !operation.applied {
                return true;
            }
            let live = |segment| {
                segment == current || adoptions.inflight.iter().any(|adoption| {
                    adoption.segment == segment || adoption.parked.is_some_and(|(parked, _)| parked == segment)
                })
            };
            live(operation.segment)
                || matches!(operation.when, When::At(at) if live(at.segment))
                || matches!(operation.command, LaneCommand::Segment { id, .. } | LaneCommand::SetHostRate { id, .. } if live(id))
        });
        let marks = [self.mark, self.resume].into_iter().flatten();
        if marks.clone().all(|mark| mark.lane.segment == current)
            && let Some(through) = marks.map(|mark| mark.lane.frame).min()
        {
            self.lane_commands.fold_superseded_speeds(current, through);
        }
        self.reserved_ready();
    }

    fn jump_without_speed(&self, seq: Seq) -> bool {
        let mut commands = self
            .lane_commands
            .operations()
            .iter()
            .filter(|op| op.seq == seq)
            .map(|op| &op.command);
        matches!(
            (commands.next(), commands.next()),
            (Some(LaneCommand::Jump { .. }), None)
        )
    }

    /// Settles one lane receipt. A candidate its votes published since the
    /// last check is accepted first, so the receipt finds its tracked change.
    pub(super) fn settle_lane_receipt(&mut self, receipt: &Receipt<LaneProtocol>, accepting: bool) {
        self.accept_published_speed();
        let seq = receipt.seq();
        if accepting {
            let speed = self.settings.config().speed();
            if let Some(change) = self.settings.settle(receipt)
                && matches!(change.change, TrackSettingsChange::Speed(_))
                && matches!(receipt.outcome(), Outcome::Applied { .. })
                && self.jump_without_speed(seq)
            {
                self.settings
                    .apply(TrackSettingsChange::Speed(speed))
                    .expect("invariant: confirmed speed passed track validation");
            }
        }
        if !accepting || matches!(receipt.outcome(), Outcome::Rejected(_)) {
            self.reject_scratch_exit(seq);
        }
        finish_speed(self, seq);
        let settled = match receipt.outcome() {
            Outcome::Applied { at, data } => {
                if accepting {
                    apply_lane(self, seq, *at, data);
                }
                Settled::Applied { seq, at: *at }
            }
            Outcome::Rejected(reason) => {
                if accepting {
                    self.segment.answer_request(seq, Err(*reason));
                    self.lane_commands.retain(|operation| operation.seq != seq);
                }
                warn!(?reason, "lane command was rejected");
                Settled::Rejected {
                    seq,
                    reason: rejection(reason, |failure| PlayError::Lane(*failure)),
                }
            }
        };
        self.lane_commands.receipts.push_back(settled);
    }
}

fn submit_lane_batch(
    track: &mut PlayerImpl,
    batch: Batch<LaneProtocol>,
    when: When<LaneFrame>,
) -> Result<Seq, PlayError> {
    if track.adoptions.cancelling() || track.speed_unanswered() {
        return Err(PlayError::NotReady);
    }
    track.check_lane_room()?;
    let lane = track.lane.sender_mut().ok_or(PlayError::NotReady)?;
    let (seq, Batch { basis, commands }) = Outbox::lane(lane, when, batch, None)?;
    track.cancel_speed();
    record_lane_batch(track, seq, Batch { basis, commands }, when);
    Ok(seq)
}

fn record_lane_batch(
    track: &mut PlayerImpl,
    seq: Seq,
    Batch { basis, commands }: Batch<LaneProtocol>,
    when: When<LaneFrame>,
) {
    track.lane_commands.submit(
        track.segment.id,
        commands.into_iter().enumerate().map(|(ordinal, command)| {
            tracing::debug!(
                item = u64::from(track.item),
                seq = seq.get(),
                current_segment = track.segment.id.get(),
                requested_when = ?when,
                paused_resume = ?track.resume,
                mark = ?track.mark,
                command = ?command,
                "lane command submitted"
            );
            #[cfg(feature = "usdt")]
            {
                let target_speed = match &command {
                    LaneCommand::SetSpeed(
                        SpeedCurve::Constant(speed) | SpeedCurve::Ramp { to: speed, .. },
                    ) => Some(*speed),
                    LaneCommand::SetSpeed(SpeedCurve::Steps(steps)) => {
                        steps.last().map(|(_, speed)| *speed)
                    }
                    _ => None,
                };
                if let Some(speed) = target_speed
                    && let Some(mark) = track.mark
                {
                    kithara_test_macros::probe_event!(
                        rate_requested,
                        request_revision = seq.get(),
                        target_rate_bits = speed.to_bits(),
                        session_frame = i64::from(mark.session)
                    );
                }
            }
            LaneOperation {
                seq,
                basis: basis.clone(),
                ordinal,
                when,
                segment: track.segment.id,
                command,
                applied: false,
            }
        }),
    );
}

fn accept_ready(track: &mut PlayerImpl, seq: Seq, data: &LaneApplied) {
    track.engine_latency = data.engine_latency;
    if let Some(ready) = data.ready
        && !matches!(track.status, TrackStatus::Failed { .. })
    {
        track.segment.report_ready(ready);
        if ready == track.segment.id
            && let Some(basis) = data.source_basis
        {
            track.source_basis = Some(basis);
            kithara_test_macros::probe_event!(
                lane_source_ready,
                item = u64::from(track.item),
                segment = ready.get(),
                lane_seq = seq.get(),
                source_revision = basis.source_revision,
                source_first_frame = basis.frame_offset
            );
        }
    }
}

fn apply_lane(track: &mut PlayerImpl, seq: Seq, at: LaneFrame, data: &LaneApplied) {
    track.segment.answer_request(seq, Ok(()));
    let operations = track.lane_commands.applied(seq, at, track.segment.id);
    for (requested_when, operation) in operations {
        tracing::debug!(
            item = u64::from(track.item),
            seq = seq.get(),
            actual_apply_segment = at.segment.get(),
            actual_apply_frame = at.frame,
            current_segment = track.segment.id.get(),
            requested_when = ?requested_when,
            paused_resume = ?track.resume,
            mark = ?track.mark,
            ready_segment = ?data.ready,
            command = ?operation.command,
            "lane command settled"
        );
        if let LaneCommand::Segment { id, from, .. } = operation.command
            && data.ready == Some(id)
            && id == track.segment.id
            && !track.segment.load_entry
            && !matches!(track.status, TrackStatus::Playing { .. })
            && let Some(origin) = track.extent.media_origin
        {
            track.position = from.saturating_sub(origin);
            if matches!(track.status, TrackStatus::Paused { .. }) {
                track.status = TrackStatus::Paused { at: track.position };
            }
        }
    }
    accept_ready(track, seq, data);
}

fn configuration_blocked(track: &PlayerImpl) -> bool {
    track.adoptions.cancelling() || track.speed_unanswered()
}

fn unchanged(track: &PlayerImpl, change: TrackSettingsChange, when: When<LaneFrame>) -> bool {
    match change {
        TrackSettingsChange::Speed(speed) => {
            matches!(when, When::Next) && unchanged_speed(track, speed)
        }
        TrackSettingsChange::Controls(_) => {
            let projected = track.settings.projected();
            let mut changed = projected;
            changed.apply_change(change);
            changed == projected
        }
    }
}

fn unchanged_speed(track: &PlayerImpl, speed: f32) -> bool {
    speed == track.settings.config().speed()
        && track.lane_commands.admission.is_none()
        && track
            .loading
            .as_ref()
            .is_none_or(|loading| loading.speed.is_none())
        && !track.lane_commands.operations().iter().any(|operation| {
            !operation.applied
                && match operation.command {
                    LaneCommand::SetSpeed(_) => operation.segment == track.segment.id,
                    LaneCommand::Segment { id, .. } => id == track.segment.id,
                    _ => false,
                }
        })
        && track
            .lane_commands
            .operations()
            .iter()
            .filter(|operation| {
                operation.applied
                    && match operation.command {
                        LaneCommand::SetSpeed(_) => operation.segment == track.segment.id,
                        LaneCommand::Segment { id, .. } => id == track.segment.id,
                        _ => false,
                    }
            })
            .max_by_key(|operation| (operation.when, operation.seq, operation.ordinal))
            .is_none_or(|operation| {
                matches!(
                    operation.command,
                    LaneCommand::SetSpeed(SpeedCurve::Constant(_))
                        | LaneCommand::Segment {
                            speed: SpeedCurve::Constant(_),
                            ..
                        }
                )
            })
}

fn speed_admission(
    track: &PlayerImpl,
    at: When<SessionFrame>,
    out: &Outbox<'_>,
) -> Result<Option<usize>, PlayError> {
    if track.scratching() || track.lane.sender().is_none() {
        return Err(PlayError::NotReady);
    }
    if !matches!(track.status, TrackStatus::Playing { .. }) {
        if at != When::Next {
            return Err(PlayError::Untimed);
        }
        if track.awaits_open() {
            return Ok(None);
        }
        track.speed_position()?;
        track.check_segment(out)?;
        return Ok(Some(usize::from(track.attached())));
    }
    track.lane_when(at, out)?;
    track.check_lane_room()?;
    Ok(Some(0))
}

fn notify_lane(track: &PlayerImpl) {
    if let Some(sender) = track.lane.sender() {
        sender.notify();
    }
}

fn stopping_or_fading_out(track: &PlayerImpl, at: Option<SessionFrame>, out: &Outbox<'_>) -> bool {
    let reachable = at.zip(out.pass()).is_some_and(|(at, pass)| {
        track
            .seat
            .slot()
            .and_then(|slot| pass.deck.slots.get(slot.index()))
            .and_then(|slot| slot.fade_end)
            .is_some_and(|end| end.is_after(at, pass.planned_tempo))
    });
    (track.fading_out && !reachable)
        || track.playback_commands.iter().any(|operation| {
            matches!(
                operation.action,
                Some(PlaybackAction::Stop | PlaybackAction::Detach)
            ) || operation.fade == Some(FadeDir::Out)
        })
}

fn restore_awaiting_prior(track: &mut PlayerImpl, prior: Option<Seq>) {
    let Some(prior) = prior else {
        return;
    };
    let unreceipted = track
        .lane_commands
        .operations()
        .iter()
        .any(|operation| operation.seq == prior && !operation.applied);
    if unreceipted {
        track.lane_commands.admission = Some(SpeedAdmission::Awaiting(prior));
    }
}

fn finish_speed(track: &mut PlayerImpl, seq: Seq) {
    match track.lane_commands.admission.take() {
        Some(SpeedAdmission::Preparing(mut candidate)) if candidate.prior == Some(seq) => {
            candidate.prior = None;
            track.lane_commands.admission = Some(SpeedAdmission::Preparing(candidate));
        }
        Some(SpeedAdmission::Preparing(candidate)) if candidate.seq == seq => {
            let prior = candidate.prior;
            drop(candidate);
            restore_awaiting_prior(track, prior);
        }
        Some(SpeedAdmission::Awaiting(accepted)) if accepted == seq => {}
        Some(admission) => track.lane_commands.admission = Some(admission),
        None => {}
    }
}

impl<'a> TrackSettingsExec<Outbox<'a>> for PlayerImpl {
    type At = When<SessionFrame>;
    type Output = Result<Option<Seq>, PlayError>;

    fn exec_live(
        &mut self,
        change: TrackSettingsChange,
        at: Self::At,
        out: &mut Outbox<'a>,
    ) -> Self::Output {
        self.configure(change, at, out)
    }

    fn exec_speed(&mut self, speed: f32, at: Self::At, out: &mut Outbox<'a>) -> Self::Output {
        self.configure(TrackSettingsChange::Speed(speed), at, out)
    }
}
