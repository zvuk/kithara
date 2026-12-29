use std::{f64::consts::TAU, num::NonZeroU32};

use kithara_bufpool::PoolRegion;
use kithara_dsp::{
    StatefulSample,
    filter::{AllPassCascade, FilterError, SVF_CHUNK_FRAMES, StatefulError},
    last_loud, sine_f64,
};
use num_traits::ToPrimitive;

use super::{Center, Depth, PhaserConfig, PhaserFeedback, Rate, parameters::PhaserParam};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, consts,
    deck_effect::checked_domains,
    dsp::{phase_increment, wrap_phase},
};

/// Why a phaser could not be prepared or a buffer shape or parameter was refused.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PhaserError {
    #[error(transparent)]
    Filter(#[from] FilterError),
    #[error("phaser cannot run at {0} Hz")]
    SampleRate(NonZeroU32),
    #[error("phaser input and wet output must have the same stereo frame count")]
    Shape,
    #[error("phaser parameter {index} rejects value {value}")]
    Parameter { index: usize, value: f64 },
    #[error("phaser parameter bounds do not form valid native domains")]
    ParameterDomain,
}

/// Prepared stereo wet phaser: six all-pass stages per channel swept by a
/// sample-clocked LFO, left and right a quarter turn apart.
///
/// The cutoff is `center · 2^(2 · depth · sin(2π · phase))`, two octaves either
/// side of the center at full depth, limited to 0.45 of the sample rate. The
/// tail starts exhausted and arms on nonzero input. It retires on the first
/// silent frame with residual energy <= -120 dBFS per channel.
#[derive(Debug)]
#[non_exhaustive]
pub struct Phaser<C = AllPassCascade<2, { consts::PHASER_STAGES }>> {
    cascade: C,
    sample_rate: NonZeroU32,
    max_rate: NonZeroU32,
    lfo_rate: Rate,
    depth: Depth,
    center: Center,
    feedback: PhaserFeedback,
    phase: f64,
    phase_step: f64,
    parameters: [FxParamDescriptor; 4],
}

impl<S> crate::FxSlot<S> for PhaserConfig {
    fn parameters(&self) -> Vec<crate::FxSlotParam> {
        let domains = parameter_domains().expect("invariant: phaser parameter domains");
        let vals = [
            f64::from(self.rate()),
            f64::from(self.depth()),
            f64::from(self.center()),
            f64::from(self.feedback()),
        ];
        crate::FxSlotParam::from_domains(domains, vals)
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        _pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, crate::FxPrepareError> {
        Ok(Box::new(Phaser::new(rate, max_rate, *self)?))
    }
}

impl Phaser {
    /// Prepares a phaser that runs at every rate up to `max_rate`.
    /// # Errors
    /// Refuses a maximum rate below `rate` or invalid parameter domains.
    pub fn new(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: PhaserConfig,
    ) -> Result<Self, PhaserError> {
        Self::prepare(rate, max_rate, config, AllPassCascade::new())
    }
}

impl<C> Phaser<C> {
    fn prepare(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: PhaserConfig,
        cascade: C,
    ) -> Result<Self, PhaserError> {
        if max_rate < rate {
            return Err(PhaserError::SampleRate(max_rate));
        }
        let lfo_rate = config.rate();
        Ok(Self {
            cascade,
            sample_rate: rate,
            max_rate,
            lfo_rate,
            depth: config.depth(),
            center: config.center(),
            feedback: config.feedback(),
            phase: 0.0,
            phase_step: phase_increment(rate, lfo_rate),
            parameters: parameter_domains()?,
        })
    }

    /// Prepared native domains in rate, depth, center and feedback order.
    #[must_use]
    pub fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }
}

