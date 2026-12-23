use std::{
    array,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_dsp::{
    filter::{Biquad, Coefficients, FilterError, Hertz, Type},
    param::SmoothedParam64,
    scale_in_place,
};
use num_traits::AsPrimitive;

use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, consts,
    deck_effect::stereo_frame_count,
    eq::{EqBandConfig, FilterKind},
};

/// Prepared stereo graphic EQ.
///
/// The preamp scales the input once. Ten biquad sections in series then
/// apply a low shelf, eight peaks and a high shelf. A change glides: the
/// preamp moves each frame, and the gliding bands retune their sections on
/// a fixed grid of frames that continues across process calls. Thus the
/// block size does not change the output, and silence does not end a glide.
/// The tail ends when the sections retire their history on silence. Then
/// the EQ rests and takes changes at once.
pub(super) struct GraphicEq {
    sections: Biquad,
    rate: NonZeroU32,
    /// Preamp as an amplitude ratio.
    preamp: SmoothedParam64,
    bands: [Band; consts::GRAPHIC_EQ_BANDS],
    parameters: [FxParamDescriptor; consts::GRAPHIC_EQ_BANDS + 1],
    /// Position of the next frame in the retune period of the gliding bands.
    grid: usize,
}

/// One band and the reach of its section at the current rate.
struct Band {
    config: EqBandConfig,
    reach: Reach,
    /// Gain in dB.
    gain: SmoothedParam64,
}

/// Whether the section of a band follows its gain at the current rate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// The section holds the band design at the current gain.
    Shaped,
    /// The rate or the `f32` precision of the filter cannot hold the band at
    /// some gain in the range. The section passes the signal unchanged at
    /// every gain until the next rate change.
    Bypassed,
}

impl GraphicEq {
    /// Moves each gliding band gain with `step`. A shaped band then retunes
    /// its section to the gain it reaches.
    fn move_bands(&mut self, step: impl Fn(&mut SmoothedParam64)) -> Result<(), FilterError> {
        for (section, band) in self.bands.iter_mut().enumerate() {
            if band.gain.has_settled() {
                continue;
            }
            step(&mut band.gain);
            if band.reach == Reach::Shaped {
                band.place(&mut self.sections, section, self.rate)?;
            }
        }
        Ok(())
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) -> Result<(), FilterError> {
        let frames = stereo_frame_count(input, &wet).ok_or(FilterError::Shape)?;
        let [left, right] = wet;
        for (plane, out) in input.into_iter().zip([&mut *left, &mut *right]) {
            out.copy_from_slice(plane);
        }
        let period = consts::GRAPHIC_EQ_RETUNE_FRAMES;
        let mut start = 0;
        while start < frames {
            if self.grid == 0 {
                self.move_bands(|gain| glide(gain, period))?;
            }
            let rest = frames.saturating_sub(start);
            let steady = self.bands.iter().all(|band| band.gain.has_settled());
            let span = if steady {
                rest
            } else {
                rest.min(period.saturating_sub(self.grid))
            };
            let end = start.saturating_add(span);
            let planes = (left.get_mut(start..end), right.get_mut(start..end));
            let (Some(span_left), Some(span_right)) = planes else {
                return Err(FilterError::Shape);
            };
            amplify(&mut self.preamp, [span_left, span_right]);
            self.sections
                .process(&mut [&mut *left, &mut *right], start..end)?;
            self.grid = self.grid.saturating_add(span) % period;
            start = end;
        }
        Ok(())
    }

