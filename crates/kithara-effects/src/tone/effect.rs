use std::{array, num::NonZeroU32};

use kithara_dsp::filter::FilterError;

use crate::{
    FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, consts,
    deck_effect::stereo_frame_count,
    dsp::gain::{amplitude, decibels},
    eq::{Cascade, EqBandConfig, FilterKind},
};

/// Prepared stereo tone control: a low shelf, a mid bell and a high shelf in
/// series.
///
/// The bands glide in their [`Cascade`]. With all three settled at unity the
/// input passes bit for bit.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get(vis = ""))]
pub(super) struct Tone {
    bands: Cascade<{ consts::TONE_BANDS }>,
    #[field(get)]
    parameters: [FxParamDescriptor; consts::TONE_BANDS],
}

impl Tone {
    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) -> Result<(), FilterError> {
        stereo_frame_count(input, &wet).ok_or(FilterError::Shape)?;
        let [left, right] = wet;
        for (plane, out) in input.into_iter().zip([&mut *left, &mut *right]) {
            out.copy_from_slice(plane);
        }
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
        self.bands.set(change.index, decibels(change.value))
    }

    pub(super) fn new(rate: NonZeroU32) -> Self {
        Self {
            bands: Cascade::new(bands(), rate),
            parameters: parameter_domains(),
        }
    }

    delegate::delegate! {
        to self.bands {
            fn reset(&mut self);
            #[call(is_at_rest)]
            fn tail_exhausted(&self) -> bool;
            fn retune(&mut self, rate: NonZeroU32);
        }
    }
}

crate::deck_effect::impl_deck_effect!(Tone);

fn bands() -> [EqBandConfig; consts::TONE_BANDS] {
    [
        (FilterKind::LowShelf, consts::TONE_LOW_HZ),
        (FilterKind::Peaking, consts::TONE_MID_HZ),
        (FilterKind::HighShelf, consts::TONE_HIGH_HZ),
    ]
    .map(|(kind, frequency)| {
        let band = EqBandConfig::builder().kind(kind);
        band.frequency(frequency).build()
    })
}

pub(super) fn parameter_domains() -> [FxParamDescriptor; consts::TONE_BANDS] {
    let range = amplitude(-consts::TONE_RANGE_DB)..=amplitude(consts::TONE_RANGE_DB);
    let log = Some(FxParamMapping::Log);
    let gain = FxParamDescriptor::checked(range, FxParamUnit::Ratio, log)
        .expect("invariant: the gain range is finite, positive and ordered");
    array::from_fn(|_| gain.clone())
}
