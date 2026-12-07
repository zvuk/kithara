use std::num::NonZeroU32;

use kithara_command::{Batch, Outcome, Rejection, Seq, When};
use kithara_render::{
    LaneCommand, LaneFrame,
    bridge::{DeckPart, DeckProtocol, DeckRefusal, FadeDir, Returned, SlotMark},
};
use kithara_signal::SessionFrame;
use kithara_sync::SpeedCurve;
use tracing::warn;

use super::{
    super::{
        outbox::{Outbox, Settled, rejection},
        settings::TrackSettingsChange,
    },
    core::PlayerImpl,
    segment::{Adoption, Segment},
    state::{Position, TrackStatus},
};
use crate::PlayError;

impl PlayerImpl {
    pub(super) fn segment(
        &mut self,
        from: Position,
        rate: Option<NonZeroU32>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let load_entry = self.segment.load_entry;
        let sent = self.segment_with(
            from,
            rate,
            SpeedCurve::Constant(self.projected_settings().speed()),
            out,
        );
        if rate.is_some() {
            self.segment.load_entry = load_entry;
        }
        sent
    }

    pub(super) fn segment_with(
        &mut self,
        from: Position,
        rate: Option<NonZeroU32>,
        mut speed: SpeedCurve,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let final_speed = super::geometry::check_curve(&mut speed)?;
        let change = TrackSettingsChange::Speed(final_speed);
        let starting_speed = self.segment_start_speed(&speed)?;
        self.check_segment(out)?;
        let attached = self.attached();
        let origin = if rate.is_some() {
            self.speed_position().ok()
        } else {
            Some(from)
        };
        let segment = self.issued_segment.next();
        let command = rate.map_or(
            LaneCommand::Segment {
                id: segment,
                from,
                speed,
            },
            |rate| LaneCommand::SetHostRate { id: segment, rate },
        );
        let commands = match starting_speed {
            Some(speed) => vec![LaneCommand::SetSpeed(SpeedCurve::Constant(speed)), command],
            None => vec![command],
        };
        let seq = self.send_lane_batch(commands, When::Next)?;
        self.issued_segment = segment;
        if rate.is_none() {
            self.settings.track(seq, When::Next, change);
        }
        self.select_segment(
            Segment::issued(segment, origin, starting_speed.unwrap_or(final_speed))
                .with_request(seq),
        );
        self.observed_source = None;
        self.mark = None;
        self.resume = None;
        if self.seat.slot().is_none() && self.loading.is_some() {
            self.status = TrackStatus::Loading;
        }
        if attached {
            let adopt = out
                .deck_owned(
                    When::Next,
                    vec![DeckPart::Adopt {
                        slot: self.seat()?,
                        segment,
                    }],
                )
                .map_err(|(error, _parts)| error)?;
            if let Some(adopt) = adopt {
                self.adoptions.inflight.push(Adoption {
                    seq: adopt,
                    caller: adopt,
                    segment,
                    parked: None,
                    cancelled: false,
                });
            }
            return Ok(adopt);
        }
        Ok(Some(seq))
    }

    pub(super) fn execute_speed(
        &mut self,
        speed: SpeedCurve,
        target: f32,
        when: When<LaneFrame>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if !matches!(self.status, TrackStatus::Playing { .. }) {
            let unopened = !self.attached();
            if let Some(loading) = self
                .loading
                .as_mut()
                .filter(|loading| unopened && loading.opened.is_none())
            {
                loading.speed = Some((speed, target));
                return Ok(None);
            }
            let load_entry = self.segment.load_entry;
            let sent = self.segment_with(self.speed_position()?, None, speed, out);
            self.segment.load_entry = load_entry;
            return sent;
        }
        let seq = self.send_speed_programme(vec![LaneCommand::SetSpeed(speed)], when)?;
        self.settings
            .track(seq, when, TrackSettingsChange::Speed(target));
        Ok(Some(seq))
    }

    fn segment_start_speed(&self, speed: &SpeedCurve) -> Result<Option<f32>, PlayError> {
        Ok(match speed {
            SpeedCurve::Ramp { .. } => Some(self.consumed_speed()?),
            SpeedCurve::Steps(steps) if steps.first().is_some_and(|(at, _)| *at > 0) => {
                Some(self.consumed_speed()?)
            }
            _ => None,
        })
    }