impl Phaser {
    /// Writes the stereo wet phaser signal across arbitrary block partitions.
    /// # Errors
    /// [`PhaserError::Shape`] when frame counts differ; no signal or state is
    /// modified on refusal.
    pub fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) -> Result<(), PhaserError> {
        crate::deck_effect::process_stereo_chunks::<SVF_CHUNK_FRAMES, _>(
            input,
            wet,
            PhaserError::Shape,
            |in_span, out_span| self.process_span(in_span, out_span),
        )
    }

    fn process_span(
        &mut self,
        input: [&[f32]; 2],
        wet: [&mut [f32]; 2],
    ) -> Result<(), PhaserError> {
        let [out_left, out_right] = wet;
        let count = out_left.len();
        if self.cascade.is_reset() && input.iter().all(|plane| last_loud(plane, 0.0).is_none()) {
            for _ in 0..count {
                self.phase = wrap_phase(self.phase + self.phase_step);
            }
            out_left.fill(0.0);
            out_right.fill(0.0);
            return Ok(());
        }
        let mut cutoffs = [[0.0; SVF_CHUNK_FRAMES]; consts::STEREO.get()];
        let [cut_left, cut_right] = &mut cutoffs;
        let (Some(cut_left), Some(cut_right)) =
            (cut_left.get_mut(..count), cut_right.get_mut(..count))
        else {
            return Err(PhaserError::Shape);
        };
        self.sweep(cut_left, cut_right)?;
        let [in_left, in_right] = input;
        out_left.copy_from_slice(in_left);
        out_right.copy_from_slice(in_right);
        self.cascade.process(
            &mut [out_left, out_right],
            0..count,
            [cut_left, cut_right],
            self.sample_rate,
            f64::from(self.feedback),
        )?;
        Ok(())
    }
}

impl<C> Phaser<C> {
    fn sweep(&mut self, left: &mut [f64], right: &mut [f64]) -> Result<(), PhaserError> {
        let mut angles = [0.0; SVF_CHUNK_FRAMES];
        let angles = angles.get_mut(..left.len()).ok_or(PhaserError::Shape)?;
        let mut phase = self.phase;
        for angle in &mut *angles {
            *angle = TAU * phase;
            phase = wrap_phase(phase + self.phase_step);
        }
        let _ = sine_f64(angles, left);
        let mut phase = self.phase;
        for angle in &mut *angles {
            let shifted = phase + consts::PHASER_STEREO_TURNS;
            *angle = TAU
                * if shifted >= 1.0 {
                    shifted - 1.0
                } else {
                    shifted
                };
            phase = wrap_phase(phase + self.phase_step);
        }
        let _ = sine_f64(angles, right);
        self.phase = phase;
        let (center, swing) = (
            f64::from(self.center),
            consts::PHASER_OCTAVES * f64::from(self.depth),
        );
        let ceiling = consts::NYQUIST_SHARE * f64::from(self.sample_rate.get());
        for cutoff in left.iter_mut().chain(right.iter_mut()) {
            *cutoff = (center * (swing * *cutoff).exp2()).min(ceiling);
        }
        Ok(())
    }

    /// Moves the running phaser to `sample_rate`, keeping its history and center.
    /// # Errors
    /// [`PhaserError::SampleRate`] when `sample_rate` exceeds the prepared
    /// maximum, leaving the tuning unchanged.
    pub fn retune(&mut self, sample_rate: NonZeroU32) -> Result<(), PhaserError> {
        if sample_rate > self.max_rate {
            return Err(PhaserError::SampleRate(sample_rate));
        }
        self.sample_rate = sample_rate;
        self.phase_step = phase_increment(sample_rate, self.lfo_rate);
        Ok(())
    }

    /// Applies a native parameter from the next frame while keeping history.
    /// # Errors
    /// Refuses undeclared indices or values outside their ranged domains without
    /// altering the running configuration.
    pub fn set(&mut self, change: FxParamChange) -> Result<(), PhaserError> {
        let invalid = || PhaserError::Parameter {
            index: change.index,
            value: change.value,
        };
        let param = PhaserParam::try_from(change.index).map_err(|()| invalid())?;
        match param {
            PhaserParam::Rate => {
                self.lfo_rate = Rate::checked(change.value).ok_or_else(invalid)?;
                self.phase_step = phase_increment(self.sample_rate, self.lfo_rate);
            }
            PhaserParam::Depth => self.depth = Depth::checked(change.value).ok_or_else(invalid)?,
            PhaserParam::Center => {
                self.center = Center::checked(change.value).ok_or_else(invalid)?;
            }
            PhaserParam::Feedback => {
                self.feedback = PhaserFeedback::checked(change.value).ok_or_else(invalid)?;
            }
        }
        Ok(())
    }
}

