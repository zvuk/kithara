use std::{num::NonZeroU32, ops::Range};

use bon::bon;
use kithara_command::Seq;
use kithara_dsp::param::SmootherConfig;
use kithara_events::TrackId;
use kithara_platform::time::Duration;
use kithara_signal::{FrameCount, SegmentId, SessionFrame, SourceElapsed};
use kithara_warp::RenderContext;

use super::{PlayerResource, RtSink, fade::TrackFade, gate::TrackGate, output::SlotOutput};
use crate::{
    CrossfadeCurve, CrossfadeEnvelope,
    CrossfadeLength::Seconds,
    CrossfadeSettings,
    bridge::{DeckEvent, Fade, FadeDir, SlotMark, SlotState, TrackClock},
    consts::DEFAULT_DECLICK,
    envelope::MusicalDeadline,
};

#[derive(Clone, Copy, Default)]
enum StopState {
    #[default]
    Idle,
    Pending {
        seq: Seq,
        deadline: SessionFrame,
        musical: Option<MusicalDeadline>,
    },
    Done {
        seq: Seq,
        resume: Option<SlotMark>,
    },
}

/// A slot's packet consumer and session-time envelope.
pub struct PlayerTrack {
    pub(super) item_id: TrackId,
    pub(super) resource: PlayerResource,
    pub(super) fade: TrackFade,
    pub(super) gate: TrackGate,
    pub(super) state: SlotState,
    pub(super) gap: u32,
    pub(super) deferred_gap_start: Option<(SessionFrame, Option<Duration>)>,
    /// Lane frames dropped to pay the current dropout under session time.
    pub(super) paid: u32,
    pub(super) clock: TrackClock,
    pub(super) output: SlotOutput,
    pub(super) attachment: Option<Seq>,
    stop: StopState,
    sample_rate: NonZeroU32,
    declick: SmootherConfig,
}

#[bon]
impl PlayerTrack {
    #[builder]
    #[must_use]
    pub fn new(
        #[builder(finish_fn)] pcm: Box<crate::PcmReceiver>,
        item_id: TrackId,
        sample_rate: NonZeroU32,
        attachment: Option<Seq>,
        #[builder(default = DEFAULT_DECLICK)] declick: SmootherConfig,
        #[builder(default = SegmentId::FIRST)] segment: SegmentId,
    ) -> Self {
        let mut resource = PlayerResource::new(pcm);
        resource.select_segment(segment);
        Self {
            item_id,
            resource,
            fade: TrackFade::default(),
            gate: TrackGate::new(false, declick, sample_rate),
            state: SlotState::Stopped,
            gap: 0,
            deferred_gap_start: None,
            paid: 0,
            clock: TrackClock::Media,
            output: SlotOutput::default(),
            attachment,
            stop: StopState::Idle,
            sample_rate,
            declick,
        }
    }

    pub(crate) fn adopt(&mut self, segment: SegmentId) {
        let ended = self.state == SlotState::Ended;
        self.resource.select_segment(segment);
        self.clear_gap();
        if ended {
            self.start(Fade::Declick);
        } else if self.state == SlotState::Playing {
            self.gate.steer(false);
            self.gate.snap();
            self.gate.steer(true);
        }
    }

    pub(crate) fn advance(&mut self, range: Range<usize>, sink: &mut RtSink<'_>) {
        let fading_out = self.fade.is_fading_out();
        let remaining = self.fade.remaining();
        self.fade.advance(range.len());
        if fading_out && self.fade.settled() && self.fade.gain() == 0.0 {
            if self.state == SlotState::Playing {
                self.state = SlotState::Stopped;
            }
            self.shut();
            let offset = usize::try_from(remaining).unwrap_or(usize::MAX);
            self.finish_underrun(range.start.saturating_add(offset), sink);
            if !self.fade.is_material_cut() {
                sink.report(DeckEvent::Faded {
                    slot: sink.slot,
                    at: sink.at(range.start.saturating_add(offset)),
                });
            }
        }
        if let StopState::Pending { deadline, .. } = self.stop
            && deadline <= sink.at(range.end)
        {
            self.settle_stop(deadline);
        }
    }

    pub(super) const fn clear_gap(&mut self) {
        self.gap = 0;
        self.deferred_gap_start = None;
        self.paid = 0;
    }

    /// Takes over the logical slot `old` sounds: its envelope, gain program,
    /// clock and transport carry over, leaving `old` with this track's fresh ones.
    pub(in crate::rt) fn continue_slot(&mut self, old: &mut Self) {
        std::mem::swap(&mut self.fade, &mut old.fade);
        std::mem::swap(&mut self.gate, &mut old.gate);
        std::mem::swap(&mut self.output, &mut old.output);
        self.clock = old.clock;
        self.state = old.state;
        self.resource.set_playing(self.state == SlotState::Playing);
    }