    pub(super) fn check_segment(&self, out: &Outbox<'_>) -> Result<(), PlayError> {
        let attached = self.attached();
        if attached && out.is_grouped() {
            return Err(PlayError::Internal(
                "a segment adoption cannot join a timed group".into(),
            ));
        }
        let lane = self.lane.sender().ok_or(PlayError::NotReady)?;
        if lane.available() == 0 {
            return Err(PlayError::Full("lane"));
        }
        if attached && out.deck_available() == 0 {
            return Err(PlayError::Full("deck"));
        }
        Ok(())
    }

    pub(super) fn applied(
        &mut self,
        seq: Seq,
        outcome: &Outcome<DeckProtocol>,
        batch: &mut Batch<DeckProtocol>,
        transport_current: bool,
        out: &mut Outbox<'_>,
    ) -> Settled {
        let attaching = self
            .seat
            .attaching()
            .copied()
            .filter(|attach| attach.seq == Some(seq));
        let mut answered = attaching.map_or(seq, |attach| attach.caller);
        if let Some(adoption) = self.adoptions.take(seq) {
            answered = adoption.caller;
            if let Some(settled) = self.apply_adoption(&adoption, outcome, out) {
                return settled;
            }
        }
        let at = match outcome {
            Outcome::Applied { at, .. } => *at,
            Outcome::Rejected(reason) => {
                if attaching.is_some() {
                    let returned = self.reject_attachment(batch, out);
                    if !returned {
                        return Settled::Rejected {
                            seq: answered,
                            reason: Rejection::Refused(PlayError::Internal(
                                "rejected attachment did not return its original PCM".into(),
                            )),
                        };
                    }
                }
                return Settled::Rejected {
                    seq: answered,
                    reason: rejection(reason, |refusal| PlayError::Deck(*refusal)),
                };
            }
        };
        if attaching.is_some() {
            self.seat.land(seq, at);
            self.loading = None;
            if transport_current {
                self.status = TrackStatus::Loaded;
            }
        }
        self.settle_parts(batch, attaching.is_some(), transport_current, at, out);
        self.promote(out);
        Settled::Applied { seq: answered, at }
    }

    fn apply_adoption(
        &mut self,
        adoption: &Adoption,
        outcome: &Outcome<DeckProtocol>,
        out: &mut Outbox<'_>,
    ) -> Option<Settled> {
        if self.preparation_closed() {
            self.repeat = false;
            return Some(Settled::Pending);
        }
        if adoption.cancelled {
            if adoption.segment == self.segment.id
                && matches!(outcome, Outcome::Rejected(Rejection::Stale))
                && let Some((segment, position)) = adoption.parked
            {
                let seq = match self.send_lane(
                    LaneCommand::Segment {
                        id: segment,
                        from: position,
                        speed: SpeedCurve::Constant(self.projected_settings().speed()),
                    },
                    When::Next,
                ) {
                    Ok(seq) => seq,
                    Err(error) => {
                        return Some(Settled::Rejected {
                            seq: adoption.caller,
                            reason: Rejection::Refused(error),
                        });
                    }
                };
                self.select_segment(
                    Segment::issued(segment, Some(position), self.segment.speed).with_request(seq),
                );
                self.observed_source = None;
            }
            self.repeat = false;
            return Some(Settled::Pending);
        }
        if matches!(
            outcome,
            Outcome::Rejected(Rejection::Stale | Rejection::Refused(DeckRefusal::Outdated { .. }))
        ) {
            self.adoptions.newest_epoch = Some(adoption.caller);
            self.adopt_newest_epoch(out);
            return Some(Settled::Pending);
        }
        if matches!(outcome, Outcome::Applied { .. }) && adoption.segment == self.segment.id {
            self.repeat = false;
            if matches!(self.status, TrackStatus::Ended { .. }) {
                self.status = TrackStatus::Loaded;
            }
        }
        None
    }

