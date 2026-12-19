use std::{
    array, mem,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_dsp::{
    filter::{Biquad, Coefficients, FilterError, Hertz, Type},
    param::SmoothedParam64,
    scale_in_place,
};
use num_traits::AsPrimitive;

use super::{BANDS, BandLevelWriter};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, consts,
    deck_effect::stereo_frame_count,
    eq::{EqBandConfig, FilterKind},
};

/// Prepared stereo graphic EQ.
///
/// The preamp scales the input once. Ten biquad sections in series then
/// apply a low shelf, eight peaks and a high shelf. A section that cannot
/// sit below half the rate passes the signal unchanged. A change glides:
/// the preamp moves each frame, and a moving band retunes its section each
/// few frames. The tail ends when the sections retire their history on
/// silence. Then the EQ rests: changes apply at once, and the meter clears
/// and starts a new interval.
pub(super) struct GraphicEq {
    bands: [EqBandConfig; BANDS],
    /// Band gains in dB.
    gains: [SmoothedParam64; BANDS],
    /// Preamp as an amplitude ratio.
    preamp: SmoothedParam64,
    rate: NonZeroU32,
    sections: Biquad,
    meter: Option<Meter>,
    parameters: [FxParamDescriptor; BANDS + 1],
}

/// Ten band-pass filters in parallel on the EQ output, one per band centre.
/// They stay out of the output and the tail.
struct Meter {
    filters: Box<[Biquad]>,
    levels: BandLevelWriter,
    /// Whether the EQ rested since the last report, which ends that interval.
    restarted: bool,
}

impl GraphicEq {
    /// Prepares a flat EQ at `rate` that measures into `levels` when given.
    ///
    /// # Errors
    /// Propagates a filter the platform refuses.
    pub(super) fn try_new(
        rate: NonZeroU32,
        levels: Option<BandLevelWriter>,
    ) -> Result<Self, FilterError> {
        let sections = NonZeroUsize::new(BANDS).ok_or(FilterError::Shape)?;
        let range = consts::GRAPHIC_EQ_RANGE_DB;
        let smoother =
            |value, span| SmoothedParam64::new(value, span, consts::GRAPHIC_EQ_SMOOTHING, rate);
        let mut eq = Self {
            bands: bands(),
            gains: array::from_fn(|_| smoother(0.0, 2.0 * range)),
            preamp: smoother(1.0, amplitude(range) - amplitude(-range)),
            rate,
            sections: Biquad::new(consts::STEREO, sections)?,
            meter: levels.map(Meter::try_new).transpose()?,
            parameters: parameter_domains(),
        };
        eq.retune(rate)?;
        Ok(eq)
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) -> Result<(), FilterError> {
        let frames = stereo_frame_count(input, &wet).ok_or(FilterError::Shape)?;
        let [left, right] = wet;
        for (plane, out) in input.into_iter().zip([&mut *left, &mut *right]) {
            out.copy_from_slice(plane);
        }
        let mut start = 0;
        while start < frames {
            let end = if self.gains.iter().all(SmoothedParam64::has_settled) {
                frames
            } else {
                frames.min(start.saturating_add(consts::GRAPHIC_EQ_RETUNE_FRAMES))
            };
            let span = start..end;
            self.move_bands(|gain| glide(gain, span.len()))?;
            let planes = (left.get_mut(span.clone()), right.get_mut(span.clone()));
            let (Some(span_left), Some(span_right)) = planes else {
                return Err(FilterError::Shape);
            };
            amplify(&mut self.preamp, [span_left, span_right]);
            self.sections
                .process(&mut [&mut *left, &mut *right], span)?;
            start = end;
        }
        if let Some(meter) = &mut self.meter {
            meter.measure([left, right])?;
        }
        if self.sections.is_reset() {
            self.settle()?;
            if let Some(meter) = &mut self.meter {
                meter.rest();
            }
        }
        Ok(())
    }

    /// Starts a glide of the preamp or a band gain to a declared value in dB.
    /// A resting EQ takes the value at once.
    fn set(&mut self, change: FxParamChange) -> Result<(), FilterError> {
        let declared = self
            .parameters
            .get(change.index)
            .is_some_and(|domain| domain.contains(change.value));
        if !declared {
            return Err(FilterError::Parameters);
        }
        if let Some(band) = change.index.checked_sub(1) {
            let gain = self.gains.get_mut(band).ok_or(FilterError::Shape)?;
            gain.set_value(change.value);
        } else {
            self.preamp.set_value(amplitude(change.value));
        }
        if self.sections.is_reset() {
            self.settle()?;
        }
        Ok(())
    }

