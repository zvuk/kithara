use kithara_command::{Batch, Outcome, Seq, Target, When};
use kithara_config::ConfigOwner;
use kithara_render::{
    CrossfadeEnvelope, LaneCommand,
    bridge::{DeckEvent, DeckPart, DeckProtocol, Fade, FadeDir, PlaybackFault, Returned, Slot},
};
use kithara_signal::SessionFrame;
use kithara_sync::SpeedCurve;
use tracing::warn;

use super::{
    super::outbox::{Bound, Outbox, Player, Settled, TrackReceipt},
    core::PlayerImpl,
    segment::{Adoption, Segment},
    state::{
        PlaybackAction, PlaybackOperation, PlaybackQuery, Position, TrackCommand, TrackSnapshot,
        TrackStatus,
    },
};
use crate::PlayError;

impl Player for PlayerImpl {
    type Command = TrackCommand;
    type Snapshot = TrackSnapshot;

    fn entry(&self, bound: Bound) -> Option<SessionFrame> {
        if self.preparation_closed() {
            return None;
        }
        if matches!(
            self.status,
            TrackStatus::Loading
                | TrackStatus::Loaded
                | TrackStatus::Paused { .. }
                | TrackStatus::Faded { .. }
        ) && !self.segment.ready
        {
            return None;
        }
        match bound {
            Bound::AtOrAfter(frame) | Bound::AtOrBefore(frame) => Some(frame),
        }
    }

    fn apply(
        &mut self,
        command: TrackCommand,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        self.observe(out);
        self.settle_lane();
        if !matches!(command, TrackCommand::Release)
            && let Some(failure) = self.preparation_failure()
        {
            return Err(PlayError::Lane(failure));
        }
        let jump = match &command {
            TrackCommand::Jump { at, .. } | TrackCommand::Align { at, .. } => Some(*at),
            _ => None,
        };
        let retires_scratch = matches!(
            &command,
            TrackCommand::Load { .. }
                | TrackCommand::Seek { .. }
                | TrackCommand::SetHostRate { .. }
                | TrackCommand::Supersede
                | TrackCommand::Release
        );
        let conflicts = matches!(
            &command,
            TrackCommand::Play { .. }
                | TrackCommand::Pause { .. }
                | TrackCommand::Seek { .. }
                | TrackCommand::SetHostRate { .. }
                | TrackCommand::Jump { .. }
                | TrackCommand::Align { .. }
                | TrackCommand::Fade { .. }
                | TrackCommand::PlayAfter { .. }
                | TrackCommand::Release
                | TrackCommand::Seat { .. }
                | TrackCommand::Supersede
        );
        if self.speed_unanswered() && conflicts && !matches!(&command, TrackCommand::Release) {
            return Err(PlayError::NotReady);
        }
        let sent = match command {
            TrackCommand::GainProgram(program) => self.gain_program(program, out),
            TrackCommand::Load { item, position } => self.load(item, position, out),
            command @ (TrackCommand::Play { .. }
            | TrackCommand::Pause { .. }
            | TrackCommand::Seek { .. }
            | TrackCommand::SetHostRate { .. }
            | TrackCommand::Jump { .. }
            | TrackCommand::Align { .. }
            | TrackCommand::Fade { .. }
            | TrackCommand::PlayAfter { .. }
            | TrackCommand::Supersede) => self.apply_transport(command, out),
            TrackCommand::Configure(change, at) => self.configure(change, at, out),
            TrackCommand::SetSpeed { speed, at } => self.set_speed(speed, at, out),
            TrackCommand::AdmitSpeed { speed, at } => self.admit_speed(speed, at, out, None),
            TrackCommand::ProposeSpeed {
                speed,
                at,
                participant,
            } => self.admit_speed(speed, at, out, Some(participant)),
            TrackCommand::Release => self.release_track(out),
            TrackCommand::Seat { slot, at } => self.seat_at(slot, at, out),
            TrackCommand::Clock(clock) => {
                self.clock = clock;
                self.sync_clock(out)
            }
        };
        if let (Some(at), Ok(Some(seq))) = (jump, &sent) {
            self.schedule_scratch_exit(*seq, at);
        }
        if retires_scratch && sent.is_ok() {
            self.supersede_scratch(out.is_grouped());
        }
        if conflicts && sent.is_ok() {
            self.cancel_speed();
        }
        sent
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, out: &mut Outbox<'_>) -> Settled {
        match receipt {
            TrackReceipt::Loaded(receipt) => {
                self.observe(out);
                self.opened(receipt, out)
            }
            TrackReceipt::Deck {
                seq,
                outcome,
                batch,
            } if batch.basis.iter().any(|&(slot, _)| Some(slot) == self.seat.slot())
                || batch.commands.iter().any(|part| matches!(part,
                    DeckPart::GainProgram { slot, binding, .. } if Some(*slot) == self.seat.slot() && binding.item() == self.item)) => {
                let attaching = self
                    .seat
                    .attaching()
                    .is_some_and(|attach| attach.seq == Some(seq));
                let adopting = self.adoptions.includes(seq);
                let playback = self.playback_commands.iter().position(|operation| {
                    operation.seq == Some(seq)
                        && operation
                            .basis
                            .iter()
                            .all(|basis| batch.basis.contains(basis))
                });
                if !attaching && !adopting && playback.is_none() {
                    if matches!(outcome, Outcome::Applied { .. }) {
                        self.settle_returned(seq, batch, out);
                    }
                    return Settled::Pending;
                }
                let mut transport_current = self
                    .seat
                    .attaching()
                    .filter(|attach| attach.seq == Some(seq))
                    .is_none_or(|attach| !attach.obsolete);
                if let Some(index) = playback {
                    let operation = self.playback_commands.remove(index);
                    transport_current &= !operation.obsolete;
                    self.settle_playback(&operation, outcome, batch, seq);
                }
                self.observe(out);
                transport_current &= !self.preparation_closed();
                self.applied(seq, outcome, batch, transport_current, out)
            }
            TrackReceipt::Deck { .. } => Settled::Pending,
            TrackReceipt::Event(event) => {
                self.observe(out);
                self.settle_event(event, out)
            }
        }
    }