    fn settle_parts(
        &mut self,
        batch: &Batch<DeckProtocol>,
        attaching: bool,
        transport_current: bool,
        at: SessionFrame,
        out: &mut Outbox<'_>,
    ) {
        let dependent_applied = self.seat.attaching().is_some_and(|attach| attach.obsolete)
            && !self.preparation_closed();
        if self.seat.attached_at().is_none() && !dependent_applied {
            return;
        }
        for part in &batch.commands {
            if transport_current {
                settle_transport_part(self, part, at);
            }
            match part {
                DeckPart::Returned(Returned::SourceContinued {
                    to,
                    mark,
                    media_origin,
                }) if Some(*to) == self.seat.slot() && mark.lane.segment == self.segment.id => {
                    self.mark = Some(*mark);
                    self.position = self.content_position_from(*media_origin, mark.position);
                    self.observe(out);
                }
                DeckPart::Returned(Returned::Pcm { slot, .. })
                    if Some(*slot) == self.seat.slot() && !attaching =>
                {
                    self.released(out);
                }
                _ => {}
            }
        }
    }

    fn stopped(&mut self, resume: Option<SlotMark>) {
        self.resume = resume.filter(|mark| mark.lane.segment == self.segment.id);
        if let Some(position) = self
            .resume
            .and_then(|mark| self.content_mark_position(mark))
        {
            self.position = position;
        }
        self.status = TrackStatus::Paused { at: self.position };
        self.fading_out = false;
        self.cancel_speed();
    }

    /// Drops what the track holds only while its deck plays it.
    pub(super) fn leave_deck(&mut self) {
        self.segment.ready = false;
        self.play = None;
        self.fading_out = false;
        self.playback_commands.clear();
        self.adoptions.clear();
    }

    fn released(&mut self, out: &mut Outbox<'_>) {
        self.status = TrackStatus::Released;
        self.seat.detached();
        self.mark = None;
        self.leave_deck();
        if let Err(error) = self.release_lane(out) {
            warn!(%error, "lane release waits for dispatcher room");
        }
    }

    pub(super) fn adopt_newest_epoch(&mut self, out: &mut Outbox<'_>) {
        if self.preparation_closed() {
            self.adoptions.newest_epoch = None;
            return;
        }
        let Some(caller) = self.adoptions.newest_epoch else {
            return;
        };
        if out.deck_available() == 0 {
            return;
        }
        let Some(slot) = self.seat.slot() else {
            return;
        };
        match out.deck_owned(
            When::Next,
            vec![DeckPart::Adopt {
                slot,
                segment: self.segment.id,
            }],
        ) {
            Ok(Some(seq)) => {
                self.adoptions.inflight.push(Adoption {
                    seq,
                    caller,
                    segment: self.segment.id,
                    parked: None,
                    cancelled: false,
                });
                self.adoptions.newest_epoch = None;
            }
            Ok(None) => {}
            Err((error, _parts)) => warn!(%error, "the latest segment's adoption waits for room"),
        }
    }

    pub(super) fn release_lane(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError> {
        self.close_lane_admission();
        if let Some(lane) = self.lane.release_needed() {
            match out.release(lane) {
                Ok(seq) => self.lane.releasing(Some(seq)),
                // Dispatcher teardown retires residents before closing its inbox.
                Err(PlayError::Closed) => self.finish_lane(),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

fn settle_transport_part(track: &mut PlayerImpl, part: &DeckPart, at: SessionFrame) {
    match part {
        DeckPart::Start { slot, .. } | DeckPart::Chain { to: slot, .. }
            if Some(*slot) == track.seat.slot() =>
        {
            track.status = TrackStatus::Playing { since: at };
            track.fading_out = false;
            track.resume = None;
        }
        DeckPart::Fade { slot, dir, .. } if Some(*slot) == track.seat.slot() => {
            track.fading_out = *dir == FadeDir::Out
                && matches!(
                    track.status,
                    TrackStatus::Playing { since } if at.frames_since(since).is_some()
                );
        }
        DeckPart::Returned(Returned::Stopped { slot, resume })
            if Some(*slot) == track.seat.slot() =>
        {
            track.stopped(*resume);
        }
        _ => {}
    }
}
