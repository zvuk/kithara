use kithara_abr::AbrHandle;
use kithara_command::{Live, Seq, Target, When};
use kithara_config::ConfigOwner;
use kithara_decode::TrackMetadata;
use kithara_events::TrackId;
use kithara_platform::sync::Arc;
use kithara_render::{
    LaneFrame, LaneProtocol, ServiceClass,
    bridge::{
        DeckPart, Fade, Slot, SlotMark, SlotOutputSnapshot, SlotSnapshot, SlotState, TrackClock,
    },
};
use kithara_signal::{AudioChunkInfo, FrameCount, SegmentId, SessionEpoch, SessionFrame};
use kithara_stream::PlayheadRead;

use super::{
    super::{
        outbox::Outbox,
        settings::{PlayerConfig, TrackSettings},
    },
    seat::Seat,
    segment::{Adoptions, Segment},
    state::{Extent, Lane, LaneCommands, Loading, PlaybackOperation, Position, TrackStatus},
};
use crate::{PlayError, resource::LaneGeometry};

/// The sole segment issuer and command producer for one track.
pub struct PlayerImpl {
    pub(super) item: TrackId,
    pub(super) seat: Seat,
    pub(super) class: ServiceClass,
    pub(super) lane: Lane,
    pub(super) settings: Live<TrackSettings, LaneProtocol>,
    pub(super) output: SlotOutputSnapshot,
    pub(super) status: TrackStatus,
    pub(super) loading: Option<Loading>,
    pub(super) segment: Segment,
    pub(super) issued_segment: SegmentId,
    pub(super) adoptions: Adoptions,
    pub(super) lane_commands: LaneCommands,
    pub(super) playback_commands: Vec<PlaybackOperation>,
    pub(super) play: Option<When<SessionFrame>>,
    pub(super) repeat: bool,
    pub(super) fading_out: bool,
    pub(super) clock: TrackClock,
    pub(super) seated_clock: TrackClock,
    pub(super) resume: Option<SlotMark>,
    pub(super) mark_epoch: Option<SessionEpoch>,
    pub(super) mark: Option<SlotMark>,
    pub(super) geometry: LaneGeometry,
    pub(super) engine_latency: FrameCount,
    pub(super) position: Position,
    pub(super) source_basis: Option<AudioChunkInfo>,
    pub(super) observed_source: Option<AudioChunkInfo>,
    pub(super) extent: Extent,
    pub(super) playhead: Option<Arc<dyn PlayheadRead>>,
    pub(super) abr: Option<AbrHandle>,
    pub(super) metadata: TrackMetadata,
}

impl PlayerImpl {
    /// Builds an idle track for its assigned item and mixer slot.
    /// # Errors
    /// Returns a refusal for invalid track settings.
    pub fn new(config: PlayerConfig) -> Result<Self, PlayError> {
        Ok(Self {
            item: config.item,
            seat: config.slot.map_or(Seat::Unseated, Seat::Named),
            class: ServiceClass::default(),
            lane: Lane::None,
            settings: Live::new(config.settings)?,
            output: SlotOutputSnapshot::default(),
            status: TrackStatus::Idle,
            loading: None,
            segment: Segment::issued(SegmentId::FIRST, None, config.settings.speed()),
            issued_segment: SegmentId::FIRST,
            adoptions: Adoptions::default(),
            lane_commands: LaneCommands::default(),
            playback_commands: Vec::new(),
            play: None,
            repeat: false,
            fading_out: false,
            clock: TrackClock::Media,
            seated_clock: TrackClock::Media,
            resume: None,
            mark_epoch: None,
            mark: None,
            geometry: LaneGeometry::default(),
            engine_latency: FrameCount::new(0),
            position: Position::ZERO,
            source_basis: None,
            observed_source: None,
            extent: Extent::default(),
            playhead: None,
            abr: None,
            metadata: TrackMetadata::default(),
        })
    }

    #[must_use]
    pub fn attached(&self) -> bool {
        matches!(self.seat, Seat::Attaching { .. } | Seat::Attached { .. })
    }

    pub(super) fn check_when(
        &self,
        at: When<SessionFrame>,
        out: &Outbox<'_>,
    ) -> Result<(), PlayError> {
        out.check_when(at)?;
        if let When::At(_) = at
            && self.seat.attached_at().is_none()
        {
            return Err(PlayError::Untimed);
        }
        Ok(())
    }

    pub(super) fn close_lane_admission(&mut self) {
        if self.lane.sender().is_none() {
            return;
        }
        self.settle_lane();
        self.cancel_speed();
        self.settings.abandon();
        self.lane.retire();
        self.playhead = None;
        self.lane_commands.clear();
        self.segment.ready = false;
        self.source_basis = None;
        self.observed_source = None;
        self.mark = None;
        self.resume = None;
    }

