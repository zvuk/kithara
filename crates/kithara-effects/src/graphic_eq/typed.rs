use std::num::NonZeroU32;

use kithara_bufpool::PoolRegion;
use kithara_dsp::StatefulSample;

use super::{
    config::GraphicEqConfig,
    effect::{bands, parameter_domains},
};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, FxSlotParam, TypedSlot,
    consts,
    deck_effect::stereo_frame_count,
    dsp::gain::amplitude,
    eq::{Glide, TypedCascade},
};

struct GraphicEq<T: StatefulSample> {
    bands: TypedCascade<T, { consts::GRAPHIC_EQ_BANDS }>,
    preamp: Glide,
    parameters: [FxParamDescriptor; consts::GRAPHIC_EQ_BANDS + 1],
}

impl<S, T> FxSlot<S, T::History> for TypedSlot<T, GraphicEqConfig>
where
    T: StatefulSample + Send + Sync,
    T::Storage: Send,
    T::DefaultPolicy: Send,
    T::History: Send + num_traits::ToPrimitive,
{
    fn parameters(&self) -> Vec<FxSlotParam> {
        FxSlot::<S>::parameters(&self.config)
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<T::History>>, FxPrepareError> {
        let range = consts::GRAPHIC_EQ_RANGE_DB;
        let span = amplitude(range) - amplitude(-range);
        Ok(Box::new(GraphicEq::<T> {
            bands: TypedCascade::new(bands(), rate)?,
            preamp: Glide::new(1.0, span, rate),
            parameters: parameter_domains(),
        }))
    }
}

impl<T> DeckEffect<T::History> for GraphicEq<T>
where
    T: StatefulSample + Send + Sync,
    T::Storage: Send,
    T::DefaultPolicy: Send,
    T::History: Send + num_traits::ToPrimitive,
{
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        if stereo_frame_count(input, &wet).is_none() {
            for plane in wet {
                plane.fill(T::ZERO);
            }
            return;
        }
        let [left, right] = wet;
        for (plane, out) in input.into_iter().zip([&mut *left, &mut *right]) {
            out.copy_from_slice(plane);
        }
        if amplify::<T>(&mut self.preamp, left, right).is_err()
            || self.bands.process(left, right).is_err()
        {
            self.reset();
            left.fill(T::ZERO);
            right.fill(T::ZERO);
        }
    }

    fn reset(&mut self) {
        self.preamp.reset_to_target();
        self.bands.reset();
    }

    fn set(&mut self, change: FxParamChange) {
        let declared = self
            .parameters
            .get(change.index)
            .is_some_and(|domain| domain.contains(change.value));
        if !declared {
            return;
        }
        if let Some(band) = change.index.checked_sub(1) {
            let _ = self.bands.set(band, change.value);
            return;
        }
        self.preamp.set_value(amplitude(change.value));
    }

    fn tail_exhausted(&self) -> bool {
        self.preamp.has_settled() && self.bands.is_at_rest()
    }

    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        self.preamp.update_sample_rate(sample_rate);
        self.bands.retune(sample_rate);
    }
}

fn amplify<T: StatefulSample>(
    preamp: &mut Glide,
    left: &mut [T::History],
    right: &mut [T::History],
) -> Result<(), kithara_dsp::filter::StatefulError> {
    if preamp.has_settled() {
        let gain = preamp.current_value();
        if gain == 1.0 {
            return Ok(());
        }
        let gain = T::coefficient(gain)?;
        for sample in left.iter_mut().chain(right.iter_mut()) {
            *sample = T::weighted(&[*sample], &[gain])?;
        }
        return Ok(());
    }
    for (left, right) in left.iter_mut().zip(right.iter_mut()) {
        let gain = T::coefficient(preamp.next_smoothed())?;
        *left = T::weighted(&[*left], &[gain])?;
        *right = T::weighted(&[*right], &[gain])?;
    }
    Ok(())
}
