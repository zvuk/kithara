use std::num::NonZeroU32;

use kithara_command::{Outcome, Receipt, Rejection, Seq, When};
use kithara_config::ConfigOwner;
use kithara_render::{
    Dispatched, DispatcherProtocol, LaneCommand, LoadRequest, Loaded, ServiceClass,
    bridge::{DeckPart, Fade},
};
use kithara_signal::SegmentId;
use kithara_sync::SpeedCurve;
use tracing::warn;

use super::{
    super::{
        outbox::{Outbox, Settled, rejection},
        settings::TrackSettingsChange,
    },
    core::PlayerImpl,
    seat::{Attaching, Seat},
    segment::Segment,
    state::{Extent, Lane, Loading, Position, TrackStatus},
};
use crate::{OpenedTrack, PlayError, ResourceLoad, SourceFailure};

impl PlayerImpl {
    fn accept_opened(
        &mut self,
        seq: Seq,
        loaded: Loaded<OpenedTrack>,
        out: &mut Outbox<'_>,
    ) -> Settled {
        self.lane.loaded(loaded.lane);
        self.abr = loaded.opened.abr;
        self.metadata = *loaded.opened.metadata;
        if self.lane.retiring() {
            self.loading = None;
            if let Err(error) = self.release_lane(out) {
                warn!(%error, "released open waits for dispatcher room");
            }
            return Settled::Pending;
        }
        self.playhead = Some(loaded.opened.playhead);
        self.engine_latency = loaded.engine_latency;
        if self.segment.id == SegmentId::FIRST {
            self.segment.ready = true;
        }
        let pcm = loaded.opened.pcm;
        let opened_rate = pcm.spec().sample_rate;
        let prepared = pcm.next_chunk_info();
        if let Some(meta) = prepared.filter(|meta| meta.segment == self.segment.id) {
            self.segment.origin = Some(meta.timestamp);
        }
        self.source_basis = prepared;
        self.observed_source = prepared;
        self.extent = Extent::of(prepared);
        self.segment.load_entry = true;
        if let Some(loading) = self.loading.as_mut() {
            loading.opened = Some(pcm);
        }
        if self.preparation_failure().is_some() {
            self.loading = None;
            if let Err(error) = self.release_lane(out) {
                warn!(%error, "released open waits for dispatcher room");
            }
            return Settled::Pending;
        }
        self.reserved_ready();
        let (speed, pending_rate) = self.loading.as_mut().map_or((None, None), |loading| {
            (loading.speed.take(), loading.host_rate.take())
        });
        let host_rate = out
            .pass()
            .and_then(|pass| pass.output.sample_rate.measured)
            .and_then(NonZeroU32::new)
            .or(pending_rate)
            .filter(|&rate| rate != opened_rate);
        let entry = self.apply_opened_overrides(speed, host_rate, out);
        if let Err(error) = entry.and_then(|()| self.attach(out)) {
            self.loading = None;
            self.status = TrackStatus::Idle;
            if let Err(error) = self.release_lane(out) {
                warn!(%error, "refused open waits for dispatcher room");
            }
            return Settled::Rejected {
                seq,
                reason: Rejection::Refused(error),
            };
        }
        self.promote(out);
        Settled::Pending
    }

    pub(super) fn apply_opened_overrides(
        &mut self,
        speed: Option<(SpeedCurve, f32)>,
        host_rate: Option<NonZeroU32>,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        let Some(rate) = host_rate else {
            return match speed {
                Some((speed, target)) => {
                    self.execute_speed(speed, target, When::Next, out).map(drop)
                }
                None => Ok(()),
            };
        };
        let Some(origin) = self.segment.origin else {
            if let Some((speed, target)) = speed {
                self.execute_speed(speed, target, When::Next, out)?;
            }
            self.segment(self.position, Some(rate), out)?;
            return Ok(());
        };
        let (final_speed, commands, track_speed) =
            self.opened_rate_plan(speed, origin, rate, out)?;
        let load_entry = self.segment.load_entry;
        let segment = self.issued_segment.next();
        let entry_speed = entry_speed_for(&commands, final_speed);
        let seq = self.send_lane_batch(commands, When::Next)?;
        self.issued_segment = segment;
        if track_speed {
            self.settings
                .track(seq, When::Next, TrackSettingsChange::Speed(final_speed));
        }
        self.select_segment(Segment::issued(segment, Some(origin), entry_speed).with_request(seq));
        self.segment.load_entry = load_entry;
        self.observed_source = None;
        self.mark = None;
        self.resume = None;
        if self.seat.slot().is_none() && self.loading.is_some() {
            self.status = TrackStatus::Loading;
        }
        Ok(())
    }

