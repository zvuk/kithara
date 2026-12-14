use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, PoolError, PoolRegion};
use kithara_dsp::{
    delay::{DelayError, DelayLine},
    last_loud,
};
use num_traits::ToPrimitive;

use super::{BaseDelay, ChorusConfig, Depth, Rate, StereoPhase, math};
use crate::{DeckEffect, FxParamChange, FxParamDescriptor, consts};

/// Why a chorus could not be prepared or a buffer shape or parameter was refused.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ChorusError {
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Delay(#[from] DelayError),
    #[error("chorus geometry is not representable at {0} Hz")]
    Geometry(NonZeroU32),
    #[error("chorus input and wet output must have the same stereo frame count")]
    Shape,
    #[error("chorus parameter {index} rejects value {value}")]
    Parameter { index: usize, value: f64 },
    #[error("chorus parameter bounds do not form valid native domains")]
    ParameterDomain,
}

/// Prepared stereo wet chorus with a sample-clocked LFO and bounded delay line.
#[derive(Debug)]
pub struct Chorus {
    line: DelayLine,
    sample_rate: NonZeroU32,
    max_rate: NonZeroU32,
    base_delay: BaseDelay,
    lfo_rate: Rate,
    depth: Depth,
    stereo_phase: StereoPhase,
    geometry: math::Geometry,
    phase: f64,
    phase_step: f64,
    parameters: [FxParamDescriptor; 4],
    tail_age: u64,
}

impl<S: HasPool<f32>> crate::FxSlot<S> for ChorusConfig {
    fn parameters(&self) -> Vec<crate::FxSlotParam> {
        let domains = math::parameter_domains().expect("chorus parameter domains");
        let values = [
            f64::from(self.base_delay()),
            f64::from(self.rate()),
            f64::from(self.depth()),
            f64::from(self.stereo_phase()),
        ];
        domains
            .into_iter()
            .zip(values)
            .map(|(descriptor, initial)| {
                crate::FxSlotParam::checked(descriptor, initial)
                    .expect("chorus config initial values fit declared domains")
            })
            .collect()
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, crate::FxPrepareError> {
        Ok(Box::new(Chorus::new(rate, max_rate, *self, pools)?))
    }
}

impl Chorus {
    /// Prepares stereo chorus delay storage for every rate up to `max_rate` off
    /// the audio thread.
    ///
    /// # Errors
    /// Refuses a maximum rate below `rate`, unavailable pool storage,
    /// unrepresentable geometry, or invalid parameter domains.
    pub fn new<S: HasPool<f32>>(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: ChorusConfig,
        pools: &PoolRegion<S>,
    ) -> Result<Self, ChorusError> {
        if max_rate < rate {
            return Err(ChorusError::Geometry(max_rate));
        }
        let parameters = math::parameter_domains()?;
        let line = DelayLine::new(consts::STEREO, math::capacity_frames(max_rate)?, pools)?;
        let (base_delay, lfo_rate, depth) = (config.base_delay(), config.rate(), config.depth());
        let geometry = math::geometry(rate, base_delay, depth)?;
        let tail_age = geometry.tail_bound;
        Ok(Self {
            line,
            sample_rate: rate,
            max_rate,
            base_delay,
            lfo_rate,
            depth,
            stereo_phase: config.stereo_phase(),
            geometry,
            phase: 0.0,
            phase_step: math::phase_increment(rate, lfo_rate),
            parameters,
            tail_age,
        })
    }

    /// Prepared native domains in base delay, rate, depth and stereo phase order.
    #[must_use]
    pub fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    /// Writes the stereo wet chorus signal across arbitrary block partitions.
    ///
    /// # Errors
    /// [`ChorusError::Shape`] when frame counts differ; no signal or state is
    /// modified on refusal.
    pub fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) -> Result<(), ChorusError> {
        let [first, second] = input;
        let frames = first.len();
        if second.len() != frames || wet.iter().any(|plane| plane.len() != frames) {
            return Err(ChorusError::Shape);
        }
        let [left, right] = wet;
        let mut cursor = 0;
        while cursor < frames {
            let count = span_len(
                self.geometry.span.get(),
                frames.wrapping_sub(cursor),
                self.geometry.tail_bound,
                self.tail_age,
            )?;
            let end = cursor.wrapping_add(count);
            let (in_span, out_span) = slice_stereo([first, second], [left, right], cursor..end)?;
            self.process_span(in_span, out_span)?;
            cursor = end;
        }
        Ok(())
    }