    /// Brings the preamp and every band gain to its target at once.
    fn settle(&mut self) -> Result<(), FilterError> {
        self.preamp.reset_to_target();
        self.move_bands(SmoothedParam64::reset_to_target)
    }

    /// Moves each gliding band gain with `step` and retunes its section to
    /// the gain it reaches.
    fn move_bands(&mut self, step: impl Fn(&mut SmoothedParam64)) -> Result<(), FilterError> {
        let bands = self.bands.iter().zip(&mut self.gains).enumerate();
        for (band, (config, gain)) in bands {
            if gain.has_settled() {
                continue;
            }
            step(gain);
            let design = shape(config, gain.current_value(), self.rate);
            tune(&mut self.sections, band, design, consts::BIQUAD_IDENTITY)?;
        }
        Ok(())
    }

    /// Designs every section and band-pass filter for `rate`.
    fn retune(&mut self, rate: NonZeroU32) -> Result<(), FilterError> {
        self.rate = rate;
        self.preamp.update_sample_rate(rate);
        let bands = self.bands.iter().zip(&mut self.gains).enumerate();
        for (band, (config, gain)) in bands {
            gain.update_sample_rate(rate);
            let design = shape(config, gain.current_value(), rate);
            tune(&mut self.sections, band, design, consts::BIQUAD_IDENTITY)?;
        }
        if let Some(meter) = &mut self.meter {
            meter.retune(&self.bands, rate)?;
        }
        Ok(())
    }
}

impl DeckEffect for GraphicEq {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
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
        self.sections.is_reset()
    }

    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        let _ = self.retune(sample_rate);
    }
}

impl Meter {
    fn try_new(levels: BandLevelWriter) -> Result<Self, FilterError> {
        let filter = |_| Biquad::new(consts::STEREO, NonZeroUsize::MIN);
        let filters = (0..BANDS).map(filter).collect::<Result<_, _>>()?;
        Ok(Self {
            filters,
            levels,
            restarted: false,
        })
    }

    /// Designs each band-pass filter for `rate`. A band that cannot sit below
    /// half the rate reads zero.
    fn retune(&mut self, bands: &[EqBandConfig], rate: NonZeroU32) -> Result<(), FilterError> {
        for (filter, band) in self.filters.iter_mut().zip(bands) {
            let q = consts::GRAPHIC_EQ_PEAK_Q;
            let design = design(Type::BandPass, band.frequency(), q, rate).map(unity_peak);
            tune(filter, 0, design, consts::BIQUAD_SILENT)?;
        }
        Ok(())
    }

    /// Reports the largest absolute sample each band-pass filter gives for
    /// `signal`. After a rest, the report replaces the levels.
    fn measure(&mut self, [left, right]: [&[f32]; 2]) -> Result<(), FilterError> {
        let mut peaks = [0.0_f32; BANDS];
        let mut scratch = [[0.0_f32; consts::EQ_BLOCK_FRAMES]; consts::STEREO.get()];
        let spans = left
            .chunks(consts::EQ_BLOCK_FRAMES)
            .zip(right.chunks(consts::EQ_BLOCK_FRAMES));
        for (span_left, span_right) in spans {
            let frames = span_left.len();
            for (filter, peak) in self.filters.iter_mut().zip(&mut peaks) {
                let [band_left, band_right] = &mut scratch;
                let band = (band_left.get_mut(..frames), band_right.get_mut(..frames));
                let (Some(band_left), Some(band_right)) = band else {
                    return Err(FilterError::Shape);
                };
                band_left.copy_from_slice(span_left);
                band_right.copy_from_slice(span_right);
                filter.process(&mut [&mut *band_left, &mut *band_right], 0..frames)?;
                let band = band_left.iter().chain(&*band_right);
                *peak = band.fold(*peak, |max, sample| max.max(sample.abs()));
            }
        }
        if mem::take(&mut self.restarted) {
            self.levels.replace(peaks);
        } else {
            self.levels.raise(peaks);
        }
        Ok(())
    }