    pub(super) fn content_mark_position(&self, mark: SlotMark) -> Option<Position> {
        if mark.lane.frame == 0 {
            self.extent.media_origin.map(|origin| {
                if self.segment.load_entry && self.segment.origin == Some(mark.position) {
                    self.position
                } else {
                    mark.position.saturating_sub(origin)
                }
            })
        } else {
            self.content_position(mark.position)
        }
    }

    pub(super) fn content_position(&self, raw: Position) -> Option<Position> {
        Some(self.content_position_from(self.extent.media_origin?, raw))
    }

    pub(super) fn content_position_from(&self, origin: Position, raw: Position) -> Position {
        self.observed_source.map_or_else(
            || raw.saturating_sub(origin),
            |source| source.spec.elapsed_since(origin, raw),
        )
    }

    pub(super) fn finish_lane(&mut self) {
        self.settle_lane();
        self.lane_commands.admission = None;
        self.lane = Lane::None;
    }

    pub(super) fn jump_when(
        &self,
        at: SessionFrame,
        out: &Outbox<'_>,
    ) -> Result<When<LaneFrame>, PlayError> {
        let start = i64::from(at)
            .checked_sub(
                i64::try_from(self.geometry.declick.get())
                    .map_err(|error| PlayError::Internal(error.to_string()))?,
            )
            .map(SessionFrame::new)
            .ok_or(PlayError::Late)?;
        self.lane_when(When::At(start), out)
    }

    pub(super) fn lane_when(
        &self,
        at: When<SessionFrame>,
        out: &Outbox<'_>,
    ) -> Result<When<LaneFrame>, PlayError> {
        match at {
            When::Next => Ok(When::Next),
            When::Deferred => Err(PlayError::Internal(
                "the lane has no end-marker clock".into(),
            )),
            When::At(frame) => {
                self.check_when(at, out)?;
                let pass = out.pass().ok_or(PlayError::Untimed)?;
                let earliest = pass.earliest() + self.geometry.ring_depth + self.engine_latency;
                if frame < earliest {
                    tracing::debug!(requested = ?frame, ?earliest, pass_now = ?pass.now,
                        published = ?pass.deck.at, delivery = ?pass.delivery,
                        ring_depth = ?self.geometry.ring_depth, engine_latency = ?self.engine_latency,
                        "timed lane change has insufficient delivery lead");
                    return Err(PlayError::Late);
                }
                let mark = self.mark.ok_or(PlayError::Untimed)?;
                if mark.lane.segment != self.segment.id
                    || !matches!(self.status, TrackStatus::Playing { .. })
                {
                    return Err(PlayError::Untimed);
                }
                mark.lane_at(frame).map(When::At).ok_or(PlayError::Untimed)
            }
        }
    }

    /// A deferred repeat prepares the next segment while the deck plays the current one.
    pub(super) fn playback_segment(&self) -> &Segment {
        self.adoptions
            .inflight
            .iter()
            .find(|adoption| adoption.segment == self.segment.id)
            .and_then(|adoption| adoption.parked.as_ref())
            .map_or(&self.segment, |(segment, _)| segment)
    }

    pub(super) fn observe(&mut self, out: &Outbox<'_>) {
        self.mark_epoch = None;
        if self.loading.is_some() || self.seat.attached_at().is_none() {
            return;
        }
        if let Some(seat) = self.seat.slot()
            && let Some(pass) = out.pass()
            && let Some(slot) = pass.deck.slots.get(seat.index())
        {
            let segment = slot
                .binding
                .map_or(self.segment.id, |binding| binding.segment());
            if let Some(binding) = slot.binding {
                if binding.item() != self.item
                    || Some(binding.attachment()) != self.seat.attachment()
                    || Some(binding.epoch()) != pass.deck.epoch
                    || (segment != self.segment.id && segment != self.playback_segment().id)
                {
                    self.mark = None;
                    return;
                }
                self.output = slot.output;
            }
            self.observe_playback(slot, segment);
        }
    }

    fn observe_playback(&mut self, slot: &SlotSnapshot, segment: SegmentId) {
        self.mark = slot.mark.filter(|mark| mark.lane.segment == segment);
        if let Some(source) = slot.source.filter(|info| info.segment == segment)
            && !matches!(self.status, TrackStatus::Released)
        {
            if slot.state == SlotState::Playing {
                self.mark_epoch = slot.binding.map(|binding| binding.epoch());
            }
            if self.segment.id == segment && self.segment.origin.is_none() {
                self.segment.origin = Some(source.timestamp);
            }
            self.observed_source = Some(source);
            self.extent = Extent::of(Some(source));
        }
        if let Some(mark) = self.mark
            && slot.position.is_finite()
            && slot.position >= 0.0
            && let Some(position) = self.content_mark_position(mark)
        {
            self.position = position;
        }
    }