    fn tick(&mut self, now: SessionFrame, out: &mut Outbox<'_>) {
        self.observe(out);
        self.settle_lane();
        self.advance_scratch(now);
        self.fail_preparation(now);
        self.publish_speed(out);
        self.adopt_newest_epoch(out);
        self.promote(out);
        self.retry_clock(out);
        if self.lane.retiring() {
            if let Err(error) = self.release_lane(out) {
                warn!(%error, "lane release waits for room");
            }
        } else if self.seat.releasing()
            && self.seat.attaching().is_none()
            && self.playback_commands.is_empty()
        {
            if let Err(error) = self.release_track(out) {
                warn!(%error, "released replacement waits to detach");
            }
        } else if self.attached()
            && self.segment.ready
            && let Some(at) = self.play
        {
            match self.play(at, out) {
                Ok(Some(_)) => self.play = None,
                Ok(None) => {}
                Err(error) => warn!(%error, "ready start was rejected"),
            }
        }
    }

    fn snapshot(&self) -> TrackSnapshot {
        TrackSnapshot {
            output: self.output,
            item: self.item,
            slot: self.seat.slot(),
            status: self.status,
            pending_playing: self.play.map(|_| true).or_else(|| {
                self.playback_commands
                    .iter()
                    .rev()
                    .filter(|operation| !operation.obsolete)
                    .find_map(|operation| operation.action)
                    .map(|action| action == PlaybackAction::Start)
            }),
            controls: self.settings.config().controls(),
            speed: self
                .consumed_speed()
                .unwrap_or_else(|_| self.settings.config().speed()),
            position: self.position,
            duration: self.extent.duration,
            cached: self
                .playhead
                .as_ref()
                .map_or(Position::ZERO, |playhead| playhead.cached()),
            abr: self.abr.clone(),
            metadata: self.metadata.clone(),
            mark: self.mark,
            engine_latency: self.engine_latency,
            ring_depth: self.geometry.ring_depth,
            lane_room: self.lane_room(),
            pending_lane: self
                .lane_commands
                .operations()
                .iter()
                .any(|operation| !operation.applied)
                || self
                    .loading
                    .as_ref()
                    .is_some_and(|loading| loading.speed.is_some() || loading.host_rate.is_some()),
            attached: self.attached(),
            declick: self.geometry.declick,
        }
    }
}

impl PlayerImpl {
    /// Sends a clock the seated slot has not taken yet, such as one a full
    /// deck queue refused on an earlier pass.
    fn retry_clock(&mut self, out: &mut Outbox<'_>) {
        if let Err(error) = self.sync_clock(out) {
            warn!(%error, "track clock waits for deck room");
        }
    }

