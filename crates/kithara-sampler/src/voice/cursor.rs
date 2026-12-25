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
    Direction, ModRoute, SampleBacking, SlotId, Start, VoiceFilter, VoiceId, ZeroRateMode, consts,
    engine::DfdPool,
};

type ChunkPlanes = [[f32; consts::VOICE_CHUNK]; consts::MAX_CHANNELS];
type ChunkAmps = [f32; consts::VOICE_CHUNK];
type ChunkBuf = (ChunkPlanes, ChunkAmps, ChunkMod);

#[derive(Clone, Copy, Debug)]
pub(crate) struct Span {
    start: i64,
    end: i64,
}

impl Span {
    pub(crate) fn within(range: &Range<usize>, frames: usize) -> Option<Self> {
        (range.start < range.end && range.end <= frames).then(|| Self {
            start: range.start.as_(),
            end: range.end.as_(),
        })
    }

    const fn len(self) -> i64 {
        self.end - self.start
    }

    fn fold(self, direction: Direction, position: f64) -> f64 {
        let (start, end): (f64, f64) = (self.start.as_(), self.end.as_());
        let crossed = match direction {
            Direction::Forward => position >= end,
            Direction::Reverse => position < start,
        };
        if crossed {
            start + (position - start).rem_euclid(end - start)
        } else {
            position
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StepOutcome {
    pub(crate) live: bool,
    pub(crate) underruns: usize,
    pub(crate) failures: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct VoiceSlots {
    pub(crate) dfd: Option<usize>,
    pub(crate) drone: Option<usize>,
}

pub(crate) struct VoiceRender<'engine> {
    pub(crate) backing: &'engine SampleBacking,
    pub(crate) routes: &'engine [ModRoute],
    pub(crate) filter: &'engine mut FilterSlot,
    pub(crate) drones: &'engine mut DronePool,
    pub(crate) dfd: &'engine mut DfdPool,
    pub(crate) rate: NonZeroU32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Voice {
    pub(crate) id: VoiceId,
    pub(crate) slot: SlotId,
    pub(crate) gain: f32,
    pub(crate) rate: f64,
    pub(crate) zero_rate: ZeroRateMode,
    pub(crate) span: Option<Span>,
    pub(crate) filter: VoiceFilter,
    pub(crate) envelope: EnvelopeState,
    pub(crate) lfo: LfoState,
    pub(crate) slots: VoiceSlots,
    drone_fade: u32,
    direction: Direction,
    position: f64,
}

impl Voice {
    pub(crate) fn start(
        start: &Start,
        frames: usize,
        span: Option<Span>,
        (rate, slots): (NonZeroU32, VoiceSlots),
    ) -> Self {
        Self {
            id: start.voice(),
            slot: start.slot(),
            gain: start.gain(),
            rate: start.rate(),
            zero_rate: start.zero_rate(),
            span,
            filter: start.filter(),
            envelope: EnvelopeState::start(start.adsr(), rate),
            lfo: LfoState::start(start.lfo()),
            drone_fade: consts::DRONE_FADE_FRAMES
                * u32::from(slots.drone.is_some() && start.rate() == 0.0),
            direction: start.direction(),
            position: match start.direction() {
                Direction::Forward => 0.0,
                Direction::Reverse => frames.saturating_sub(1).as_(),
            },
            slots,
        }
    }

    pub(crate) fn scrub(&mut self, position: f64, frames: usize) {
        self.position = position.clamp(0.0, frames.saturating_sub(1).as_());
    }

    pub(crate) fn render(
        &mut self,
        ctx: &mut VoiceRender<'_>,
        planes: &mut [&mut [f32]],
        range: Range<usize>,
    ) -> StepOutcome {
        let out_channels = planes.len().min(consts::MAX_CHANNELS);
        if out_channels == 0 || ctx.backing.frames() == 0 || self.envelope.is_done() {
            return StepOutcome::default();
        }
        ctx.filter.bind_voice(self.id);
        if let Some(d_idx) = self.slots.drone {
            ctx.drones.bind(d_idx, self.id);
        }
        let mut outcome = StepOutcome {
            live: true,
            ..StepOutcome::default()
        };
        let mut scratch: ChunkBuf = Default::default();
        let mut offset = range.start;
        while offset < range.end && outcome.live {
            let chunk = (range.end - offset).min(consts::VOICE_CHUNK);
            let produced =
                self.fill_chunk(ctx, (out_channels, chunk), (&mut scratch, &mut outcome));
            if produced > 0 {
                scratch.2.len = produced;
                ctx.filter
                    .process_chunk(self.filter, &mut scratch.0, &scratch.2, ctx.rate);
                mix_into(
                    planes,
                    (&scratch.0, &scratch.1),
                    (offset, out_channels, produced),
                );
            }
            offset += produced;
            outcome.live &= !self.envelope.is_done();
        }
        outcome
    }

    fn fill_chunk(
        &mut self,
        ctx: &mut VoiceRender<'_>,
        (out_channels, chunk): (usize, usize),
        (scratch, outcome): (&mut ChunkBuf, &mut StepOutcome),
    ) -> usize {
        let output_rate = f64::from(ctx.rate.get());
        let ratio = f64::from(ctx.backing.sample_rate().get()) / output_rate;
        let end: f64 = ctx.backing.frames().as_();
        let mut produced = 0;
        for frame in 0..chunk {
            let Some(env) = self.envelope.next_gain(ctx.rate) else {
                outcome.live = false;
                break;
            };
            let mods = ModValues::evaluate(ctx.routes, self.lfo.next_sample(output_rate), env);
            let eff_rate = match (self.rate, mods.pitch_oct) {
                (0.0, _) => 0.0,
                (rate, 0.0) => rate,
                (rate, oct) => rate * oct.exp2(),
            };
            self.drone_fade = if self.slots.drone.is_some() && eff_rate == 0.0 {
                (self.drone_fade + 1).min(consts::DRONE_FADE_FRAMES)
            } else {
                self.drone_fade.saturating_sub(1)
            };
            let samples = self.sample_channels(ctx, out_channels, outcome);
            for (ch, plane) in scratch.0.iter_mut().enumerate() {
                plane[frame] = if ch < out_channels { samples[ch] } else { 0.0 };
            }
            scratch.1[frame] = self.gain * env * mods.gain_scale;
            scratch.2.cutoffs_oct[frame] = mods.cutoff_oct;
            scratch.2.q_offsets[frame] = mods.q_offset;
            produced += 1;
            if eff_rate > 0.0 {
                let step = eff_rate * ratio;
                let moved = if self.direction == Direction::Forward {
                    self.position + step
                } else {
                    self.position - step
                };
                self.position = self
                    .span
                    .map_or(moved, |span| span.fold(self.direction, moved));
                if self.position < 0.0 || self.position >= end {
                    outcome.live = false;
                    break;
                }
            }
        }
        produced
    }

    fn sample_channels(
        &self,
        ctx: &mut VoiceRender<'_>,
        out_channels: usize,
        outcome: &mut StepOutcome,
    ) -> [f32; consts::MAX_CHANNELS] {
        let mut dry = [0.0_f32; consts::MAX_CHANNELS];
        if self.drone_fade < consts::DRONE_FADE_FRAMES {
            self.read_backing(ctx, out_channels, &mut dry, outcome);
        }
        let Some(d_idx) = self.slots.drone.filter(|_| self.drone_fade > 0) else {
            return dry;
        };
        let wet = ctx
            .drones
            .sample_frame(d_idx, ctx.backing, self.position, out_channels);
        if self.drone_fade >= consts::DRONE_FADE_FRAMES {
            return wet;
        }
        let fade: f32 = self.drone_fade.as_();
        let span: f32 = consts::DRONE_FADE_FRAMES.as_();
        let (g_dry, g_wet) = gains_at(FadeCurve::EqualPower, fade / span);
        for ch in 0..out_channels {
            dry[ch] = dry[ch].mul_add(g_dry, wet[ch] * g_wet);
        }
        dry
    }

    fn tap(&self, index: i64, last: i64) -> usize {
        let wrapped = match (self.direction, self.span) {
            (Direction::Forward, Some(span)) if index >= span.end => index - span.len(),
            (Direction::Reverse, Some(span)) if index < span.start => index + span.len(),
            _ => index,
        };
        wrapped.clamp(0, last).as_()
    }

    fn read_backing(
        &self,
        ctx: &mut VoiceRender<'_>,
        out_channels: usize,
        out: &mut [f32; consts::MAX_CHANNELS],
        outcome: &mut StepOutcome,
    ) {
        let last: i64 = ctx.backing.frames().saturating_sub(1).as_();
        let floor = self.position.floor();
        let (base, frac): (i64, f64) = (floor.as_(), self.position - floor);
        let [prev, curr, next] = [
            self.tap(base - 1, last),
            self.tap(base, last),
            self.tap(base + 1, last),
        ];
        match ctx.backing {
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
            SampleBacking::Dfd(dfd) => {
                ctx.dfd.interpolate(
                    self.slots.dfd,
                    dfd,
                    ([prev, curr, next], frac),
                    (out_channels, out, outcome),
                );
            }
        }
    }
}

fn mix_into(
    planes: &mut [&mut [f32]],
    (src, amps): (&ChunkPlanes, &ChunkAmps),
    (offset, out_channels, produced): (usize, usize, usize),
) {
    for (ch, plane) in planes.iter_mut().enumerate().take(out_channels) {
        let Some(dst) = plane.get_mut(offset..offset + produced) else {
            continue;
        };
        for (s, (&v, &a)) in dst.iter_mut().zip(src[ch][..produced].iter().zip(amps)) {
            *s += v * a;
        }
    }
}
