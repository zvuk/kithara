use std::{marker::PhantomData, num::NonZeroU32};

use kithara_bufpool::PoolRegion;
use kithara_dsp::{StatefulSample, filter::StatefulError, param::SmoothedParam64};
use kithara_signal::Sample;
use num_traits::{FromPrimitive, ToPrimitive};

use super::{
    Drive, SaturatorConfig,
    effect::{SaturatorError, blend_of, fade_of, fade_step, parameter_domains},
};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, FxSlotParam, TypedSlot,
    consts::{
        SATURATOR_DRIVE_GAIN, SATURATOR_INPUT_LIMIT, SATURATOR_LOW_PASS, SATURATOR_MATCH_SECONDS,
        SATURATOR_OVERSAMPLING, SATURATOR_OVERSAMPLING_GAIN, SATURATOR_POWER_FLOOR,
        SATURATOR_SECTIONS, SATURATOR_SETTLED_POWER, SATURATOR_SILENT_PEAK, SATURATOR_SMOOTHING,
        SECTION_INTEGRATORS, SECTION_QUIET_FRAMES, STEREO,
    },
    dsp::{from_unit_f64, full_scale, to_unit_f64},
};

struct EllipticLowPass {
    state: [[[f64; SECTION_INTEGRATORS]; SATURATOR_SECTIONS]; STEREO.get()],
    quiet: u8,
    reset_state: bool,
}

impl EllipticLowPass {
    const RESET: Self = Self {
        state: [[[0.0; SECTION_INTEGRATORS]; SATURATOR_SECTIONS]; STEREO.get()],
        quiet: SECTION_QUIET_FRAMES,
        reset_state: true,
    };

    fn step(&mut self, input: [f64; 2]) -> [f64; 2] {
        if self.reset_state && input == [0.0; STEREO.get()] {
            return input;
        }
        let mut output = [0.0; STEREO.get()];
        for ((out, mut x), plane) in output.iter_mut().zip(input).zip(&mut self.state) {
            for (mem, [b0, b1, b2, a1, a2]) in plane.iter_mut().zip(SATURATOR_LOW_PASS) {
                let y = flush(b0.mul_add(x, mem[0]));
                mem[0] = flush(b1.mul_add(x, (-a1).mul_add(y, mem[1])));
                mem[1] = flush((-a2).mul_add(y, b2 * x));
                x = y;
            }
            *out = x;
        }
        let silent = |v: &f64| v.abs() <= SATURATOR_SILENT_PEAK;
        let quiet = input.iter().chain(&output).all(silent)
            && self.state.iter().flatten().flatten().all(silent);
        if quiet {
            self.quiet = self.quiet.saturating_add(1);
            if self.quiet >= SECTION_QUIET_FRAMES {
                *self = Self::RESET;
            }
        } else {
            (self.quiet, self.reset_state) = (0, false);
        }
        output
    }
}

fn flush(v: f64) -> f64 {
    if v.is_subnormal() { 0.0 } else { v }
}

fn decay_at(rate: NonZeroU32) -> f64 {
    (-(SATURATOR_MATCH_SECONDS * f64::from(rate.get())).recip()).exp()
}

/// Stereo saturator running `f64` 8x oversampled elliptic low-pass and `tanh`.
struct WorkingSaturator<T: StatefulSample> {
    max_rate: NonZeroU32,
    sample_rate: NonZeroU32,
    drive: SmoothedParam64,
    fade: f64,
    fade_step: f64,
    interpolation: EllipticLowPass,
    decimation: EllipticLowPass,
    matching: [f64; 2],
    decay: f64,
    settled: bool,
    parameters: [FxParamDescriptor; 1],
    sample: PhantomData<fn() -> T>,
}