    fn opened_rate_plan(
        &self,
        speed: Option<(SpeedCurve, f32)>,
        origin: Position,
        rate: NonZeroU32,
        out: &Outbox<'_>,
    ) -> Result<(f32, Vec<LaneCommand>, bool), PlayError> {
        let (speed_curve, final_speed, starting_speed, track_speed) = match speed {
            Some((mut curve, _)) => {
                let final_speed = super::geometry::check_curve(&mut curve)?;
                let starting_speed = self.segment_start_speed(&curve)?;
                (Some(curve), final_speed, starting_speed, true)
            }
            None => (None, self.projected_settings().speed(), None, false),
        };
        self.check_segment(out)?;
        let segment = self.issued_segment.next();
        let entry_speed = starting_speed.unwrap_or(final_speed);
        let mut commands = vec![
            LaneCommand::Segment {
                id: segment,
                from: origin,
                speed: SpeedCurve::Constant(entry_speed),
            },
            LaneCommand::SetHostRate { id: segment, rate },
        ];
        if track_speed {
            if let Some(start) = starting_speed {
                commands.push(LaneCommand::SetSpeed(SpeedCurve::Constant(start)));
            }
            if let Some(curve) = speed_curve {
                commands.push(LaneCommand::SetSpeed(curve));
            }
        }
        Ok((final_speed, commands, track_speed))
    }

