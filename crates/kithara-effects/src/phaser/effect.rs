use std::{f64::consts::TAU, num::NonZeroU32};

use kithara_bufpool::PoolRegion;
use kithara_dsp::{
    filter::{AllPassCascade, FilterError, SVF_CHUNK_FRAMES},
    last_loud, sine_f64,
};

use super::{Center, Depth, PhaserConfig, PhaserFeedback, Rate};
use crate::{DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, consts};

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
/// tail starts exhausted, arms on any nonzero input and retires on the first
/// silent frame whose residual energy falls to −120 dBFS on both channels.
#[derive(Debug)]
pub struct Phaser {
    cascade: AllPassCascade<{ consts::STEREO.get() }, { consts::PHASER_STAGES }>,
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
        let domains = parameter_domains().expect("phaser parameter domains");
        let values = [
            f64::from(self.rate()),
            f64::from(self.depth()),
            f64::from(self.center()),
            f64::from(self.feedback()),
        ];
        domains
            .into_iter()
            .zip(values)
            .map(|(descriptor, initial)| {
                crate::FxSlotParam::checked(descriptor, initial)
                    .expect("phaser config initial values fit declared domains")
            })
            .collect()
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
    ///
    /// # Errors
    /// Refuses a maximum rate below `rate` or invalid parameter domains.
    pub fn new(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: PhaserConfig,
    ) -> Result<Self, PhaserError> {
        if max_rate < rate {
            return Err(PhaserError::SampleRate(max_rate));
        }
        let lfo_rate = config.rate();
        Ok(Self {
            cascade: AllPassCascade::new(),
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

    /// Writes the stereo wet phaser signal across arbitrary block partitions.
    ///
    /// # Errors
    /// [`PhaserError::Shape`] when frame counts differ; no signal or state is
    /// modified on refusal.
    pub fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) -> Result<(), PhaserError> {
        let [first, second] = input;
        let [left, right] = wet;
        let frames = first.len();
        if second.len() != frames || left.len() != frames || right.len() != frames {
            return Err(PhaserError::Shape);
        }
        for (((in_left, in_right), out_left), out_right) in first
            .chunks(SVF_CHUNK_FRAMES)
            .zip(second.chunks(SVF_CHUNK_FRAMES))
            .zip(left.chunks_mut(SVF_CHUNK_FRAMES))
            .zip(right.chunks_mut(SVF_CHUNK_FRAMES))
        {
            self.process_span([in_left, in_right], [out_left, out_right])?;
        }
        Ok(())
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
        let mut cutoffs = [[0.0; SVF_CHUNK_FRAMES]; 2];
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

    /// Fills one cutoff per frame and channel and advances the LFO past them.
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
    ///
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
    ///
    /// # Errors
    /// Refuses undeclared indices or values outside their ranged domains without
    /// altering the running configuration.
    pub fn set(&mut self, change: FxParamChange) -> Result<(), PhaserError> {
        let invalid = || PhaserError::Parameter {
            index: change.index,
            value: change.value,
        };
        match change.index {
            0 => {
                self.lfo_rate = Rate::checked(change.value).ok_or_else(invalid)?;
                self.phase_step = phase_increment(self.sample_rate, self.lfo_rate);
            }
            1 => self.depth = Depth::checked(change.value).ok_or_else(invalid)?,
            2 => self.center = Center::checked(change.value).ok_or_else(invalid)?,
            3 => self.feedback = PhaserFeedback::checked(change.value).ok_or_else(invalid)?,
            _ => return Err(invalid()),
        }
        Ok(())
    }

    /// Whether the cascade holds no history since its residual retired.
    #[must_use]
    pub fn tail_exhausted(&self) -> bool {
        self.cascade.is_reset()
    }
}

impl DeckEffect for Phaser {
    fn parameters(&self) -> &[FxParamDescriptor] {
        Self::parameters(self)
    }

    /// Silences `wet` when the planes disagree in length.
    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        let [left, right] = wet;
        if Self::process(self, input, [&mut *left, &mut *right]).is_err() {
            left.fill(0.0);
            right.fill(0.0);
        }
    }

    /// Keeps the current value when `change` lies outside the declared domains.
    fn set(&mut self, change: FxParamChange) {
        let _ = Self::set(self, change);
    }

    fn tail_exhausted(&self) -> bool {
        Self::tail_exhausted(self)
    }

    /// Keeps the current tuning when `sample_rate` exceeds the prepared maximum.
    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        let _ = self.retune(sample_rate);
    }
}

fn parameter_domains() -> Result<[FxParamDescriptor; 4], PhaserError> {
    let domains = [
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
    ]
    .map(|(range, unit, mapping)| FxParamDescriptor::checked(range, unit, Some(mapping)));
    let [Some(rate), Some(depth), Some(center), Some(feedback)] = domains else {
        return Err(PhaserError::ParameterDomain);
    };
    Ok([rate, depth, center, feedback])
}

fn phase_increment(rate: NonZeroU32, lfo_rate: Rate) -> f64 {
    f64::from(lfo_rate) / f64::from(rate.get())
}

fn wrap_phase(next: f64) -> f64 {
    if next >= 1.0 {
        next - next.floor()
    } else {
        next
    }
}