    fn apply_transport(
        &mut self,
        command: TrackCommand,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        match command {
            TrackCommand::Play { at } => self.play(at, out),
            TrackCommand::Pause { at } => self.pause(at, out),
            TrackCommand::Seek { to } => {
                if self.status == TrackStatus::Idle {
                    self.position = to;
                    return Ok(None);
                }
                let to = self.raw_position(to)?;
                self.segment(to, None, out)
            }
            TrackCommand::SetHostRate { rate } => self.set_host_rate(rate, out),
            TrackCommand::Jump { to, at } => {
                let to = self.raw_position(to)?;
                let when = self.jump_when(at, out)?;
                self.send_lane(LaneCommand::Jump { to }, when).map(Some)
            }
            TrackCommand::Align { to, speed, at } => self.align(to, speed, at, out),
            TrackCommand::Fade { at, envelope, dir } => self.fade(at, envelope, dir, out),
            TrackCommand::PlayAfter { track } => self.play_after(track, out),
            TrackCommand::Supersede => self.supersede(out),
            _ => unreachable!("transport dispatch accepts only transport commands"),
        }
    }

    fn fade(
        &mut self,
        at: When<SessionFrame>,
        envelope: CrossfadeEnvelope,
        dir: FadeDir,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let slot = self.seat()?;
        if !self.joins_staged_attachment(at, dir, out) {
            self.check_when(at, out)?;
        }

        let stopping = dir == FadeDir::In && self.stop_pending(slot, at, out);
        let playing = matches!(self.status, TrackStatus::Playing { .. }) && !stopping;
        let fade = DeckPart::Fade {
            slot,
            envelope,
            dir,
        };
        match dir {
            _ if playing => self.send_playback(at, vec![fade], out, None),
            FadeDir::In => self.send_playback(
                at,
                vec![DeckPart::Start {
                    slot,
                    fade: Fade::Crossfade(envelope),
                }],
                out,
                None,
            ),
            FadeDir::Out => self.withdraw_start(at, fade, out),
        }
    }

    /// Whether a fade-in at `at` joins the staged replacement attachment's group.
    fn joins_staged_attachment(
        &self,
        at: When<SessionFrame>,
        dir: FadeDir,
        out: &Outbox<'_>,
    ) -> bool {
        dir == FadeDir::In
            && out.is_grouped()
            && self
                .seat
                .attaching()
                .is_some_and(|attach| attach.seq.is_none() && attach.replacement && attach.at == at)
    }

    /// Whether the slot's admitted playback at `at` ends in a stop.
    fn stop_pending(&self, slot: Slot, at: When<SessionFrame>, out: &Outbox<'_>) -> bool {
        let basis = out.deck_basis(slot, at);
        self.pending_playback_action(slot, basis, PlaybackQuery::Admission)
            .is_some_and(|(_, action)| action == PlaybackAction::Stop)
    }

    /// Fades out a track that is not sounding: the fade cancels a start still
    /// outstanding, and the start the track owes is withdrawn once sent.
    fn withdraw_start(
        &mut self,
        at: When<SessionFrame>,
        fade: DeckPart,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let start_outstanding = self
            .playback_commands
            .iter()
            .rev()
            .find_map(|operation| operation.action)
            == Some(PlaybackAction::Start);
        let sent = if start_outstanding {
            self.send_playback(at, vec![fade], out, None)?
        } else {
            None
        };

        self.withdraw_play();
        Ok(sent)
    }

    fn play_after(&mut self, track: Slot, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        if Some(track) == self.seat.slot() {
            return self.repeat_after(out);
        }
        self.send_playback(
            When::Deferred,
            vec![DeckPart::Chain {
                from: track,
                to: self.seat()?,
            }],
            out,
            None,
        )
    }

    fn repeat_after(&mut self, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        let slot = self.seat()?;
        if out.is_grouped() {
            return Err(PlayError::Internal(
                "a repeat adoption cannot join a timed group".into(),
            ));
        }
        self.check_lane_room()?;
        if out.deck_available() == 0 {
            return Err(PlayError::Full("deck"));
        }
        let parked_position = match self.resume.or(self.mark) {
            Some(mark) if mark.lane.segment == self.segment.id => mark.position,
            _ => self.raw_position(self.position)?,
        };
        let parked = (self.segment.id, parked_position);
        let segment = self.issued_segment.next();
        let lane_seq = self.send_lane(
            LaneCommand::Segment {
                id: segment,
                from: Position::ZERO,
                speed: SpeedCurve::Constant(self.projected_settings().speed()),
            },
            When::Deferred,
        )?;
        self.issued_segment = segment;
        let seq = out.deferred(vec![DeckPart::Adopt { slot, segment }])?;
        self.select_segment(
            Segment::issued(
                segment,
                Some(Position::ZERO),
                self.projected_settings().speed(),
            )
            .with_request(lane_seq),
        );
        self.playback_commands.clear();
        self.repeat = true;
        self.adoptions.inflight.push(Adoption {
            seq,
            caller: seq,
            segment,
            parked: Some(parked),
            cancelled: false,
        });
        Ok(Some(seq))
    }