    fn envelope(&self, fade: Fade) -> Option<CrossfadeEnvelope> {
        match fade {
            Fade::Declick => CrossfadeSettings {
                duration: Seconds(self.declick.smooth_seconds.max(0.0)),
                curve: CrossfadeCurve::Linear,
                depth: 0.0,
                position: 0.5,
            }
            .admit(SessionFrame::new(0), None),
            Fade::Crossfade(envelope) => Some(envelope),
        }
    }

    pub fn fade(&mut self, envelope: CrossfadeEnvelope, dir: FadeDir) {
        match dir {
            FadeDir::In => self.fade.fade_in(envelope, self.sample_rate),
            FadeDir::Out => self.fade.fade_out(envelope, self.sample_rate),
        }
    }

    pub(super) fn finish_stop(&mut self, at: SessionFrame) {
        if let StopState::Pending { seq, .. } = self.stop {
            self.stop = StopState::Done {
                seq,
                resume: self.resource.mark(at),
            };
        }
    }

    pub(in crate::rt) fn material_cut(&mut self) {
        self.fade.material_out(
            CrossfadeSettings {
                duration: Seconds(crate::bridge::protocol::MATERIAL_CUT_SECONDS),
                curve: CrossfadeCurve::Linear,
                depth: 0.0,
                position: 0.5,
            },
            self.sample_rate,
        );
    }

    pub(in crate::rt) fn recover_material(&mut self) {
        if self.fade.is_material_cut()
            && matches!(self.state, SlotState::Playing | SlotState::Stopped)
        {
            let settings = CrossfadeSettings {
                duration: Seconds(crate::bridge::protocol::MATERIAL_CUT_SECONDS),
                curve: CrossfadeCurve::Linear,
                depth: 0.0,
                position: 0.5,
            };
            self.start(Fade::Crossfade(CrossfadeEnvelope::physical(settings)));
        }
    }

    pub(crate) fn frames_until_boundary(&self, at: SessionFrame) -> Option<usize> {
        let packet = (self.state == SlotState::Playing)
            .then(|| self.resource.frames_until_boundary())
            .flatten();
        let fade = self
            .fade
            .is_fading_out()
            .then(|| usize::try_from(self.fade.remaining()).unwrap_or(usize::MAX));
        let stop = match self.stop {
            StopState::Pending { deadline, .. } => Some(
                deadline
                    .frames_since(at)
                    .map_or(0, |frames| usize::try_from(frames).unwrap_or(usize::MAX)),
            ),
            StopState::Idle | StopState::Done { .. } => None,
        };
        [packet, fade, stop].into_iter().flatten().min()
    }

    #[must_use]
    pub fn gain(&self) -> f32 {
        if self.state == SlotState::Playing {
            self.fade.gain()
        } else {
            0.0
        }
    }

    pub(crate) fn interrupt_stop(&mut self, at: SessionFrame) {
        self.finish_stop(at);
    }

    #[must_use]
    pub(crate) fn into_pcm(mut self) -> (Box<crate::PcmReceiver>, Option<crate::PcmPacket>) {
        self.resource.set_playing(false);
        (self.resource.receiver, self.resource.packet)
    }

    /// The lane frame sounding on `session` with its source position.
    /// During a dropout, a session-time track holds its stop frame.
    /// It re-enters as if the lane had kept running.
    #[must_use]
    pub fn mark(&self, session: SessionFrame) -> Option<SlotMark> {
        self.resource
            .mark(session - FrameCount::new(usize::try_from(self.owed()).ok()?))
    }

    /// Lane frames the track still drops before it plays: the dropout's
    /// unpaid frames under session time, none under media time.
    pub(in crate::rt) const fn owed(&self) -> u32 {
        match self.clock {
            TrackClock::Session => self.gap.saturating_sub(self.paid),
            TrackClock::Media => 0,
        }
    }

    #[must_use]
    pub fn position(&self) -> f64 {
        self.resource
            .position()
            .and_then(|point| point.seconds_at(0))
            .unwrap_or(0.0)
    }

    pub(crate) fn prepare_fade(&mut self, context: &RenderContext<'_>, at: SessionFrame) {
        self.fade.prepare(context, at);
        if let StopState::Pending {
            deadline,
            musical: Some(musical),
            ..
        } = &mut self.stop
            && let Some(anchor) = context.anchor_at(at)
            && let Some(frame) = musical.project(anchor, at)
        {
            *deadline = frame;
        }
    }

