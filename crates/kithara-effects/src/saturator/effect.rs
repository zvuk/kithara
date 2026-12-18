use std::{
    fmt,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_bufpool::PoolRegion;
use kithara_dsp::{
    filter::{Biquad, Coefficients, FilterError, OnePoleLowPass},
    last_loud, multiply_in_place, narrow_f64,
    param::SmoothedParam64,
    sanitize,
};
use num_traits::ToPrimitive;

use super::{Drive, SaturatorConfig};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, FxPrepareError,
    FxSlot, FxSlotParam, consts,
};

/// Why a saturator could not be prepared or a buffer shape or parameter was refused.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SaturatorError {
    #[error(transparent)]
    Filter(#[from] FilterError),
    #[error("saturator cannot run at {0} Hz")]
    SampleRate(NonZeroU32),
    #[error("saturator input and wet output must have the same stereo frame count")]
    Shape,
    #[error("saturator parameter {index} rejects value {value}")]
    Parameter { index: usize, value: f64 },
    #[error("saturator parameter bounds do not form valid native domains")]
    ParameterDomain,
}

/// Prepared stereo saturator. Each channel runs at eight times the rate: the input is zero-stuffed,
/// scaled by eight and low-passed. Drive raises the level by up to 12 dB into `tanh` and blends
/// that curve over the straight line, and the same twelfth-order elliptic low-pass removes
/// everything above 0.43 of the base rate before every eighth sample is kept. Both filters are
/// causal, so no delay is added beyond their own phase. One gain, the square root of the ratio of
/// slow averages of input and shaped stereo power, matches both channels to the input level. Drive
/// glides; any Drive above zero, once faded in, plays only the shaped output. A glide to zero ends
/// in a short fade to the input, and Drive settles at zero on the frame the fade does, from which
/// the input passes bit for bit. Non-finite samples count as silence.
#[non_exhaustive]
pub struct Saturator {
    max_rate: NonZeroU32,
    sample_rate: NonZeroU32,
    drive: SmoothedParam64,
    /// Linear position of the fade from the input (0) to the shaped output (1).
    fade: f64,
    fade_step: f64,
    interpolation: Biquad,
    decimation: Biquad,
    matching: OnePoleLowPass<2>,
    /// Whether both power averages have settled back on the floor.
    settled: bool,
    parameters: [FxParamDescriptor; 1],
}

impl fmt::Debug for Saturator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Saturator")
            .field("max_rate", &self.max_rate)
            .field("sample_rate", &self.sample_rate)
            .field("drive", &self.drive)
            .field("fade", &self.fade)
            .field("fade_step", &self.fade_step)
            .field("matching", &self.matching)
            .field("settled", &self.settled)
            .field("parameters", &self.parameters)
            .finish_non_exhaustive()
    }
}

impl<S> FxSlot<S> for SaturatorConfig {
    fn parameters(&self) -> Vec<FxSlotParam> {
        let domains = parameter_domains().expect("the Drive bounds are a finite ordered range");
        FxSlotParam::from_domains(domains, [f64::from(self.drive())])
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        _pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(Saturator::new(rate, max_rate, *self)?))
    }
}

impl Saturator {
    /// Prepares a saturator that runs at every rate up to `max_rate`.
    ///
    /// # Errors
    /// Refuses a maximum rate below `rate`, a failed filter, or invalid
    /// parameter domains.
    pub fn new(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: SaturatorConfig,
    ) -> Result<Self, SaturatorError> {
        if max_rate < rate {
            return Err(SaturatorError::SampleRate(max_rate));
        }
        let drive = f64::from(config.drive());
        Ok(Self {
            max_rate,
            sample_rate: rate,
            drive: SmoothedParam64::new(
                drive,
                f64::from(Drive::MAX) - f64::from(Drive::MIN),
                consts::SATURATOR_SMOOTHING,
                rate,
            ),
            fade: fade_of(drive),
            fade_step: fade_step(rate),
            interpolation: low_pass()?,
            decimation: low_pass()?,
            matching: OnePoleLowPass::new(matching_decay(rate)?)?,
            settled: true,
            parameters: parameter_domains()?,
        })
    }

