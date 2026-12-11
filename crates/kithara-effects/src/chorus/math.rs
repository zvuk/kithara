use std::{
    f64::consts::TAU,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_dsp::{delay::DelayLine, sine_f64};
use num_traits::ToPrimitive;

use super::{BaseDelay, ChorusError, Depth, Rate, StereoPhase};
use crate::{FxParamDescriptor, FxParamMapping, FxParamUnit, consts};

#[derive(Debug)]
pub(super) struct Geometry {
    pub(super) base_frames: f64,
    pub(super) depth_frames: f64,
    pub(super) span: NonZeroUsize,
    pub(super) tail_bound: u64,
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

pub(super) fn advance_phase(phase: &mut f64, phase_step: f64, frames: usize) {
    for _ in 0..frames {
        *phase = wrap_phase(*phase + phase_step);
    }
}

pub(super) fn read_modulated_pair(
    line: &DelayLine,
    phase: &mut f64,
    (phase_step, stereo_phase): (f64, StereoPhase),
    (base_frames, depth_frames): (f64, f64),
    wet: [&mut [f32]; 2],
) -> Result<(), ChorusError> {
    let [out_left, out_right] = wet;
    let count = out_left.len();
    let mut phases = [0.0_f64; consts::CHORUS_CHUNK_FRAMES];
    let mut angles = [0.0_f64; consts::CHORUS_CHUNK_FRAMES];
    let mut delays = [0.0_f64; consts::CHORUS_CHUNK_FRAMES];
    let phase_slice = phases.get_mut(..count).ok_or(ChorusError::Shape)?;
    let angle_slice = angles.get_mut(..count).ok_or(ChorusError::Shape)?;
    let delay_slice = delays.get_mut(..count).ok_or(ChorusError::Shape)?;
    for slot in &mut *phase_slice {
        *slot = *phase;
        *phase = wrap_phase(*phase + phase_step);
    }
    fill_channel_delays(
        phase_slice,
        0.0,
        (base_frames, depth_frames),
        angle_slice,
        delay_slice,
    );
    line.read_modulated(0, delay_slice, out_left)?;
    let offset = stereo_turn_offset(stereo_phase);
    if offset != 0.0 {
        fill_channel_delays(
            phase_slice,
            offset,
            (base_frames, depth_frames),
            angle_slice,
            delay_slice,
        );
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
        let unipolar = 0.5f64.mul_add(*delay, 0.5);
        *delay = f64::mul_add(depth_frames, unipolar, base_frames);
    }
}