impl<S, T> FxSlot<S, Sample<T>> for TypedSlot<T, SaturatorConfig>
where
    T: StatefulSample,
    T::History: Send + PartialEq + ToPrimitive + FromPrimitive,
{
    fn parameters(&self) -> Vec<FxSlotParam> {
        FxSlot::<S>::parameters(&self.config)
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<Sample<T>>>, FxPrepareError> {
        if max_rate < rate {
            return Err(SaturatorError::SampleRate(max_rate).into());
        }
        let drive = f64::from(self.config.drive());
        let span = f64::from(Drive::MAX) - f64::from(Drive::MIN);
        Ok(Box::new(WorkingSaturator::<T> {
            max_rate,
            sample_rate: rate,
            drive: SmoothedParam64::new(drive, span, SATURATOR_SMOOTHING, rate),
            fade: fade_of(drive),
            fade_step: fade_step(rate),
            interpolation: EllipticLowPass::RESET,
            decimation: EllipticLowPass::RESET,
            matching: [0.0; STEREO.get()],
            decay: decay_at(rate),
            settled: true,
            parameters: parameter_domains()?,
            sample: PhantomData,
        }))
    }
}

impl<T: StatefulSample> WorkingSaturator<T>
where
    T::History: Send + PartialEq + ToPrimitive + FromPrimitive,
{
    fn avg(&mut self, input: [f64; 2]) -> [f64; 2] {
        let feed = 1.0 - self.decay;
        for (s, x) in self.matching.iter_mut().zip(input) {
            *s = flush(self.decay.mul_add(*s, feed * x));
        }
        self.matching
    }

    fn shape_oversampled(&mut self, dry_clean: [f64; 2], drive: f64) -> ([f64; 2], [f64; 2]) {
        let gain = f64::from(SATURATOR_OVERSAMPLING_GAIN);
        let pre_gain = SATURATOR_DRIVE_GAIN.powf(drive);
        let floor = f64::from(SATURATOR_POWER_FLOOR);
        let (mut in_pow, mut sh_pow) = (floor, floor);
        let mut wet = [0.0; STEREO.get()];
        for sub in 0..SATURATOR_OVERSAMPLING {
            let stuffed = if sub == 0 {
                dry_clean.map(|s| gain * s)
            } else {
                [0.0; STEREO.get()]
            };
            let mut shaped = self.interpolation.step(stuffed);
            for s in shaped {
                in_pow = s.mul_add(s, in_pow);
            }
            for s in &mut shaped {
                *s = drive.mul_add((pre_gain * *s).tanh() - *s, *s);
                sh_pow = s.mul_add(*s, sh_pow);
            }
            let dec = self.decimation.step(shaped);
            if sub == 0 {
                wet = dec;
            }
        }
        (wet, [in_pow, sh_pow])
    }

    fn frame(&mut self, dry: [T::History; 2]) -> Result<[T::History; 2], StatefulError> {
        if self.bypassed() {
            self.clear_history();
            return Ok(dry);
        }
        if !self.drive.has_settled() {
            self.drive.next_smoothed();
        }
        let mut probe = self.drive;
        probe.settle();
        let closing = probe.current_value() == 0.0;
        self.fade = if closing {
            (self.fade - self.fade_step).max(0.0)
        } else {
            (self.fade + self.fade_step).min(1.0)
        };
        if !closing || self.fade == 0.0 {
            self.drive.settle();
        }
        if self.bypassed() {
            self.clear_history();
            return Ok(dry);
        }
        let (drive, blend) = (self.drive.current_value(), blend_of(self.fade));
        if self.at_rest() && dry == [T::ZERO; STEREO.get()] {
            let avg = self.avg([f64::from(SATURATOR_POWER_FLOOR); STEREO.get()]);
            self.settled = avg.iter().all(|&p| p <= f64::from(SATURATOR_SETTLED_POWER));
            return Ok([T::ZERO; STEREO.get()]);
        }
        let (scale, limit) = (full_scale::<T>(), f64::from(SATURATOR_INPUT_LIMIT));
        let u = |x| to_unit_f64::<T>(x, scale).unwrap_or(0.0);
        let dry_clean = dry.map(|x| u(x).clamp(-limit, limit));
        let (wet, powers) = self.shape_oversampled(dry_clean, drive);
        let avg = self.avg(powers);
        self.settled = false;
        let match_gain = (avg[0] / avg[1]).sqrt();
        let mut out = wet.map(|s| s * match_gain);
        if blend < 1.0 {
            for (s, d) in out.iter_mut().zip(dry_clean) {
                *s = blend.mul_add(*s - d, d);
            }
        }
        Ok([
            from_unit_f64::<T>(out[0], scale)?,
            from_unit_f64::<T>(out[1], scale)?,
        ])
    }

    fn bypassed(&self) -> bool {
        self.drive.has_settled() && self.drive.current_value() == 0.0
    }

    fn at_rest(&self) -> bool {
        self.interpolation.reset_state && self.decimation.reset_state
    }

    fn clear_history(&mut self) {
        self.interpolation = EllipticLowPass::RESET;
        self.decimation = EllipticLowPass::RESET;
        (self.matching, self.settled) = ([0.0; STEREO.get()], true);
    }
}

impl<T> DeckEffect<Sample<T>> for WorkingSaturator<T>
where
    T: StatefulSample,
    T::History: Send + PartialEq + ToPrimitive + FromPrimitive,
{
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        crate::deck_effect::process_working::<T, _, _>(self, input, wet, Self::frame);
    }

    fn reset(&mut self) {
        self.clear_history();
        self.drive.reset_to_target();
        self.fade = fade_of(self.drive.current_value());
    }

    fn set(&mut self, change: FxParamChange) {
        if change.index == 0
            && let Some(drive) = Drive::checked(change.value)
        {
            if self.bypassed() {
                self.clear_history();
            }
            self.drive.set_value(f64::from(drive));
        }
    }

    fn tail_exhausted(&self) -> bool {
        self.drive.has_settled()
            && self.fade == fade_of(self.drive.current_value())
            && self.at_rest()
            && self.settled
    }

    fn update_sample_rate(&mut self, rate: NonZeroU32) {
        if rate > self.max_rate || rate == self.sample_rate {
            return;
        }
        (self.decay, self.sample_rate, self.fade_step) = (decay_at(rate), rate, fade_step(rate));
        self.drive.update_sample_rate(rate);
    }
}