    /// Prepared native domain of Drive.
    #[must_use]
    pub fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    /// Writes the stereo output across arbitrary block partitions.
    ///
    /// # Errors
    /// [`SaturatorError::Shape`] when frame counts differ; no signal or state
    /// is modified on refusal.
    pub fn process(
        &mut self,
        input: [&[f32]; 2],
        wet: [&mut [f32]; 2],
    ) -> Result<(), SaturatorError> {
        let [first, second] = input;
        let [left, right] = wet;
        let frames = first.len();
        if second.len() != frames || left.len() != frames || right.len() != frames {
            return Err(SaturatorError::Shape);
        }
        for (((in_left, in_right), out_left), out_right) in first
            .chunks(consts::SATURATOR_CHUNK_FRAMES)
            .zip(second.chunks(consts::SATURATOR_CHUNK_FRAMES))
            .zip(left.chunks_mut(consts::SATURATOR_CHUNK_FRAMES))
            .zip(right.chunks_mut(consts::SATURATOR_CHUNK_FRAMES))
        {
            self.process_span([in_left, in_right], [out_left, out_right])?;
        }
        Ok(())
    }

    fn process_span(
        &mut self,
        input: [&[f32]; 2],
        wet: [&mut [f32]; 2],
    ) -> Result<(), SaturatorError> {
        let [in_left, in_right] = input;
        let [out_left, out_right] = wet;
        let controls = self.span_controls(out_left.len());
        let active = controls.frames;
        let (active_left, neutral_left) = out_left.split_at_mut(active);
        let (active_right, neutral_right) = out_right.split_at_mut(active);
        let (dry_left, rest_left) = in_left.split_at(active);
        let (dry_right, rest_right) = in_right.split_at(active);
        self.process_active(
            [dry_left, dry_right],
            [active_left, active_right],
            &controls,
        )?;
        if !neutral_left.is_empty() {
            neutral_left.copy_from_slice(rest_left);
            neutral_right.copy_from_slice(rest_right);
            self.clear_history();
        }
        Ok(())
    }

    /// Shapes the frames before Drive settles at zero; once both filters are
    /// at rest, silent input only feeds the power floor to the averages until
    /// they settle on it.
    fn process_active(
        &mut self,
        input: [&[f32]; 2],
        wet: [&mut [f32]; 2],
        controls: &SpanControls,
    ) -> Result<(), SaturatorError> {
        let [out_left, out_right] = wet;
        let count = controls.frames;
        if count == 0 {
            return Ok(());
        }
        if self.at_rest() && input.iter().all(|plane| last_loud(plane, 0.0).is_none()) {
            let mut floor = [[consts::SATURATOR_POWER_FLOOR; consts::SATURATOR_CHUNK_FRAMES];
                consts::STEREO.get()];
            self.average_powers(&mut floor, count)?;
            self.settled = floor
                .iter()
                .all(|plane| plane[count - 1] <= consts::SATURATOR_SETTLED_POWER);
            out_left.fill(0.0);
            out_right.fill(0.0);
            return Ok(());
        }
        let dry = clean_input(input)?;
        let mut powers = [[0.0; consts::SATURATOR_CHUNK_FRAMES]; consts::STEREO.get()];
        self.shape(
            &dry,
            controls,
            &mut powers,
            [&mut *out_left, &mut *out_right],
        )?;
        self.average_powers(&mut powers, count)?;
        self.settled = false;
        let gains = matching_gains(&powers, count);
        multiply_in_place(out_left, &gains);
        multiply_in_place(out_right, &gains);
        blend_with_input([out_left, out_right], &dry, &controls.blends);
        Ok(())
    }

    /// Advances Drive and the fade frame by frame up to the first frame that
    /// settles into bypass, and derives the curve controls of the frames
    /// before it.
    fn span_controls(&mut self, count: usize) -> SpanControls {
        let (mut drives, mut pre_gains, mut blends) = (
            [0.0_f64; consts::SATURATOR_CHUNK_FRAMES],
            [0.0_f64; consts::SATURATOR_CHUNK_FRAMES],
            [0.0_f64; consts::SATURATOR_CHUNK_FRAMES],
        );
        let mut frames = 0;
        let mut curve = (f64::NAN, f64::NAN);
        for ((drive, pre_gain), blend) in drives
            .iter_mut()
            .zip(pre_gains.iter_mut())
            .zip(blends.iter_mut())
            .take(count)
        {
            if self.bypassed() {
                break;
            }
            let (next_drive, next_blend) = self.next_controls();
            if self.bypassed() {
                break;
            }
            if curve.0.to_bits() != next_drive.to_bits() {
                curve = (next_drive, consts::SATURATOR_DRIVE_GAIN.powf(next_drive));
            }
            (*drive, *pre_gain, *blend) = (next_drive, curve.1, next_blend);
            frames += 1;
        }
        let mut controls = SpanControls {
            frames,
            drives: [0.0; consts::SATURATOR_CHUNK_FRAMES],
            pre_gains: [0.0; consts::SATURATOR_CHUNK_FRAMES],
            blends: [0.0; consts::SATURATOR_CHUNK_FRAMES],
        };
        narrow_f64(&drives[..frames], &mut controls.drives[..frames]);
        narrow_f64(&pre_gains[..frames], &mut controls.pre_gains[..frames]);
        narrow_f64(&blends[..frames], &mut controls.blends[..frames]);
        controls
    }