    fn supersede(&mut self, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        if self.adoptions.parking() && self.lane_room() == 0 {
            return Err(PlayError::Full("lane"));
        }
        out.supersede(self.seat()?)?;
        self.adoptions.cancel_parked();
        self.adoptions.newest_epoch = None;
        self.repeat = false;
        Ok(None)
    }

    fn settle_returned(&mut self, seq: Seq, batch: &Batch<DeckProtocol>, out: &mut Outbox<'_>) {
        if self.seat.attachment().is_some_and(|birth| seq > birth)
            && self.status != TrackStatus::Released
            && batch.commands.iter().any(|part| {
                matches!(part, DeckPart::Returned(Returned::Pcm { slot, .. })
                if Some(*slot) == self.seat.slot())
            })
        {
            if !self.preparation_closed() {
                self.status = TrackStatus::Released;
            }
            self.seat.detached();
            self.mark = None;
            self.leave_deck();
            if let Err(error) = self.release_lane(out) {
                warn!(%error, "lane release waits for dispatcher room");
            }
        }
    }

    fn settle_playback(
        &mut self,
        operation: &PlaybackOperation,
        outcome: &Outcome<DeckProtocol>,
        batch: &Batch<DeckProtocol>,
        seq: Seq,
    ) {
        if matches!(outcome, Outcome::Applied { .. })
            && let Some(slot) = self.seat.slot()
            && let Some((_, basis)) = operation.basis.iter().find(|(named, _)| *named == slot)
        {
            if operation.action.is_some() {
                self.obsolete_playback_ancestors(slot, *basis);
            } else if batch.commands.iter().any(|part| {
                matches!(part,
            DeckPart::Fade { slot: named, .. } if *named == slot)
            }) && let Some((ancestor, _)) =
                self.pending_playback_action(slot, *basis, PlaybackQuery::Receipt)
                && let Some(ancestor) = self.playback_commands.get_mut(ancestor)
            {
                ancestor.transparent = ancestor.transparent.max(Some(seq));
            }
        }
    }

    fn settle_event(&mut self, event: DeckEvent, out: &mut Outbox<'_>) -> Settled {
        if !self.attached() || matches!(self.status, TrackStatus::Failed { .. }) {
            return Settled::Pending;
        }
        match event {
            DeckEvent::Failed { slot, at, fault } if Some(slot) == self.seat.slot() => {
                if let TrackStatus::Playing { since } = self.status
                    && at.frames_since(since).is_some()
                {
                    self.retire_scratch();
                    self.status = TrackStatus::Failed { at, fault };
                    self.fading_out = false;
                    self.cancel_speed();
                }
            }
            DeckEvent::Ended { slot, at } if Some(slot) == self.seat.slot() && !self.repeat => {
                self.retire_scratch();
                self.status = TrackStatus::Ended { at };
                self.fading_out = false;
                self.cancel_speed();
            }
            DeckEvent::Faded { slot, at }
                if Some(slot) == self.seat.slot()
                    && !matches!(
                        self.status,
                        TrackStatus::Ended { .. } | TrackStatus::Paused { .. }
                    )
                    && !matches!(self.status, TrackStatus::Playing { since }
                        if at.frames_since(since).is_none()) =>
            {
                self.retire_scratch();
                self.status = TrackStatus::Faded { at };
                self.fading_out = false;
                self.cancel_speed();
            }
            DeckEvent::UnderrunStarted { slot, item, .. }
            | DeckEvent::UnderrunEnded { slot, item, .. }
                if Some(slot) == self.seat.slot()
                    && item == self.item
                    && self.loading.is_none() =>
            {
                self.mark = out
                    .pass()
                    .and_then(|pass| pass.deck.slots.get(slot.index()))
                    .and_then(|slot| slot.mark);
            }
            _ => {}
        }
        self.promote(out);
        Settled::Pending
    }

    fn fail_preparation(&mut self, now: SessionFrame) {
        if self.status != TrackStatus::Released
            && let Some(failure) = self.preparation_failure()
        {
            if !matches!(self.status, TrackStatus::Failed { .. }) {
                self.retire_scratch();
                self.status = TrackStatus::Failed {
                    at: now,
                    fault: PlaybackFault::Source(failure),
                };
            }
            self.segment.ready = false;
            self.withdraw_play();
            self.adoptions.newest_epoch = None;
            self.repeat = false;
            self.fading_out = false;
            if let Some(attaching) = self.seat.attaching_mut() {
                attaching.obsolete = true;
            }
        }
    }
}
