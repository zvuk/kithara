use std::{f64::consts::FRAC_1_SQRT_2, fmt, num::NonZeroU32};

use kithara_bufpool::PoolRegion;
use kithara_dsp::{
    add,
    filter::{FilterError, Response, SVF_CHUNK_FRAMES, StateVariableFilter, SvfDesign},
    last_loud,
    param::SmoothedParam64,
    scale_in_place, sub,
};

use super::{Frequency, SubMonoConfig};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, FxPrepareError,
    FxSlot, consts,
};

/// Why a sub-mono processor could not be prepared or a buffer shape or parameter was refused.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SubMonoError {
    #[error(transparent)]
    Filter(#[from] FilterError),
    #[error("sub-mono cannot run at {0} Hz")]
    SampleRate(NonZeroU32),
    #[error("sub-mono input and wet output must have the same stereo frame count")]
    Shape,
    #[error("sub-mono parameter {index} rejects value {value}")]
    Parameter { index: usize, value: f64 },
    #[error("sub-mono parameter bounds do not form valid native domains")]
    ParameterDomain,
}

/// Prepared stereo sub-bass mono processor.
///
/// A fixed 25 Hz low cut removes rumble from both channels with one gain and
/// one phase. The stereo difference is then high-passed at the crossover and
/// added back to the sum: below the crossover both channels carry the same
/// signal, above it the image is untouched, and a mono source passes with
/// only the low cut. Both slopes are 12 dB per octave. The crossover glides
/// to a new value, and the tail starts exhausted and retires once both
/// filters fall silent.
#[non_exhaustive]
pub struct SubMono {
    target: Frequency,
    max_rate: NonZeroU32,
    sample_rate: NonZeroU32,
    frequency: SmoothedParam64,
    low_cut: StateVariableFilter<{ consts::STEREO.get() }>,
    side: StateVariableFilter<1>,
    low_cut_design: SvfDesign,
    side_design: SvfDesign,
    parameters: [FxParamDescriptor; 1],
}

impl fmt::Debug for SubMono {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubMono")
            .field("target", &self.target)
            .field("max_rate", &self.max_rate)
            .field("sample_rate", &self.sample_rate)
            .field("frequency", &self.frequency)
            .field("low_cut_design", &self.low_cut_design)
            .field("side_design", &self.side_design)
            .field("parameters", &self.parameters)
            .finish_non_exhaustive()
    }
}

impl<S> FxSlot<S> for SubMonoConfig {
    fn parameters(&self) -> Vec<crate::FxSlotParam> {
        let domains = parameter_domains().expect("sub-mono parameter domains");
        domains
            .into_iter()
            .map(|descriptor| {
                crate::FxSlotParam::checked(descriptor, f64::from(self.frequency()))
                    .expect("sub-mono config initial value fits declared domain")
            })
            .collect()
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        _pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(SubMono::new(rate, max_rate, *self)?))
    }
}

impl SubMono {
    /// Prepares a sub-mono processor that runs at every rate up to `max_rate`.
    ///
    /// # Errors
    /// Refuses a maximum rate below `rate`, a failed filter design, or invalid
    /// parameter domains.
    pub fn new(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: SubMonoConfig,
    ) -> Result<Self, SubMonoError> {
        if max_rate < rate {
            return Err(SubMonoError::SampleRate(max_rate));
        }
        let target = config.frequency();
        let frequency = f64::from(target);
        Ok(Self {
            target,
            max_rate,
            sample_rate: rate,
            frequency: SmoothedParam64::new(
                frequency,
                f64::from(Frequency::MAX) - f64::from(Frequency::MIN),
                consts::SUB_MONO_SMOOTHING,
                rate,
            ),
            low_cut: StateVariableFilter::new(),
            side: StateVariableFilter::new(),
            low_cut_design: high_pass_design(rate, consts::SUB_MONO_LOW_CUT_HZ)?,
            side_design: high_pass_design(rate, frequency)?,
            parameters: parameter_domains()?,
        })
    }

    /// High-passes the side plane at the gliding crossover, then at the settled design.
    fn filter_side(&mut self, side: &mut [f32]) -> Result<(), SubMonoError> {
        let count = side.len();
        if self.frequency.has_settled() {
            self.side
                .process_fixed(&mut [&mut *side], 0..count, &self.side_design)?;
            return Ok(());
        }
        let mut cutoffs = [0.0; SVF_CHUNK_FRAMES];
        let cutoffs = cutoffs.get_mut(..count).ok_or(SubMonoError::Shape)?;
        let ceiling = cutoff_ceiling(self.sample_rate);
        let mut gliding = 0;
        for slot in &mut *cutoffs {
            if self.frequency.has_settled() {
                break;
            }
            self.frequency.next_smoothed();
            self.frequency.settle();
            *slot = self.frequency.current_value().min(ceiling);
            gliding += 1;
        }
        if gliding > 0 {
            let glide = cutoffs.get(..gliding).ok_or(SubMonoError::Shape)?;
            self.side.process(
                &mut [&mut *side],
                0..gliding,
                glide,
                self.sample_rate,
                FRAC_1_SQRT_2,
                Response::HighPass,
            )?;
        }
        if gliding < count {
            self.side
                .process_fixed(&mut [&mut *side], gliding..count, &self.side_design)?;
        }
        Ok(())
    }