    /// Runs `dry` through the oversampled curve into `wet`, recording input and
    /// shaped stereo power per frame.
    fn shape(
        &mut self,
        dry: &[[f32; consts::SATURATOR_CHUNK_FRAMES]; consts::STEREO.get()],
        controls: &SpanControls,
        powers: &mut [[f32; consts::SATURATOR_CHUNK_FRAMES]; consts::STEREO.get()],
        wet: [&mut [f32]; 2],
    ) -> Result<(), SaturatorError> {
        let count = controls.frames;
        let span = count * consts::SATURATOR_OVERSAMPLING;
        let mut oversampled =
            [[0.0_f32; consts::SATURATOR_OVERSAMPLED_FRAMES]; consts::STEREO.get()];
        for (plane, dry) in oversampled.iter_mut().zip(dry) {
            for (slot, sample) in plane
                .iter_mut()
                .step_by(consts::SATURATOR_OVERSAMPLING)
                .zip(dry.iter().take(count))
            {
                *slot = consts::SATURATOR_OVERSAMPLING_GAIN * *sample;
            }
        }
        let [up_left, up_right] = &mut oversampled;
        let mut planes = [
            up_left.get_mut(..span).ok_or(SaturatorError::Shape)?,
            up_right.get_mut(..span).ok_or(SaturatorError::Shape)?,
        ];
        self.interpolation.process(&mut planes, 0..span)?;
        let [input_power, shaped_power] = powers;
        stereo_power(&planes, input_power);
        for plane in &mut planes {
            saturate(plane, &controls.drives, &controls.pre_gains);
        }
        stereo_power(&planes, shaped_power);
        self.decimation.process(&mut planes, 0..span)?;
        for (out, plane) in wet.into_iter().zip(&planes) {
            for (sample, shaped) in out
                .iter_mut()
                .zip(plane.iter().step_by(consts::SATURATOR_OVERSAMPLING))
            {
                *sample = *shaped;
            }
        }
        Ok(())
    }

    /// Feeds one span of input and shaped stereo power into the slow averages.
    fn average_powers(
        &mut self,
        powers: &mut [[f32; consts::SATURATOR_CHUNK_FRAMES]; consts::STEREO.get()],
        count: usize,
    ) -> Result<(), FilterError> {
        let [input, shaped] = powers;
        self.matching
            .process(&mut [&mut input[..], &mut shaped[..]], 0..count)
    }

    /// Advances the Drive glide and the fade by one frame.
    ///
    /// The fade opens whenever Drive is not landing at zero. Once a glide to
    /// zero would settle, the fade closes instead and Drive keeps gliding
    /// unsettled until the fade reaches the input, so both land on one frame.
    fn next_controls(&mut self) -> (f64, f64) {
        if !self.drive.has_settled() {
            self.drive.next_smoothed();
        }
        let closing = self.landing_at_zero();
        self.fade = if closing {
            (self.fade - self.fade_step).max(0.0)
        } else {
            (self.fade + self.fade_step).min(1.0)
        };
        if !closing || self.fade == 0.0 {
            self.drive.settle();
        }
        (self.drive.current_value(), blend_of(self.fade))
    }

    /// Whether Drive targets zero and lies within its settling step of it.
    fn landing_at_zero(&self) -> bool {
        let mut probe = self.drive;
        probe.settle();
        probe.current_value() == 0.0
    }

    /// Whether Drive has settled at zero, which it does only together with
    /// the fade reaching the input.
    fn bypassed(&self) -> bool {
        self.drive.has_settled() && self.drive.current_value() == 0.0
    }

    fn clear_history(&mut self) {
        self.interpolation.reset();
        self.decimation.reset();
        self.matching.reset();
        self.settled = true;
    }

    /// Clears filter and matching history and finishes the running Drive glide.
    pub fn reset(&mut self) {
        self.clear_history();
        self.drive.reset_to_target();
        self.fade = fade_of(self.drive.current_value());
    }

    /// Moves the running saturator to `sample_rate`, keeping history and Drive.
    ///
    /// # Errors
    /// [`SaturatorError::SampleRate`] when `sample_rate` exceeds the prepared
    /// maximum, leaving timing and history unchanged.
    pub fn retune(&mut self, sample_rate: NonZeroU32) -> Result<(), SaturatorError> {
        if sample_rate > self.max_rate {
            return Err(SaturatorError::SampleRate(sample_rate));
        }
        if sample_rate == self.sample_rate {
            return Ok(());
        }
        self.matching.retune(matching_decay(sample_rate)?)?;
        self.sample_rate = sample_rate;
        self.drive.update_sample_rate(sample_rate);
        self.fade_step = fade_step(sample_rate);
        Ok(())
    }