    /// The clock in force when PCM returns decides the whole dropout, so a
    /// switch lands the same on any frame inside it.
    pub(crate) const fn set_clock(&mut self, clock: TrackClock) {
        self.clock = clock;
    }

    pub fn set_host_sample_rate(&mut self, sample_rate: NonZeroU32) {
        self.fade.update_sample_rate(sample_rate);
        self.gate.update_sample_rate(sample_rate);
        self.sample_rate = sample_rate;
    }

    fn settle_stop(&mut self, at: SessionFrame) {
        self.finish_stop(at);
        self.silence();
    }

    pub(in crate::rt) fn shut(&mut self) {
        self.gate.steer(false);
        self.gate.snap();
        self.resource.set_playing(false);
    }

    fn silence(&mut self) {
        self.state = SlotState::Stopped;
        self.shut();
        self.fade.stop();
    }

    pub(crate) fn snap_gate(&mut self) {
        self.gate.snap();
    }

    pub(in crate::rt) fn sounding_source(
        &self,
        at: SessionFrame,
    ) -> Option<(TrackId, SourceElapsed)> {
        if self.state != SlotState::Playing || !matches!(self.stop, StopState::Idle) {
            return None;
        }
        self.mark(at)?;
        let origin = self.resource.source_info()?.media_origin?;
        let position = self.resource.position()?.elapsed_at(0, origin)?;
        Some((self.item_id, position))
    }

    pub(in crate::rt) fn stages_item(&self, item: TrackId) -> bool {
        self.state == SlotState::Stopped && self.item_id == item
    }

    pub fn start(&mut self, fade: Fade) {
        let Some(envelope) = self.envelope(fade) else {
            return;
        };
        self.fade.fade_in(envelope, self.sample_rate);
        if self.fade.remaining() == 0 {
            self.fade.play(self.sample_rate);
        }
        self.gate.steer(true);
        self.gate.snap();
        self.state = SlotState::Playing;
        self.clear_gap();
        self.resource.set_playing(true);
    }

    #[must_use]
    pub const fn state(&self) -> SlotState {
        self.state
    }

    pub(crate) fn stop(&mut self, seq: Seq, fade: Fade, at: SessionFrame) {
        self.clear_gap();
        if self.state == SlotState::Playing {
            let Some(envelope) = self.envelope(fade) else {
                return;
            };
            match fade {
                Fade::Declick => self.fade.declick_out(envelope.settings(), self.sample_rate),
                Fade::Crossfade(envelope) => self.fade.fade_out(envelope, self.sample_rate),
            }
            let frames = i64::try_from(self.fade.remaining()).unwrap_or(i64::MAX);
            self.stop = StopState::Pending {
                seq,
                deadline: SessionFrame::new(i64::from(at).saturating_add(frames)),
                musical: MusicalDeadline::new(envelope),
            };
            if self.fade.remaining() > 0 {
                return;
            }
        } else {
            self.stop = StopState::Pending {
                seq,
                deadline: at,
                musical: None,
            };
        }
        self.settle_stop(at);
    }

    pub(super) const fn stopping(&self) -> bool {
        matches!(self.stop, StopState::Pending { .. })
    }

    pub(crate) fn take_stop(&mut self) -> Option<(Seq, Option<SlotMark>)> {
        let StopState::Done { seq, resume } = self.stop else {
            return None;
        };
        self.stop = StopState::Idle;
        Some((seq, resume))
    }

    delegate::delegate! {
        to self.fade {
            #[call(end)]
            pub(in crate::rt) fn fade_end(&self, at: SessionFrame) -> Option<crate::FadeEnd>;
        }
        to self.resource {
            pub(in crate::rt) fn packets(&self) -> impl Iterator<Item = (&crate::PcmPacket, usize)>;
            pub(in crate::rt) fn trim_cut(&mut self, frames: usize, budget: &mut usize) -> bool;
            pub(in crate::rt) fn cut_closed(&self) -> bool;
            pub(crate) fn waits_offline(&self) -> bool;
            pub(crate) fn refill(&mut self, budget: &mut usize) -> Option<&crate::worker::PcmReceiver>;
            #[must_use]
            pub(crate) fn source_info(&self) -> Option<kithara_signal::AudioChunkInfo>;
            #[must_use]
            pub fn visible_origin(&self) -> Option<Duration>;
            #[must_use]
            pub fn media_origin(&self) -> Option<Duration>;
            #[must_use]
            pub fn decoded_frontier(&self) -> f64;
            #[must_use]
            pub fn segment(&self) -> SegmentId;
            #[call(refresh_mark)]
            pub(crate) fn recycle_obsolete(&mut self, budget: &mut usize);
        }
    }
}