    /// Decides the reach of each band at `rate` and puts each design in its
    /// section.
    fn retune(&mut self, rate: NonZeroU32) -> Result<(), FilterError> {
        self.rate = rate;
        self.preamp.update_sample_rate(rate);
        for (section, band) in self.bands.iter_mut().enumerate() {
            band.gain.update_sample_rate(rate);
            band.reach = if representable(&band.config, rate) {
                Reach::Shaped
            } else {
                Reach::Bypassed
            };
            band.place(&mut self.sections, section, rate)?;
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
            let band = self.bands.get_mut(band).ok_or(FilterError::Shape)?;
            band.gain.set_value(change.value);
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

    /// Prepares a flat EQ at `rate`.
    ///
    /// # Errors
    /// Propagates a filter the platform refuses.
    pub(super) fn try_new(rate: NonZeroU32) -> Result<Self, FilterError> {
        let sections = NonZeroUsize::new(consts::GRAPHIC_EQ_BANDS).ok_or(FilterError::Shape)?;
        let range = consts::GRAPHIC_EQ_RANGE_DB;
        let smoother =
            |value, span| SmoothedParam64::new(value, span, consts::GRAPHIC_EQ_SMOOTHING, rate);
        let band = |config| Band {
            config,
            reach: Reach::Bypassed,
            gain: smoother(0.0, 2.0 * range),
        };
        let mut eq = Self {
            sections: Biquad::new(consts::STEREO, sections)?,
            rate,
            preamp: smoother(1.0, amplitude(range) - amplitude(-range)),
            bands: bands().map(band),
            parameters: parameter_domains(),
            grid: 0,
        };
        eq.retune(rate)?;
        Ok(eq)
    }
}

impl Band {
    /// Puts the design at the current gain in `section`, or a section that
    /// passes the signal unchanged when the band is bypassed. When the filter
    /// refuses the design, the band is bypassed until the next rate change.
    fn place(
        &mut self,
        sections: &mut Biquad,
        section: usize,
        rate: NonZeroU32,
    ) -> Result<(), FilterError> {
        if self.reach == Reach::Shaped {
            let design = shape(&self.config, self.gain.current_value(), rate);
            if design.is_some_and(|design| sections.retune(section, design).is_ok()) {
                return Ok(());
            }
            self.reach = Reach::Bypassed;
        }
        sections.retune(section, consts::BIQUAD_IDENTITY)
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
fn bands() -> [EqBandConfig; consts::GRAPHIC_EQ_BANDS] {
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
pub(super) fn parameter_domains() -> [FxParamDescriptor; consts::GRAPHIC_EQ_BANDS + 1] {
    let range = -consts::GRAPHIC_EQ_RANGE_DB..=consts::GRAPHIC_EQ_RANGE_DB;
    let linear = Some(FxParamMapping::Linear);
    let gain = FxParamDescriptor::checked(range, FxParamUnit::Decibels, linear)
        .expect("invariant: the gain range is finite and ordered");
    array::from_fn(|_| gain.clone())
}

/// Whether the band stays stable and keeps its DC and Nyquist gain over
/// the gain range after its coefficients round to `f32`.
fn representable(band: &EqBandConfig, rate: NonZeroU32) -> bool {
    let range = consts::GRAPHIC_EQ_RANGE_DB;
    let [Some(low), Some(high)] = [-range, range].map(|gain| shape(band, gain, rate)) else {
        return false;
    };
    let stable = [low, high].into_iter().all(|design| {
        let Coefficients { a1, a2, .. } = design;
        let margin = (1.0 - a2.abs()).min(1.0 + a2 - a1.abs());
        margin > consts::BIQUAD_ROUNDING_MARGIN
    });
    stable && keeps_gain(band.kind(), [low, high])
}

/// Bounds rounding error for the continuous gain range from its two ends.
/// The DC and Nyquist numerator and denominator sums of the cookbook shelves
/// and peaks are monotone in gain, as is half the difference of `b0` and `b2`.
/// These five ranges bound each coefficient, even when that coefficient has
/// an interior extreme. Their largest half-ULPs bound the sum errors.
/// Peaks have equal `a1` and `b1`, so those rounding errors cancel.
fn keeps_gain(kind: FilterKind, ends: [Coefficients<f64>; 2]) -> bool {
    let [low, high] = ends.map(|design| {
        let Coefficients { a1, a2, b0, b1, b2 } = design;
        [
            1.0 + a1 + a2,
            1.0 - a1 + a2,
            b0 + b1 + b2,
            b0 - b1 + b2,
            (b0 - b2) * 0.5,
        ]
    });
    // Cover `f64` arithmetic in the endpoint sums and interval bounds.
    let slack = 64.0 * f64::EPSILON;
    let ranges: [[f64; 2]; 5] =
        array::from_fn(|i| [low[i].min(high[i]) - slack, low[i].max(high[i]) + slack]);
    let [
        [dc_min, dc_max],
        [ny_min, ny_max],
        [num_dc_min, num_dc_max],
        [num_ny_min, num_ny_max],
        [spread_min, spread_max],
    ] = ranges;
    let magnitude = |low: f64, high: f64| low.abs().max(high.abs());
    let limits = [
        magnitude((dc_min - ny_max) * 0.5, (dc_max - ny_min) * 0.5),
        magnitude((dc_min + ny_min) * 0.5 - 1.0, (dc_max + ny_max) * 0.5 - 1.0),
        (num_dc_max + num_ny_max) * 0.25 + spread_max,
        magnitude(
            (num_dc_min - num_ny_max) * 0.5,
            (num_dc_max - num_ny_min) * 0.5,
        ),
        magnitude(
            (num_dc_min + num_ny_min) * 0.25 - spread_max,
            (num_dc_max + num_ny_max) * 0.25 - spread_min,
        ),
    ];
    let [a1_error, a2_error, b0_error, b1_error, b2_error] = limits.map(|limit| {
        let limit: f32 = (limit + slack).as_();
        0.5 * (f64::from(limit.next_up()) - f64::from(limit))
    });
    let denominator_error = a1_error + a2_error;
    let numerator_error = b0_error + b1_error + b2_error;
    [(num_dc_min, dc_min), (num_ny_min, ny_min)]
        .into_iter()
        .all(|(numerator, denominator)| {
            if numerator <= 0.0 || denominator <= denominator_error {
                return false;
            }
            let relative_denominator_error = denominator_error / denominator;
            let relative_error = if kind == FilterKind::Peaking {
                let residual_error = b0_error + b2_error + a2_error + slack;
                let design_error = slack / denominator;
                (residual_error / (denominator - denominator_error) + design_error)
                    / (1.0 - design_error)
            } else {
                (numerator_error / numerator + relative_denominator_error)
                    / (1.0 - relative_denominator_error)
            };
            relative_error <= consts::BIQUAD_RESPONSE_MARGIN
        })
}

/// Cookbook coefficients of `band` raised by `gain` dB at `rate`, or `None`
/// when its centre does not sit below half of `rate`.
fn shape(band: &EqBandConfig, gain: f64, rate: NonZeroU32) -> Option<Coefficients<f64>> {
    let response = match band.kind() {
        FilterKind::LowShelf => Type::LowShelf(gain),
        FilterKind::Peaking => Type::PeakingEQ(gain),
        FilterKind::HighShelf => Type::HighShelf(gain),
    };
    let rate = Hertz::from_hz(f64::from(rate.get())).ok()?;
    let centre = Hertz::from_hz(f64::from(band.frequency())).ok()?;
    Coefficients::from_params(response, rate, centre, f64::from(band.q_factor())).ok()
}

/// The amplitude ratio of `db` decibels.
fn amplitude(db: f64) -> f64 {
    let base = f64::from(consts::DB_LOG_BASE);
    base.powf(db / f64::from(consts::DB_DIVISOR))
}