    /// Glides to a native Drive from the next frame.
    ///
    /// # Errors
    /// Refuses undeclared indices or values outside the ranged Drive domain
    /// without altering the running configuration.
    pub fn set(&mut self, change: FxParamChange) -> Result<(), SaturatorError> {
        let invalid = || SaturatorError::Parameter {
            index: change.index,
            value: change.value,
        };
        if change.index != 0 {
            return Err(invalid());
        }
        let next = f64::from(Drive::checked(change.value).ok_or_else(invalid)?);
        if self.bypassed() {
            self.clear_history();
        }
        self.drive.set_value(next);
        Ok(())
    }

    /// Whether both filters hold no history since their residual retired and
    /// the level matching has settled back on the power floor, so sound after
    /// the silence starts as on a fresh saturator.
    #[must_use]
    pub fn tail_exhausted(&self) -> bool {
        self.at_rest() && self.settled
    }

    /// Whether both filters hold no history since their residual retired.
    fn at_rest(&self) -> bool {
        self.interpolation.is_reset() && self.decimation.is_reset()
    }
}

impl DeckEffect for Saturator {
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

    /// Keeps the current timing when `sample_rate` exceeds the prepared maximum.
    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        let _ = self.retune(sample_rate);
    }
}

/// Per-frame controls of the frames of one span before bypass, narrowed for
/// the sample loops.
struct SpanControls {
    frames: usize,
    drives: [f32; consts::SATURATOR_CHUNK_FRAMES],
    pre_gains: [f32; consts::SATURATOR_CHUNK_FRAMES],
    blends: [f32; consts::SATURATOR_CHUNK_FRAMES],
}

/// Copies both input planes with non-finite samples silenced and the level
/// clamped to the input limit.
fn clean_input(
    input: [&[f32]; 2],
) -> Result<[[f32; consts::SATURATOR_CHUNK_FRAMES]; consts::STEREO.get()], SaturatorError> {
    let mut dry = [[0.0_f32; consts::SATURATOR_CHUNK_FRAMES]; consts::STEREO.get()];
    for (plane, source) in dry.iter_mut().zip(input) {
        let plane = plane.get_mut(..source.len()).ok_or(SaturatorError::Shape)?;
        plane.copy_from_slice(source);
        sanitize(plane);
        for sample in plane {
            *sample = sample.clamp(
                -consts::SATURATOR_INPUT_LIMIT,
                consts::SATURATOR_INPUT_LIMIT,
            );
        }
    }
    Ok(dry)
}

/// Raises each frame's samples by its pre-gain into `tanh` and blends the
/// curve over the straight line by its Drive.
fn saturate(
    plane: &mut [f32],
    drives: &[f32; consts::SATURATOR_CHUNK_FRAMES],
    pre_gains: &[f32; consts::SATURATOR_CHUNK_FRAMES],
) {
    for ((frame, drive), pre_gain) in plane
        .as_chunks_mut::<{ consts::SATURATOR_OVERSAMPLING }>()
        .0
        .iter_mut()
        .zip(drives)
        .zip(pre_gains)
    {
        for sample in frame {
            *sample = drive.mul_add((pre_gain * *sample).tanh() - *sample, *sample);
        }
    }
}

/// The gains of the first `count` frames that match averaged shaped power to
/// averaged input power; both averages hold the power floor, so neither is
/// zero once a frame has been averaged.
fn matching_gains(
    powers: &[[f32; consts::SATURATOR_CHUNK_FRAMES]; consts::STEREO.get()],
    count: usize,
) -> [f32; consts::SATURATOR_CHUNK_FRAMES] {
    let [input_power, shaped_power] = powers;
    let mut gains = [0.0_f32; consts::SATURATOR_CHUNK_FRAMES];
    for ((gain, input), shaped) in gains
        .iter_mut()
        .zip(input_power)
        .zip(shaped_power)
        .take(count)
    {
        *gain = (input / shaped).sqrt();
    }
    gains
}

