use std::{num::NonZeroU32, ops::Range};

use kithara_dsp::{
    fade::{FadeCurve, gains_at},
    interp,
};
use num_traits::AsPrimitive;

use super::{
    drone::DronePool,
    envelope::EnvelopeState,
    filter::{ChunkMod, FilterSlot},
    modulate::{LfoState, ModValues},
};
use crate::{
    Direction, ModRoute, SampleBacking, SlotId, VoiceFilter, VoiceId, ZeroRateMode, consts,
    control::Trigger, engine::DfdPool,
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Span {
    end: i64,
    start: i64,
    wrapped: bool,
}

impl Span {
    pub(crate) fn within(range: &Range<usize>, frames: usize) -> Option<Self> {
        (range.start < range.end && range.end <= frames).then(|| Self {
            end: range.end.as_(),
            start: range.start.as_(),
            wrapped: false,
        })
    }

    fn fold(&mut self, direction: Direction, position: f64) -> f64 {
        let (start, end): (f64, f64) = (self.start.as_(), self.end.as_());
        let crossed = match direction {
            Direction::Forward => position >= end,
            Direction::Reverse => position < start,
        };
        if crossed {
            self.wrapped = true;
            start + (position - start).rem_euclid(end - start)
        } else {
            position
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StepOutcome {
    pub(crate) live: bool,
    pub(crate) failures: usize,
    pub(crate) underruns: usize,
}

pub(crate) struct VoiceRender<'engine> {
    pub(crate) dfd: &'engine mut DfdPool,
    pub(crate) drones: &'engine mut DronePool,
    pub(crate) filter: &'engine mut FilterSlot,
    pub(crate) backing: &'engine SampleBacking,
    pub(crate) routes: &'engine [ModRoute],
    pub(crate) rate: NonZeroU32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Voice {
    pub(crate) envelope: EnvelopeState,
    pub(crate) lfo: LfoState,
    pub(crate) dfd: Option<usize>,
    pub(crate) drone: Option<usize>,
    pub(crate) span: Option<Span>,
    pub(crate) slot: SlotId,
    pub(crate) bus: usize,
    pub(crate) filter: VoiceFilter,
    pub(crate) id: VoiceId,
    pub(crate) zero_rate: ZeroRateMode,
    pub(crate) gain: f32,
    rate: f64,
    direction: Direction,
    position: f64,
    drone_fade: u32,
}

impl Voice {
    pub(crate) fn start(
        start: &Trigger<'_>,
        frames: usize,
        span: Option<Span>,
        rate: NonZeroU32,
        dfd: Option<usize>,
        drone: Option<usize>,
        bus: usize,
    ) -> Self {
        Self {
            envelope: EnvelopeState::start(start.adsr, rate),
            lfo: LfoState::start(start.lfo),
            dfd,
            drone,
            span,
            slot: start.slot,
            bus,
            filter: start.filter,
            id: start.voice,
            zero_rate: start.zero_rate,
            gain: start.gain,
            rate: start.rate,
            direction: start.direction,
            position: match start.direction {
                Direction::Forward => 0.0,
                Direction::Reverse => frames.saturating_sub(1).as_(),
            },
            drone_fade: consts::DRONE_FADE_FRAMES * u32::from(start.rate == 0.0),
        }
    }

    pub(crate) fn set_rate(&mut self, rate: f64) {
        self.rate = rate;
        if rate != 0.0 && self.drone_fade == 0 {
            self.drone = None;
        }
    }

    pub(crate) fn scrub(&mut self, position: f64, frames: usize) {
        if let Some(span) = &mut self.span {
            span.wrapped = false;
        }
        self.position = position.clamp(0.0, frames.saturating_sub(1).as_());
    }

    pub(crate) fn render(
        &mut self,
        ctx: &mut VoiceRender<'_>,
        planes: &mut [&mut [f32]],
        range: Range<usize>,
    ) -> StepOutcome {
        ctx.filter.bind_voice(self.id);
        let mut outcome = StepOutcome {
            live: !self.envelope.is_done() && ctx.backing.frames() > 0,
            ..StepOutcome::default()
        };
        let mut samples = [[0.0; consts::VOICE_CHUNK]; consts::MAX_CHANNELS];
        let mut amps = [0.0; consts::VOICE_CHUNK];
        let mut mods = ChunkMod {
            cutoffs_oct: [0.0; consts::VOICE_CHUNK],
            q_offsets: [0.0; consts::VOICE_CHUNK],
            len: 0,
        };
        let output_rate = f64::from(ctx.rate.get());
        let ratio = f64::from(ctx.backing.spec().sample_rate.get()) / output_rate;
        let end: f64 = ctx.backing.frames().as_();
        for start in range.clone().step_by(consts::VOICE_CHUNK) {
            if !outcome.live {
                break;
            }
            mods.len = 0;
            for (i, amp) in amps.iter_mut().take(range.end - start).enumerate() {
                let Some(env) = self.envelope.next_gain(ctx.rate) else {
                    outcome.live = false;
                    break;
                };
                let m = ModValues::evaluate(ctx.routes, self.lfo.next_sample(output_rate), env);
                let before = (outcome.underruns, outcome.failures);
                let frame = self.sample_channels(ctx, planes.len(), &mut outcome);
                for (plane, value) in samples.iter_mut().zip(frame) {
                    plane[i] = value;
                }
                *amp = if before == (outcome.underruns, outcome.failures) {
                    self.gain * env * m.gain_scale
                } else {
                    0.0
                };
                mods.cutoffs_oct[i] = m.cutoff_oct;
                mods.q_offsets[i] = m.q_offset;
                mods.len += 1;
                self.advance(m.pitch_oct, ratio);
                if self.envelope.is_done() || !(0.0..end).contains(&self.position) {
                    outcome.live = false;
                    break;
                }
            }
            ctx.filter
                .process_chunk(self.filter, &mut samples, &mods, ctx.rate);
            for (dst, src) in planes.iter_mut().zip(&samples) {
                for (i, &amp) in amps[..mods.len].iter().enumerate() {
                    let mixed = dst[start + i] + src[i] * amp;
                    if mixed.is_finite() {
                        dst[start + i] = mixed;
                    }
                }
            }
        }
        outcome
    }

    fn advance(&mut self, octaves: f64, ratio: f64) {
        if self.rate == 0.0 {
            return;
        }
        let mut rate = self.rate;
        if octaves != 0.0 {
            rate *= octaves.exp2();
        }
        let step = rate.min(consts::MAX_RATE) * ratio;
        let moved = match self.direction {
            Direction::Forward => self.position + step,
            Direction::Reverse => self.position - step,
        };
        self.position = self
            .span
            .as_mut()
            .map_or(moved, |s| s.fold(self.direction, moved));
    }

    fn sample_channels(
        &mut self,
        ctx: &mut VoiceRender<'_>,
        out_channels: usize,
        outcome: &mut StepOutcome,
    ) -> [f32; consts::MAX_CHANNELS] {
        let mut dry = [0.0; consts::MAX_CHANNELS];
        if self.rate == 0.0 {
            self.drone_fade = (self.drone_fade + 1).min(consts::DRONE_FADE_FRAMES);
        } else {
            self.drone_fade = self.drone_fade.saturating_sub(1);
            if self.drone_fade == 0 {
                self.drone = None;
            }
        }
        if self.drone_fade < consts::DRONE_FADE_FRAMES {
            ctx.read_backing(self, out_channels, &mut dry, outcome);
        }
        if self.drone_fade == 0 {
            return dry;
        }
        let last: i64 = ctx.backing.frames().saturating_sub(1).as_();
        let center: i64 = self.position.floor().as_();
        let half: i64 = (consts::DRONE_WINDOW_FRAMES / 2).as_();
        let channels = usize::from(ctx.backing.spec().channels());
        let slot = self
            .drone
            .expect("invariant: active fade reserves a spectral slot");
        let wet = ctx.drones.sample_frame(slot, channels, |channel, window| {
            for (offset, sample) in window.iter_mut().enumerate() {
                let offset: i64 = offset.as_();
                let frame = self.tap(center.saturating_add(offset).saturating_sub(half), last);
                *sample = ctx.backing.resident_sample(channel, frame).unwrap_or(0.0);
            }
        });
        if self.drone_fade >= consts::DRONE_FADE_FRAMES {
            return wet;
        }
        let fade: f32 = self.drone_fade.as_();
        let span: f32 = consts::DRONE_FADE_FRAMES.as_();
        let (g_dry, g_wet) = gains_at(FadeCurve::EqualPower3dB, fade / span);
        for (d, &w) in dry[..out_channels].iter_mut().zip(&wet[..out_channels]) {
            *d = d.mul_add(g_dry, w * g_wet);
        }
        dry
    }

    fn tap(&self, index: i64, last: i64) -> usize {
        if let Some(span) = self.span
            && ((index >= span.end && (span.wrapped || self.direction == Direction::Forward))
                || (index < span.start && (span.wrapped || self.direction == Direction::Reverse)))
        {
            return (span.start + (index - span.start).rem_euclid(span.end - span.start)).as_();
        }
        index.clamp(0, last).as_()
    }
}

impl VoiceRender<'_> {
    fn read_backing(
        &mut self,
        voice: &Voice,
        out_channels: usize,
        out: &mut [f32; consts::MAX_CHANNELS],
        outcome: &mut StepOutcome,
    ) {
        let last: i64 = self.backing.frames().saturating_sub(1).as_();
        let floor = voice.position.floor();
        let (base, frac): (i64, f64) = (floor.as_(), voice.position - floor);
        let [prev, curr, next] = [base - 1, base, base + 1].map(|i| voice.tap(i, last));
        match self.backing {
            SampleBacking::Resident(slice) => {
                let chs = slice.channels().max(1);
                for (ch, dst) in out.iter_mut().enumerate().take(out_channels) {
                    let p = slice.plane(ch % chs);
                    *dst = if frac == 0.0 {
                        p[curr]
                    } else {
                        interp::quadratic([p[prev], p[curr], p[next]], frac)
                    };
                }
            }
            SampleBacking::Dfd(dfd) => self.dfd.interpolate(
                voice.dfd,
                dfd,
                ([prev, curr, next], frac),
                (out_channels, out, outcome),
            ),
        }
    }
}