impl Phaser {
    /// Clears the cascade history and restarts the LFO.
    pub fn reset(&mut self) {
        self.cascade.reset();
        self.phase = 0.0;
    }

    /// Whether the cascade holds no history since its residual retired.
    #[must_use]
    pub fn tail_exhausted(&self) -> bool {
        self.cascade.is_reset()
    }
}

crate::deck_effect::impl_deck_effect!(Phaser);

fn parameter_domains() -> Result<[FxParamDescriptor; 4], PhaserError> {
    checked_domains([
        (
            f64::from(Rate::MIN)..=f64::from(Rate::MAX),
            FxParamUnit::Hertz,
            FxParamMapping::Log,
        ),
        (
            f64::from(Depth::MIN)..=f64::from(Depth::MAX),
            FxParamUnit::Ratio,
            FxParamMapping::Linear,
        ),
        (
            f64::from(Center::MIN)..=f64::from(Center::MAX),
            FxParamUnit::Hertz,
            FxParamMapping::Log,
        ),
        (
            f64::from(PhaserFeedback::MIN)..=f64::from(PhaserFeedback::MAX),
            FxParamUnit::Ratio,
            FxParamMapping::Linear,
        ),
    ])
    .ok_or(PhaserError::ParameterDomain)
}

struct Cascade<T: StatefulSample> {
    stages: [[T::History; 2]; consts::PHASER_STAGES],
    previous: [T::History; 2],
    silent: bool,
}

impl<T: StatefulSample> Cascade<T>
where
    T::History: ToPrimitive + PartialEq,
{
    fn clear(&mut self) {
        self.stages.fill([T::ZERO; consts::STEREO.get()]);
        self.previous = [T::ZERO; consts::STEREO.get()];
        self.silent = true;
    }

    fn check_quiet(&mut self, channel: usize, a: f64, feedback: f64) -> Result<(), StatefulError> {
        if !self.silent {
            return Ok(());
        }
        let mut energy = 0.0;
        for stage in &self.stages {
            energy += stage[channel].to_f64().ok_or(StatefulError::Shape)?.powi(2);
        }
        energy += self.previous[channel]
            .to_f64()
            .ok_or(StatefulError::Shape)?
            .powi(2);
        let stages = consts::PHASER_STAGES.to_f64().ok_or(StatefulError::Shape)?;
        let rounding = stages * stages.sqrt() / ((1.0 - a.abs()) * (1.0 - feedback));
        let floor = crate::dsp::residual::<T>(
            consts::PHASER_TAIL_FLOOR,
            rounding.min(consts::PHASER_RESIDUAL_UNITS),
        );
        self.silent &= energy <= floor * floor;
        Ok(())
    }

    fn frame(
        &mut self,
        input: [T::History; 2],
        cutoffs: [f64; 2],
        rate: f64,
        feedback: f64,
    ) -> Result<[T::History; 2], StatefulError> {
        let silent = input == [T::ZERO; consts::STEREO.get()];
        if silent && self.silent {
            return Ok(input);
        }
        let gains = [T::coefficient(1.0)?, T::coefficient(feedback)?];
        self.silent = silent;
        for (channel, cutoff) in cutoffs.into_iter().enumerate() {
            let g = (std::f64::consts::PI * cutoff / rate).tan();
            let (output, memory, a) = stage_coefficients::<T>(g)?;
            let mut x = T::weighted(&[input[channel], self.previous[channel]], &gains)?;
            for stage in &mut self.stages {
                let pair = [x, stage[channel]];
                x = T::weighted(&pair, &output)?;
                stage[channel] = T::weighted(&pair, &memory)?;
            }
            self.previous[channel] = x;
            self.check_quiet(channel, a, feedback)?;
        }
        let result = self.previous;
        if self.silent {
            self.clear();
        }
        Ok(result)
    }
}

type StageCoeffs<H> = ([H; 2], [H; 2], f64);