    pub(super) fn attach(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError> {
        if out.is_grouped() || self.seat.attaching().is_some() {
            return Ok(());
        }
        let Some(loading) = self.loading.as_mut() else {
            return Ok(());
        };
        let Some(slot) = self.seat.slot() else {
            return Ok(());
        };
        if out.deck_available() == 0 {
            return Err(PlayError::Full("deck"));
        }
        let Some(pcm) = loading.opened.take() else {
            return Ok(());
        };
        let seq = loading.seq;
        let at = When::Next;
        let mut parts = self.seated_with_clock(
            slot,
            vec![DeckPart::Attach {
                slot,
                item_id: self.item,
                pcm,
                segment: self.segment.id,
            }],
        );
        let start = self.play.is_some() && self.segment.ready;
        if start {
            parts.push(DeckPart::Start {
                slot,
                fade: Fade::Declick,
            });
        }
        match out.deck_owned(at, parts) {
            Ok(attach) => {
                self.seat = Seat::Attaching {
                    slot,
                    attach: Attaching {
                        seq: attach,
                        caller: seq,
                        at,
                        replacement: false,
                        play: if start { self.play.take() } else { None },
                        obsolete: false,
                    },
                    releasing: false,
                };
                Ok(())
            }
            Err((error, mut parts)) => {
                self.restore_attachment(&mut parts);
                Err(error)
            }
        }
    }

    pub(super) fn load(
        &mut self,
        item: ResourceLoad,
        position: Position,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if self.status != TrackStatus::Idle {
            return Err(PlayError::Internal("a track loads once".into()));
        }
        if !matches!(self.lane, Lane::None) || !self.lane_commands.receipts.is_empty() {
            return Err(PlayError::NotReady);
        }
        if out.dispatcher_available() == 0 {
            return Err(PlayError::Full("dispatcher"));
        }
        let (lane, inbox) = item.lane_channel();
        let geometry = item.lane_geometry()?;
        self.class = if self.seat.slot().is_some() {
            ServiceClass::Warm
        } else {
            ServiceClass::Idle
        };
        let seq = out.load(LoadRequest {
            item,
            position,
            inbox,
            class: self.class,
            start: self.settings.config().lane_start(),
        })?;
        self.lane = Lane::Opening(lane);
        self.reset_segments();
        self.mark = None;
        self.resume = None;
        self.geometry = geometry;
        self.position = position;
        self.source_basis = None;
        self.observed_source = None;
        self.loading = Some(Loading {
            seq,
            opened: None,
            speed: None,
            host_rate: None,
        });
        self.status = TrackStatus::Loading;
        Ok(Some(seq))
    }

    pub(super) fn opened(
        &mut self,
        receipt: Receipt<DispatcherProtocol<ResourceLoad>>,
        out: &mut Outbox<'_>,
    ) -> Settled {
        let seq = receipt.seq();
        if self.lane.release_seq() == Some(seq) {
            self.settle_release(&receipt);
            return Settled::Pending;
        }
        if !self
            .loading
            .as_ref()
            .is_some_and(|loading| loading.seq == seq)
        {
            return Settled::Pending;
        }
        let (outcome, _) = receipt.into();
        match outcome {
            Outcome::Applied {
                data: Dispatched::Loaded(loaded),
                ..
            } => self.accept_opened(seq, loaded, out),
            Outcome::Rejected(refused) => {
                self.loading = None;
                self.close_lane_admission();
                self.finish_lane();
                self.reset_segments();
                if self.status != TrackStatus::Released {
                    self.status = TrackStatus::Idle;
                }
                Settled::Rejected {
                    seq,
                    reason: rejection(&refused, |refusal| {
                        PlayError::ItemFailed(SourceFailure::classify(refusal))
                    }),
                }
            }
            Outcome::Applied { .. } => Settled::Rejected {
                seq,
                reason: Rejection::Refused(PlayError::Internal(
                    "a load received a non-load answer".into(),
                )),
            },
        }
    }

    pub(super) fn promote(&mut self, out: &mut Outbox<'_>) {
        let class = match self.status {
            TrackStatus::Playing { .. } => ServiceClass::Audible,
            TrackStatus::Ended { .. } | TrackStatus::Faded { .. } => ServiceClass::Idle,
            _ if self.seat.slot().is_some() && self.class == ServiceClass::Idle => {
                ServiceClass::Warm
            }
            _ => return,
        };
        if self.class != class
            && let Some(lane) = self.lane.resident()
        {
            match out.prioritize(lane, class) {
                Ok(_) => self.class = class,
                Err(error) => warn!(%error, "a track waits to publish its service class"),
            }
        }
    }

    pub(super) fn reserved_ready(&mut self) {
        if !self.preparation_closed()
            && self.seat.slot().is_none()
            && self.segment.ready
            && self
                .loading
                .as_ref()
                .is_some_and(|loading| loading.opened.is_some())
        {
            self.status = TrackStatus::Loaded;
        }
    }

    pub(super) fn restore_attachment(&mut self, parts: &mut Vec<DeckPart>) -> bool {
        let Some(loading) = self.loading.as_mut() else {
            return false;
        };
        let Some(index) = parts.iter().position(|part| {
            matches!(part,
                DeckPart::Attach { slot, .. } | DeckPart::Replace { slot, .. } if Some(*slot) == self.seat.slot()
            )
        }) else {
            return false;
        };
        let (DeckPart::Attach { pcm, .. } | DeckPart::Replace { pcm, .. }) = parts.remove(index)
        else {
            unreachable!("the selected attachment carries PCM");
        };
        loading.opened = Some(pcm);
        true
    }

    pub(super) fn set_host_rate(
        &mut self,
        rate: NonZeroU32,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let unopened = !self.attached();
        if let Some(loading) = self
            .loading
            .as_mut()
            .filter(|loading| unopened && loading.opened.is_none())
        {
            loading.host_rate = Some(rate);
            return Ok(None);
        }
        self.segment(self.position, Some(rate), out)
    }

    pub(super) fn settle_release(&mut self, receipt: &Receipt<DispatcherProtocol<ResourceLoad>>) {
        match receipt.outcome() {
            Outcome::Applied {
                data: Dispatched::Released,
                ..
            } => {
                self.finish_lane();
            }
            Outcome::Rejected(Rejection::Unanswered) => self.finish_lane(),
            Outcome::Rejected(reason) => {
                self.lane.releasing(None);
                warn!(?reason, "dispatcher refused lane release");
            }
            Outcome::Applied { .. } => {
                let seq = receipt.seq();
                self.lane.releasing(None);
                warn!(?seq, "lane release received a non-release answer");
            }
        }
    }
}

fn entry_speed_for(commands: &[LaneCommand], fallback: f32) -> f32 {
    match commands.first() {
        Some(LaneCommand::Segment {
            speed: SpeedCurve::Constant(speed),
            ..
        }) => *speed,
        _ => fallback,
    }
}