/// Fades each frame whose blend is below one toward the cleaned input.
fn blend_with_input(
    wet: [&mut [f32]; 2],
    dry: &[[f32; consts::SATURATOR_CHUNK_FRAMES]; consts::STEREO.get()],
    blends: &[f32; consts::SATURATOR_CHUNK_FRAMES],
) {
    for (out, dry) in wet.into_iter().zip(dry) {
        for ((sample, dry), blend) in out
            .iter_mut()
            .zip(dry)
            .zip(blends)
            .filter(|(_, blend)| **blend < 1.0)
        {
            *sample = blend.mul_add(*sample - *dry, *dry);
        }
    }
}

/// Writes the power floor plus the power of both planes summed over the
/// oversampled samples of each base frame. Summing all of them, rather than
/// taking every eighth, keeps products above the base rate from folding into
/// the average.
fn stereo_power(planes: &[&mut [f32]; 2], output: &mut [f32]) {
    let [left, right] = planes;
    for ((power, left), right) in output
        .iter_mut()
        .zip(left.as_chunks::<{ consts::SATURATOR_OVERSAMPLING }>().0)
        .zip(right.as_chunks::<{ consts::SATURATOR_OVERSAMPLING }>().0)
    {
        *power = left
            .iter()
            .chain(right)
            .fold(consts::SATURATOR_POWER_FLOOR, |sum, sample| {
                sample.mul_add(*sample, sum)
            });
    }
}

/// Settled fade at `drive`: the shaped output above zero, the input at zero.
fn fade_of(drive: f64) -> f64 {
    if drive > 0.0 { 1.0 } else { 0.0 }
}

/// Per-frame advance of the linear fade position at `rate`.
fn fade_step(rate: NonZeroU32) -> f64 {
    (consts::SATURATOR_FADE_SECONDS * f64::from(rate.get()))
        .max(1.0)
        .recip()
}

/// Smoothstep of the linear fade position: exactly 0 and 1 at the ends with a
/// flat start and finish, so the output takes no step entering or leaving it.
fn blend_of(fade: f64) -> f64 {
    fade * fade * (-2.0_f64).mul_add(fade, 3.0)
}

/// Feedback of the slow power averages that match the output level.
fn matching_decay(rate: NonZeroU32) -> Result<f32, FilterError> {
    (-(consts::SATURATOR_MATCH_SECONDS * f64::from(rate.get())).recip())
        .exp()
        .to_f32()
        .ok_or(FilterError::Parameters)
}

/// The oversampling low-pass for both channels, starting at rest.
fn low_pass() -> Result<Biquad, FilterError> {
    let sections = NonZeroUsize::new(consts::SATURATOR_LOW_PASS.len()).ok_or(FilterError::Shape)?;
    let mut filter = Biquad::new(consts::STEREO, sections)?;
    for (section, [b0, b1, b2, a1, a2]) in consts::SATURATOR_LOW_PASS.into_iter().enumerate() {
        filter.retune(section, Coefficients { a1, a2, b0, b1, b2 })?;
    }
    Ok(filter)
}

fn parameter_domains() -> Result<[FxParamDescriptor; 1], SaturatorError> {
    let Some(drive) = FxParamDescriptor::checked(
        f64::from(Drive::MIN)..=f64::from(Drive::MAX),
        FxParamUnit::Ratio,
        Some(FxParamMapping::Linear),
    ) else {
        return Err(SaturatorError::ParameterDomain);
    };
    Ok([drive])
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    const LOUD: usize = 4_800;
    const SILENT_SECONDS: usize = 40;
    const SECOND: usize = 48_000;

    #[kithara::test(timeout(Long))]
    fn matching_history_never_turns_subnormal_in_long_silence() {
        let rate = NonZeroU32::new(48_000).expect("48 kHz is nonzero");
        let mut effect = Saturator::new(
            rate,
            rate,
            SaturatorConfig::builder().drive(Drive::MAX).build(),
        )
        .expect("prepared saturator");
        let loud = vec![0.5_f32; LOUD];
        let (mut left, mut right) = (vec![0.0_f32; LOUD], vec![0.0_f32; LOUD]);
        effect
            .process([&loud, &loud], [&mut left, &mut right])
            .expect("equal planes");
        let silence = vec![0.0_f32; SECOND];
        let (mut left, mut right) = (vec![0.0_f32; SECOND], vec![0.0_f32; SECOND]);
        for _ in 0..SILENT_SECONDS {
            effect
                .process([&silence, &silence], [&mut left, &mut right])
                .expect("equal planes");
        }
        let mut probe = [[0.0_f32; consts::SATURATOR_CHUNK_FRAMES]; consts::STEREO.get()];
        effect.average_powers(&mut probe, 1).expect("one frame");
        assert!(
            probe.iter().all(|plane| !plane[0].is_subnormal()),
            "matching history {:?} after {SILENT_SECONDS} s of silence",
            probe.map(|plane| plane[0])
        );
    }
}