fn stage_coefficients<T: StatefulSample>(g: f64) -> Result<StageCoeffs<T::History>, StatefulError> {
    let a = (1.0 - g) / (1.0 + g);
    let b = T::coefficient(2.0 * g.sqrt() / (1.0 + g))?;
    Ok(([T::coefficient(-a)?, b], [b, T::coefficient(a)?], a))
}

impl<S, T> crate::FxSlot<S, kithara_signal::Sample<T>> for crate::TypedSlot<T, PhaserConfig>
where
    T: StatefulSample,
    T::History: Send + PartialEq + ToPrimitive,
{
    fn parameters(&self) -> Vec<crate::FxSlotParam> {
        crate::FxSlot::<S>::parameters(&self.config)
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<kithara_signal::Sample<T>>>, crate::FxPrepareError> {
        let cascade = Cascade::<T> {
            stages: [[T::ZERO; consts::STEREO.get()]; consts::PHASER_STAGES],
            previous: [T::ZERO; consts::STEREO.get()],
            silent: true,
        };
        Ok(Box::new(Phaser::prepare(
            rate,
            max_rate,
            self.config,
            cascade,
        )?))
    }
}

impl<T> DeckEffect<kithara_signal::Sample<T>> for Phaser<Cascade<T>>
where
    T: StatefulSample,
    T::History: Send + PartialEq + ToPrimitive,
{
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        let Some(frames) = crate::deck_effect::stereo_frame_count(input, &wet) else {
            for plane in wet {
                plane.fill(T::ZERO);
            }
            return;
        };
        let rate = f64::from(self.sample_rate.get());
        let feedback = f64::from(self.feedback);
        let [left, right] = wet;
        for start in (0..frames).step_by(SVF_CHUNK_FRAMES) {
            let count = (frames - start).min(SVF_CHUNK_FRAMES);
            let [mut a, mut b] = [[0.0; SVF_CHUNK_FRAMES]; consts::STEREO.get()];
            if self.sweep(&mut a[..count], &mut b[..count]).is_err() {
                left.fill(T::ZERO);
                right.fill(T::ZERO);
                return;
            }
            for (i, (&a, &b)) in a[..count].iter().zip(&b).enumerate() {
                let frame = start + i;
                let dry = input.map(|plane| plane[frame]);
                [left[frame], right[frame]] = self
                    .cascade
                    .frame(dry, [a, b], rate, feedback)
                    .unwrap_or_else(|_| {
                        self.cascade.clear();
                        [T::ZERO; consts::STEREO.get()]
                    });
            }
        }
    }

    fn reset(&mut self) {
        self.cascade.clear();
        self.phase = 0.0;
    }

    fn set(&mut self, change: FxParamChange) {
        let _ = Self::set(self, change);
    }

    fn tail_exhausted(&self) -> bool {
        self.cascade.silent
    }

    fn update_sample_rate(&mut self, rate: NonZeroU32) {
        let _ = self.retune(rate);
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::{bufpool::pools, kithara};

    use super::{Center, Depth, PhaserConfig, PhaserFeedback};
    use crate::{FxSlot, TypedSlot, consts::TEST_RATE};

    #[kithara::test]
    fn overflow_clears_only_the_failed_stereo_frame() {
        let config = PhaserConfig::builder()
            .center(Center::MIN)
            .depth(Depth::MIN)
            .feedback(PhaserFeedback::checked(0.5).unwrap())
            .build();
        let slot = TypedSlot::<f64, _>::new(config);
        let mut fx = slot.prepare(TEST_RATE, TEST_RATE, &pools()).unwrap();
        let dry = [f64::MAX, f64::MAX, 0.25];
        let [mut left, mut right] = [[0.0; 3]; 2];
        fx.process([&dry; 2], [&mut left, &mut right]);
        assert_eq!(left, right);
        assert!(left[0].is_finite() && left[0] > 0.0);
        assert_eq!(left[1], 0.0);
        assert!(left[2] > 0.0 && left[2] < 0.25);
        fx.reset();
        let split = dry.map(|sample| {
            let [mut a, mut b] = [[0.0]; 2];
            fx.process([&[sample]; 2], [&mut a, &mut b]);
            assert_eq!(a, b);
            a[0]
        });
        assert_eq!(left, split);
    }
}