    fn process_span(
        &mut self,
        input: [&[f32]; 2],
        wet: [&mut [f32]; 2],
    ) -> Result<(), ChorusError> {
        let [in_left, in_right] = input;
        let [out_left, out_right] = wet;
        let count = in_left.len();
        let last = input.iter().filter_map(|plane| last_loud(plane, 0.0)).max();
        if self.tail_exhausted() && last.is_none() {
            math::advance_phase(&mut self.phase, self.phase_step, count);
            out_left.fill(0.0);
            out_right.fill(0.0);
            return Ok(());
        }
        math::read_modulated_pair(
            &self.line,
            &mut self.phase,
            (self.phase_step, self.stereo_phase),
            (self.geometry.base_frames, self.geometry.depth_frames),
            [out_left, out_right],
        )?;
        self.line.write(&[in_left, in_right], 0..count)?;
        record_tail(
            &mut self.line,
            last,
            count,
            (self.geometry.tail_bound, &mut self.tail_age),
        )
    }

    /// Moves the running chorus to `sample_rate` inside prepared storage.
    ///
    /// # Errors
    /// [`ChorusError::Geometry`] when `sample_rate` exceeds `max_rate`, leaving
    /// the running state unchanged.
    pub fn retune(&mut self, sample_rate: NonZeroU32) -> Result<(), ChorusError> {
        if sample_rate > self.max_rate {
            return Err(ChorusError::Geometry(sample_rate));
        }
        if sample_rate == self.sample_rate {
            return Ok(());
        }
        let was_exhausted = self.tail_exhausted();
        let geometry = math::geometry(sample_rate, self.base_delay, self.depth)?;
        self.sample_rate = sample_rate;
        self.phase_step = math::phase_increment(sample_rate, self.lfo_rate);
        self.geometry = geometry;
        apply_tail_bound(
            &mut self.line,
            self.geometry.tail_bound,
            &mut self.tail_age,
            was_exhausted,
        );
        Ok(())
    }

    /// Applies a native parameter from the next frame while keeping delay history.
    ///
    /// # Errors
    /// Refuses undeclared indices or values outside their ranged domains without
    /// altering the running configuration.
    pub fn set(&mut self, change: FxParamChange) -> Result<(), ChorusError> {
        let invalid = || ChorusError::Parameter {
            index: change.index,
            value: change.value,
        };
        let was_exhausted = self.tail_exhausted();
        match change.index {
            0 => {
                let base_delay = BaseDelay::checked(change.value).ok_or_else(invalid)?;
                let geometry = math::geometry(self.sample_rate, base_delay, self.depth)?;
                self.base_delay = base_delay;
                self.geometry = geometry;
                apply_tail_bound(
                    &mut self.line,
                    self.geometry.tail_bound,
                    &mut self.tail_age,
                    was_exhausted,
                );
            }
            1 => {
                let lfo_rate = Rate::checked(change.value).ok_or_else(invalid)?;
                self.lfo_rate = lfo_rate;
                self.phase_step = math::phase_increment(self.sample_rate, lfo_rate);
            }
            2 => {
                let depth = Depth::checked(change.value).ok_or_else(invalid)?;
                let geometry = math::geometry(self.sample_rate, self.base_delay, depth)?;
                self.depth = depth;
                self.geometry = geometry;
                apply_tail_bound(
                    &mut self.line,
                    self.geometry.tail_bound,
                    &mut self.tail_age,
                    was_exhausted,
                );
            }
            3 => self.stereo_phase = StereoPhase::checked(change.value).ok_or_else(invalid)?,
            _ => return Err(invalid()),
        }
        Ok(())
    }

    /// Whether the delayed tail has completely drained since the last loud input.
    #[must_use]
    pub fn tail_exhausted(&self) -> bool {
        self.tail_age >= self.geometry.tail_bound
    }
}

impl DeckEffect for Chorus {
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

fn apply_tail_bound(line: &mut DelayLine, bound: u64, tail_age: &mut u64, was_exhausted: bool) {
    if was_exhausted {
        *tail_age = bound;
    } else if *tail_age >= bound {
        *tail_age = bound;
        line.reset();
    }
}

fn record_tail(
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

fn span_len(
    span: usize,
    remaining_frames: usize,
    bound: u64,
    age: u64,
) -> Result<usize, ChorusError> {
    let mut count = span.min(remaining_frames);
    if age < bound {
        let tail_left = bound.wrapping_sub(age);
        count = tail_left
            .min(count.to_u64().ok_or(ChorusError::Shape)?)
            .to_usize()
            .ok_or(ChorusError::Shape)?;
    }
    Ok(count)
}

type StereoSpan<'a> = ([&'a [f32]; 2], [&'a mut [f32]; 2]);

fn slice_stereo<'a>(
    input: [&'a [f32]; 2],
    wet: [&'a mut [f32]; 2],
    range: std::ops::Range<usize>,
) -> Result<StereoSpan<'a>, ChorusError> {
    let [first, second] = input;
    let [left, right] = wet;
    let (Some(in_l), Some(in_r)) = (first.get(range.clone()), second.get(range.clone())) else {
        return Err(ChorusError::Shape);
    };
    let (Some(out_l), Some(out_r)) = (left.get_mut(range.clone()), right.get_mut(range)) else {
        return Err(ChorusError::Shape);
    };
    Ok(([in_l, in_r], [out_l, out_r]))
}