    pub(super) fn pause(
        &mut self,
        at: When<SessionFrame>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        self.check_when(at, out)?;
        self.withdraw_play();
        if !self.attached() {
            return Ok(None);
        }
        self.send_playback(
            at,
            vec![DeckPart::Stop {
                slot: self.seat()?,
                fade: Fade::Declick,
            }],
            out,
            None,
        )
    }

    pub(super) fn raw_position(&self, position: Position) -> Result<Position, PlayError> {
        self.extent
            .media_origin
            .and_then(|origin| origin.checked_add(position))
            .ok_or(PlayError::Untimed)
    }

    pub(super) fn reset_segments(&mut self) {
        self.select_segment(Segment::issued(
            SegmentId::FIRST,
            None,
            self.settings.config().speed(),
        ));
        self.issued_segment = SegmentId::FIRST;
    }

    pub(super) fn seat(&self) -> Result<Slot, PlayError> {
        self.seat.slot().ok_or(PlayError::NoActiveSlot)
    }

    pub(super) fn select_segment(&mut self, segment: Segment) {
        if segment.id != self.segment.id {
            self.cancel_speed();
        }
        self.segment = segment;
        self.lane_commands.invalidate_end();
    }

    pub(super) fn speed_position(&self) -> Result<Position, PlayError> {
        if let Some(mark) = self
            .resume
            .or(self.mark)
            .filter(|mark| mark.lane.segment == self.segment.id)
        {
            return Ok(mark.position);
        }
        self.segment.origin.ok_or(PlayError::Untimed)
    }

    #[must_use]
    pub fn status(&self) -> TrackStatus {
        self.status
    }

    /// Whether this track has work that needs the output clock.
    #[must_use]
    pub fn wants_output(&self) -> bool {
        self.play.is_some()
            || !self.playback_commands.is_empty()
            || self
                .loading
                .as_ref()
                .is_some_and(|loading| loading.opened.is_none() || self.seat.slot().is_some())
            || matches!(
                self.status,
                TrackStatus::Loading | TrackStatus::Playing { .. } | TrackStatus::Faded { .. }
            )
            || (self.lane.sender().is_some()
                && self.segment.request_seq().is_some()
                && !self.segment.ready
                && !matches!(
                    self.status,
                    TrackStatus::Failed { .. } | TrackStatus::Released
                ))
    }

    pub(super) fn withdraw_play(&mut self) {
        self.play = None;
        if let Some(attaching) = self.seat.attaching_mut() {
            attaching.play = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_signal::AudioSpec;
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn unconsumed_source_retains_exact_entry_before_native_frame_progress() {
        let mut track = PlayerImpl::new(PlayerConfig {
            item: TrackId::allocate(),
            slot: None,
            settings: TrackSettings::default(),
        })
        .expect("valid track");
        let spec = AudioSpec::stereo(NonZeroU32::new(44_100).expect("native rate"));
        let origin = Position::from_millis(12);
        let raw = Position::from_nanos(512_009_070);
        track.position = Position::from_millis(500);
        track.status = TrackStatus::Loaded;
        track.segment.origin = Some(raw);
        track.segment.load_entry = true;
        track.extent.media_origin = Some(origin);
        track.observed_source = Some(AudioChunkInfo {
            spec,
            media_origin: Some(origin),
            ..AudioChunkInfo::default()
        });
        let mut mark = SlotMark {
            session: SessionFrame::new(15_872),
            lane: LaneFrame {
                segment: SegmentId::FIRST,
                frame: 0,
            },
            position: raw,
        };
        assert_ne!(raw - origin, track.position);
        assert_eq!(track.content_mark_position(mark), Some(track.position));
        mark.lane.frame = 1;
        mark.position = raw + spec.duration_for(1).expect("one native frame");
        assert_eq!(
            track.content_mark_position(mark),
            Some(Position::from_nanos(500_031_745))
        );
        mark.lane.frame = 0;
        mark.position = origin + Position::from_secs(8);
        assert_eq!(
            track.content_mark_position(mark),
            Some(Position::from_secs(8))
        );

        track.select_segment(Segment::issued(SegmentId::FIRST.next(), Some(raw), 1.0));
        mark.lane.segment = track.segment.id;
        mark.position = raw;
        assert_eq!(
            track.content_mark_position(mark),
            Some(Position::from_nanos(500_009_070))
        );
    }
}
