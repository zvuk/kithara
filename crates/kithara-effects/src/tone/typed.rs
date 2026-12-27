use std::num::NonZeroU32;

use kithara_bufpool::PoolRegion;
use kithara_dsp::StatefulSample;

use super::{
    config::ToneConfig,
    effect::{bands, parameter_domains},
};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, FxSlotParam, TypedSlot,
    consts,
    deck_effect::stereo_frame_count,
    dsp::gain::decibels,
    eq::TypedCascade,
};

struct Tone<T: StatefulSample> {
    bands: TypedCascade<T, { consts::TONE_BANDS }>,
    parameters: [FxParamDescriptor; consts::TONE_BANDS],
}

impl<S, T> FxSlot<S, T::History> for TypedSlot<T, ToneConfig>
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
        Ok(Box::new(Tone::<T> {
            bands: TypedCascade::new(bands(), rate)?,
            parameters: parameter_domains(),
        }))
    }
}

impl<T> DeckEffect<T::History> for Tone<T>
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
        if self.bands.process(left, right).is_err() {
            self.reset();
            left.fill(T::ZERO);
            right.fill(T::ZERO);
        }
    }

    fn reset(&mut self) {
        self.bands.reset();
    }

    fn set(&mut self, change: FxParamChange) {
        let declared = self
            .parameters
            .get(change.index)
            .is_some_and(|domain| domain.contains(change.value));
        if declared {
            let _ = self.bands.set(change.index, decibels(change.value));
        }
    }

    fn tail_exhausted(&self) -> bool {
        self.bands.is_at_rest()
    }

    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        self.bands.retune(sample_rate);
    }
}