    /// Prepared native domain of the crossover frequency.
    #[must_use]
    pub fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    /// Writes the stereo output across arbitrary block partitions.
    ///
    /// # Errors
    /// [`SubMonoError::Shape`] when frame counts differ; no signal or state is
    /// modified on refusal.
    pub fn process(
        &mut self,
        input: [&[f32]; 2],
        wet: [&mut [f32]; 2],
    ) -> Result<(), SubMonoError> {
        let [first, second] = input;
        let [left, right] = wet;
        let frames = first.len();
        if second.len() != frames || left.len() != frames || right.len() != frames {
            return Err(SubMonoError::Shape);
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
    ) -> Result<(), SubMonoError> {
        let [in_left, in_right] = input;
        let [out_left, out_right] = wet;
        let count = out_left.len();
        if self.tail_exhausted() && input.iter().all(|plane| last_loud(plane, 0.0).is_none()) {
            advance_frequency(&mut self.frequency, count);
            out_left.fill(0.0);
            out_right.fill(0.0);
            return Ok(());
        }
        out_left.copy_from_slice(in_left);
        out_right.copy_from_slice(in_right);
        self.low_cut.process_fixed(
            &mut [&mut *out_left, &mut *out_right],
            0..count,
            &self.low_cut_design,
        )?;
        scale_in_place(out_left, consts::SUB_MONO_MID_SIDE);
        scale_in_place(out_right, consts::SUB_MONO_MID_SIDE);
        let mut scratch = [0.0_f32; SVF_CHUNK_FRAMES];
        let side = scratch.get_mut(..count).ok_or(SubMonoError::Shape)?;
        side.copy_from_slice(out_left);
        sub(side, out_right);
        add(out_right, out_left);
        self.filter_side(side)?;
        out_right.copy_from_slice(out_left);
        add(side, out_left);
        sub(out_right, side);
        Ok(())
    }

    /// Clears filter history and finishes the running crossover glide.
    pub fn reset(&mut self) {
        self.low_cut.reset();
        self.side.reset();
        self.frequency.reset_to_target();
    }

    /// Moves the running processor to `sample_rate`, keeping history and the crossover.
    ///
    /// # Errors
    /// [`SubMonoError::SampleRate`] when `sample_rate` exceeds the prepared
    /// maximum, leaving tuning and history unchanged.
    pub fn retune(&mut self, sample_rate: NonZeroU32) -> Result<(), SubMonoError> {
        if sample_rate > self.max_rate {
            return Err(SubMonoError::SampleRate(sample_rate));
        }
        if sample_rate == self.sample_rate {
            return Ok(());
        }
        let low_cut_design = high_pass_design(sample_rate, consts::SUB_MONO_LOW_CUT_HZ)?;
        let side_design = high_pass_design(sample_rate, f64::from(self.target))?;
        self.sample_rate = sample_rate;
        self.low_cut_design = low_cut_design;
        self.side_design = side_design;
        self.frequency.update_sample_rate(sample_rate);
        Ok(())
    }

    /// Applies a native crossover frequency from the next frame along a glide.
    ///
    /// # Errors
    /// Refuses undeclared indices or values outside the ranged frequency domain
    /// without altering the running configuration.
    pub fn set(&mut self, change: FxParamChange) -> Result<(), SubMonoError> {
        let invalid = || SubMonoError::Parameter {
            index: change.index,
            value: change.value,
        };
        if change.index != 0 {
            return Err(invalid());
        }
        let next = Frequency::checked(change.value).ok_or_else(invalid)?;
        if next == self.target {
            return Ok(());
        }
        let side_design = high_pass_design(self.sample_rate, f64::from(next))?;
        self.target = next;
        self.side_design = side_design;
        self.frequency.set_value(f64::from(next));
        Ok(())
    }

    /// Whether both filters hold no history since their residual retired.
    #[must_use]
    pub fn tail_exhausted(&self) -> bool {
        self.low_cut.is_reset() && self.side.is_reset()
    }
}

impl DeckEffect for SubMono {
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

    /// Keeps the current value when `change` lies outside the declared domain.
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

fn advance_frequency(frequency: &mut SmoothedParam64, frames: usize) {
    for _ in 0..frames {
        if frequency.has_settled() {
            break;
        }
        frequency.next_smoothed();
        frequency.settle();
    }
}

fn cutoff_ceiling(rate: NonZeroU32) -> f64 {
    (consts::NYQUIST_SHARE * f64::from(rate.get())).min(SvfDesign::max_cutoff(rate))
}

fn high_pass_design(rate: NonZeroU32, cutoff: f64) -> Result<SvfDesign, SubMonoError> {
    Ok(SvfDesign::new(
        rate,
        cutoff.min(cutoff_ceiling(rate)),
        FRAC_1_SQRT_2,
        Response::HighPass,
    )?)
}

fn parameter_domains() -> Result<[FxParamDescriptor; 1], SubMonoError> {
    let Some(frequency) = FxParamDescriptor::checked(
        f64::from(Frequency::MIN)..=f64::from(Frequency::MAX),
        FxParamUnit::Hertz,
        Some(FxParamMapping::Log),
    ) else {
        return Err(SubMonoError::ParameterDomain);
    };
    Ok([frequency])
}
