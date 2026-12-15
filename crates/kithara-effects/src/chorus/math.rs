use std::{
    f64::consts::TAU,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_dsp::{crossfade_linear, delay::DelayLine, sine_f64};
use num_traits::ToPrimitive;

use super::{BaseDelay, ChorusError, Depth, Rate, StereoPhase};
use crate::{FxParamDescriptor, FxParamMapping, FxParamUnit, consts};

#[derive(Clone, Copy, Debug)]
pub(super) struct Geometry {
    pub(super) base_frames: f64,
    pub(super) depth_frames: f64,
    pub(super) span: NonZeroUsize,
    pub(super) tail_bound: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TapConfig {
    pub(super) base_delay: BaseDelay,
    pub(super) depth: Depth,
    pub(super) stereo_phase: StereoPhase,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TapVoice {
    pub(super) cfg: TapConfig,
    pub(super) geom: Geometry,
}

impl TapVoice {
    pub(super) fn try_new(rate: NonZeroU32, cfg: TapConfig) -> Result<Self, ChorusError> {
        let geom = geometry(rate, cfg.base_delay, cfg.depth)?;
        Ok(Self { cfg, geom })
    }
}

pub(super) fn parameter_domains() -> Result<[FxParamDescriptor; 4], ChorusError> {
    let domains = [
        (
            f64::from(BaseDelay::MIN)..=f64::from(BaseDelay::MAX),
            FxParamUnit::Seconds,
            FxParamMapping::Linear,
        ),
        (
            f64::from(Rate::MIN)..=f64::from(Rate::MAX),
            FxParamUnit::Hertz,
            FxParamMapping::Log,
        ),
        (
            f64::from(Depth::MIN)..=f64::from(Depth::MAX),
            FxParamUnit::Seconds,
            FxParamMapping::Linear,
        ),
        (
            f64::from(StereoPhase::MIN)..=f64::from(StereoPhase::MAX),
            FxParamUnit::Ratio,
            FxParamMapping::Linear,
        ),
    ]
    .map(|(range, unit, mapping)| FxParamDescriptor::checked(range, unit, Some(mapping)));
    let [
        Some(base_delay),
        Some(rate),
        Some(depth),
        Some(stereo_phase),
    ] = domains
    else {
        return Err(ChorusError::ParameterDomain);
    };
    Ok([base_delay, rate, depth, stereo_phase])
}

pub(super) fn capacity_frames(max_rate: NonZeroU32) -> Result<NonZeroUsize, ChorusError> {
    ((f64::from(BaseDelay::MAX) + f64::from(Depth::MAX)) * f64::from(max_rate.get()))
        .ceil()
        .to_usize()
        .and_then(|frames| frames.checked_add(2))
        .and_then(NonZeroUsize::new)
        .ok_or(ChorusError::Geometry(max_rate))
}

pub(super) fn geometry(
    rate: NonZeroU32,
    base_delay: BaseDelay,
    depth: Depth,
) -> Result<Geometry, ChorusError> {
    let sample_rate = f64::from(rate.get());
    let base_frames = (f64::from(base_delay) * sample_rate).max(1.0);
    let depth_frames = f64::from(depth) * sample_rate;
    let span = base_frames
        .floor()
        .to_usize()
        .map(|whole| whole.min(consts::CHORUS_CHUNK_FRAMES))
        .and_then(NonZeroUsize::new)
        .ok_or(ChorusError::Geometry(rate))?;
    let tail_bound = (base_frames + depth_frames)
        .ceil()
        .to_u64()
        .and_then(|frames| frames.checked_add(1))
        .ok_or(ChorusError::Geometry(rate))?;
    Ok(Geometry {
        base_frames,
        depth_frames,
        span,
        tail_bound,
    })
}

pub(super) fn phase_increment(rate: NonZeroU32, lfo_rate: Rate) -> f64 {
    f64::from(lfo_rate) / f64::from(rate.get())
}

pub(super) fn scale_cross_done(
    done: usize,
    old_frames: NonZeroUsize,
    new_frames: NonZeroUsize,
) -> usize {
    if done == 0 {
        return 0;
    }
    let done_w = u128::try_from(done).unwrap_or(u128::MAX);
    let old_w = u128::try_from(old_frames.get()).unwrap_or(1);
    let new_w = u128::try_from(new_frames.get()).unwrap_or(1);
    let scaled = done_w
        .saturating_mul(new_w)
        .saturating_add(old_w >> 1)
        .checked_div(old_w)
        .unwrap_or(0);
    usize::try_from(scaled).unwrap_or(usize::MAX).max(1)
}

pub(super) fn advance_phase(phase: &mut f64, phase_step: f64, frames: usize) {
    for _ in 0..frames {
        *phase = wrap_phase(*phase + phase_step);
    }
}

pub(super) fn read_wet_pair(
    line: &DelayLine,
    (phase, phase_step): (&mut f64, f64),
    voice: &TapVoice,
    cross: Option<(TapVoice, usize, NonZeroUsize)>,
    wet: [&mut [f32]; 2],
) -> Result<(), ChorusError> {
    let [out_left, out_right] = wet;
    let count = out_left.len();
    let mut phases = [0.0_f64; consts::CHORUS_CHUNK_FRAMES];
    let phase_slice = phases.get_mut(..count).ok_or(ChorusError::Shape)?;
    fill_phases(phase, phase_step, phase_slice);
    read_voice_pair(line, phase_slice, voice, [out_left, out_right])?;
    if let Some((from, done, cross_frames)) = cross {
        let mut scratch = [[0.0_f32; consts::CHORUS_CHUNK_FRAMES]; consts::STEREO.get()];
        let [s_left, s_right] = &mut scratch;
        let from_l = s_left.get_mut(..count).ok_or(ChorusError::Shape)?;
        let from_r = s_right.get_mut(..count).ok_or(ChorusError::Shape)?;
        read_voice_pair(line, phase_slice, &from, [from_l, from_r])?;
        let first = done.saturating_add(1);
        let total = cross_frames.get();
        crossfade_linear(from_l, out_left, NonZeroUsize::MIN, first, total);
        crossfade_linear(from_r, out_right, NonZeroUsize::MIN, first, total);
    }
    Ok(())
}

fn fill_phases(phase: &mut f64, phase_step: f64, out: &mut [f64]) {
    for slot in out {
        *slot = *phase;
        *phase = wrap_phase(*phase + phase_step);
    }
}

fn read_voice_pair(
    line: &DelayLine,
    phases: &[f64],
    voice: &TapVoice,
    wet: [&mut [f32]; 2],
) -> Result<(), ChorusError> {
    let [out_left, out_right] = wet;
    let count = phases.len();
    let mut angles = [0.0_f64; consts::CHORUS_CHUNK_FRAMES];
    let mut delays = [0.0_f64; consts::CHORUS_CHUNK_FRAMES];
    let angle_slice = angles.get_mut(..count).ok_or(ChorusError::Shape)?;
    let delay_slice = delays.get_mut(..count).ok_or(ChorusError::Shape)?;
    let pair = (voice.geom.base_frames, voice.geom.depth_frames);
    fill_channel_delays(phases, 0.0, pair, angle_slice, delay_slice);
    line.read_modulated(0, delay_slice, out_left)?;
    let offset = stereo_turn_offset(voice.cfg.stereo_phase);
    if offset != 0.0 {
        fill_channel_delays(phases, offset, pair, angle_slice, delay_slice);
    }
    line.read_modulated(1, delay_slice, out_right)?;
    Ok(())
}

fn wrap_phase(next: f64) -> f64 {
    if next >= 1.0 {
        next - next.floor()
    } else {
        next
    }
}

fn stereo_turn_offset(stereo_phase: StereoPhase) -> f64 {
    let turns = f64::from(stereo_phase);
    if turns == 1.0 { 0.0 } else { turns }
}

fn fill_channel_delays(
    phases: &[f64],
    offset: f64,
    (base_frames, depth_frames): (f64, f64),
    angles: &mut [f64],
    delays: &mut [f64],
) {
    for (angle, &phase) in angles.iter_mut().zip(phases) {
        let shifted = phase + offset;
        let wrapped = if shifted >= 1.0 {
            shifted - 1.0
        } else {
            shifted
        };
        *angle = TAU * wrapped;
    }
    let _ = sine_f64(angles, delays);
    for delay in delays {
        let unipolar = 0.5 + 0.5 * *delay;
        *delay = base_frames + depth_frames * unipolar;
    }
}

pub(super) fn apply_tail_bound(
    line: &mut DelayLine,
    bound: u64,
    tail_age: &mut u64,
    was_exhausted: bool,
) {
    if was_exhausted {
        *tail_age = bound;
    } else if *tail_age >= bound {
        *tail_age = bound;
        line.reset();
    }
}

pub(super) fn record_tail(
    line: &mut DelayLine,
    last: Option<usize>,
    count: usize,
    (bound, tail_age): (u64, &mut u64),
) -> Result<(), ChorusError> {
    let silent = last
        .map_or(count, |frame| count.wrapping_sub(frame).wrapping_sub(1))
        .to_u64()
        .ok_or(ChorusError::Shape)?;
    *tail_age = if last.is_some() {
        silent
    } else {
        tail_age.saturating_add(silent)
    };
    if *tail_age >= bound {
        line.reset();
    }
    Ok(())
}
