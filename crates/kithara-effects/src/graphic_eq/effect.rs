use std::{array, num::NonZeroU32};

use kithara_dsp::{filter::FilterError, scale_in_place};
use num_traits::AsPrimitive;

use crate::{
    FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, consts,
    deck_effect::stereo_frame_count,
    dsp::gain::amplitude,
    eq::{Cascade, EqBandConfig, FilterKind, Glide},
};

/// Prepared stereo graphic EQ.
///
/// The preamp scales the input once. Ten bands in series then apply a low
/// shelf, eight peaks and a high shelf. A change glides: the preamp moves
/// each frame, and the bands glide in their [`Cascade`]. The tail ends when
/// every glide has ended and the bands retire their history on silence.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get(vis = ""))]
pub(super) struct GraphicEq {
    bands: Cascade<{ consts::GRAPHIC_EQ_BANDS }>,
    /// Preamp as an amplitude ratio.
    preamp: Glide,
    #[field(get)]
    parameters: [FxParamDescriptor; consts::GRAPHIC_EQ_BANDS + 1],
}

impl GraphicEq {
    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) -> Result<(), FilterError> {
        stereo_frame_count(input, &wet).ok_or(FilterError::Shape)?;
        let [left, right] = wet;
        for (plane, out) in input.into_iter().zip([&mut *left, &mut *right]) {
            out.copy_from_slice(plane);
        }
        amplify(&mut self.preamp, [&mut *left, &mut *right]);
        self.bands.process([left, right])
    }

    fn set(&mut self, change: FxParamChange) -> Result<(), FilterError> {
        let declared = self
            .parameters
            .get(change.index)
            .is_some_and(|domain| domain.contains(change.value));
        if !declared {
            return Err(FilterError::Parameters);
        }
        if let Some(band) = change.index.checked_sub(1) {
            return self.bands.set(band, change.value);
        }
        self.preamp.set_value(amplitude(change.value));
        Ok(())
    }

    pub(super) fn new(rate: NonZeroU32) -> Self {
        let range = consts::GRAPHIC_EQ_RANGE_DB;
        let span = amplitude(range) - amplitude(-range);
        Self {
            bands: Cascade::new(bands(), rate),
            preamp: Glide::new(1.0, span, rate),
            parameters: parameter_domains(),
        }
    }

    fn reset(&mut self) {
        self.preamp.reset_to_target();
        self.bands.reset();
    }

    fn retune(&mut self, rate: NonZeroU32) {
        self.preamp.update_sample_rate(rate);
        self.bands.retune(rate);
    }

    fn tail_exhausted(&self) -> bool {
        self.preamp.has_settled() && self.bands.is_at_rest()
    }
}

crate::deck_effect::impl_deck_effect!(GraphicEq);

fn amplify(preamp: &mut Glide, [left, right]: [&mut [f32]; 2]) {
    if preamp.has_settled() {
        let gain = preamp.current_value().as_();
        scale_in_place(left, gain);
        scale_in_place(right, gain);
        return;
    }
    for (left, right) in left.iter_mut().zip(right) {
        let gain: f32 = preamp.next_smoothed().as_();
        *left *= gain;
        *right *= gain;
    }
}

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

pub(super) fn parameter_domains() -> [FxParamDescriptor; consts::GRAPHIC_EQ_BANDS + 1] {
    let range = -consts::GRAPHIC_EQ_RANGE_DB..=consts::GRAPHIC_EQ_RANGE_DB;
    let linear = Some(FxParamMapping::Linear);
    let gain = FxParamDescriptor::checked(range, FxParamUnit::Decibels, linear)
        .expect("invariant: the gain range is finite and ordered");
    array::from_fn(|_| gain.clone())
}