    /// Clears the band-pass history and ends the reported interval.
    fn rest(&mut self) {
        self.filters.iter_mut().for_each(Biquad::reset);
        self.restarted = true;
    }
}

/// Scales both planes by the preamp, moving it each frame while it glides.
fn amplify(preamp: &mut SmoothedParam64, [left, right]: [&mut [f32]; 2]) {
    if preamp.has_settled() {
        let gain = preamp.current_value().as_();
        scale_in_place(left, gain);
        scale_in_place(right, gain);
        return;
    }
    for (left, right) in left.iter_mut().zip(right) {
        preamp.next_smoothed();
        preamp.settle();
        let gain: f32 = preamp.current_value().as_();
        *left *= gain;
        *right *= gain;
    }
}

/// Moves `gain` up to `frames` frames towards its target.
fn glide(gain: &mut SmoothedParam64, frames: usize) {
    for _ in 0..frames {
        gain.next_smoothed();
        if gain.settle() {
            break;
        }
    }
}

/// The ten bands: a low shelf, eight peaks one octave apart and a high shelf.
fn bands() -> [EqBandConfig; BANDS] {
    let peak = |frequency| {
        let band = EqBandConfig::builder().frequency(frequency);
        band.q_factor(consts::GRAPHIC_EQ_PEAK_Q).build()
    };
    let shelf = |kind, frequency| {
        EqBandConfig::builder()
            .kind(kind)
            .frequency(frequency)
            .build()
    };
    let mut bands = consts::GRAPHIC_EQ_CENTRES.map(peak);
    let [low, .., high] = &mut bands;
    *low = shelf(FilterKind::LowShelf, low.frequency());
    *high = shelf(FilterKind::HighShelf, high.frequency());
    bands
}

/// The dB domains of the preamp and the ten band gains.
pub(super) fn parameter_domains() -> [FxParamDescriptor; BANDS + 1] {
    let range = -consts::GRAPHIC_EQ_RANGE_DB..=consts::GRAPHIC_EQ_RANGE_DB;
    let linear = Some(FxParamMapping::Linear);
    let gain = FxParamDescriptor::checked(range, FxParamUnit::Decibels, linear)
        .expect("invariant: the gain range is finite and ordered");
    array::from_fn(|_| gain.clone())
}

/// The response of `band` raised by `gain` dB at `rate`.
fn shape(band: &EqBandConfig, gain: f64, rate: NonZeroU32) -> Option<Coefficients<f64>> {
    let response = match band.kind() {
        FilterKind::LowShelf => Type::LowShelf(gain),
        FilterKind::Peaking => Type::PeakingEQ(gain),
        FilterKind::HighShelf => Type::HighShelf(gain),
    };
    design(response, band.frequency(), band.q_factor(), rate)
}

/// Cookbook coefficients of `response` at `centre` hertz, or `None` when the
/// centre does not sit below half of `rate`.
fn design(response: Type<f64>, centre: f32, q: f32, rate: NonZeroU32) -> Option<Coefficients<f64>> {
    let rate = Hertz::from_hz(f64::from(rate.get())).ok()?;
    let centre = Hertz::from_hz(f64::from(centre)).ok()?;
    Coefficients::from_params(response, rate, centre, f64::from(q)).ok()
}

/// Divides a band-pass design by its Q, so its centre passes at unity.
fn unity_peak(band_pass: Coefficients<f64>) -> Coefficients<f64> {
    let q = f64::from(consts::GRAPHIC_EQ_PEAK_Q);
    let Coefficients { a1, a2, b0, b1, b2 } = band_pass;
    Coefficients {
        a1,
        a2,
        b0: b0 / q,
        b1: b1 / q,
        b2: b2 / q,
    }
}

/// Puts `design` in `section`, or `fallback` when there is no design or the
/// filter refuses it.
fn tune(
    filter: &mut Biquad,
    section: usize,
    design: Option<Coefficients<f64>>,
    fallback: Coefficients<f64>,
) -> Result<(), FilterError> {
    match design.map(|coefficients| filter.retune(section, coefficients)) {
        Some(Ok(())) => Ok(()),
        None | Some(Err(_)) => filter.retune(section, fallback),
    }
}

/// The amplitude ratio of `db` decibels.
fn amplitude(db: f64) -> f64 {
    let base = f64::from(consts::DB_LOG_BASE);
    base.powf(db / f64::from(consts::DB_DIVISOR))
}
