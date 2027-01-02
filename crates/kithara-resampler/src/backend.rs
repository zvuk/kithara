use std::any::TypeId;

use kithara_bufpool::{HasPool, PoolKey};
use kithara_sample::SampleRepr;

use crate::{
    BackendDither, DitherRoute, Resampler, ResamplerBuildError, ResamplerCapabilities,
    ResamplerSettings,
};

/// Backends can share one pool key or use separate history, position and output keys.
pub trait ResamplerBackend<T = f32, K: PoolKey = f32, P: PoolKey = K, O: PoolKey = K>:
    Clone + Send + Sync + 'static
{
    type Resampler: Resampler<T>;

    /// # Errors
    ///
    /// Returns [`ResamplerBuildError`] when the settings are invalid for this
    /// backend or backend construction fails.
    fn build<S>(
        &self,
        settings: &ResamplerSettings<S>,
    ) -> Result<Self::Resampler, ResamplerBuildError>
    where
        S: HasPool<K> + HasPool<P> + HasPool<O>;

    fn capabilities(&self) -> ResamplerCapabilities;

    fn name(&self) -> &'static str;

    /// Whether this binding accepts the representation without conversion.
    fn supports_format<R: SampleRepr>(&self) -> bool {
        TypeId::of::<R>() == TypeId::of::<f32>()
    }

    /// Whether this binding preserves native arithmetic precision for `R`.
    fn supports_precision<R: SampleRepr>(&self) -> bool {
        self.supports_format::<R>()
    }

    /// Internal dither state reported by this backend for `R`.
    fn dither_state<R: SampleRepr>(&self) -> BackendDither {
        BackendDither::Disabled
    }

    /// Reject a format, precision, or dither mismatch before any stream state exists.
    /// No conversion adapter or alternate backend is selected.
    ///
    /// # Errors
    ///
    /// Returns [`ResamplerBuildError`] when the backend cannot process `R`
    /// with native precision and no internal dither.
    fn validate_format<R: SampleRepr>(&self) -> Result<(), ResamplerBuildError> {
        self.validate_route::<R>(DitherRoute::Forbidden)
    }

    /// Check format, arithmetic precision, and route dither rules before creation.
    ///
    /// # Errors
    ///
    /// Returns [`ResamplerBuildError`] when the backend cannot process `R`
    /// with native precision under `dither`.
    fn validate_route<R: SampleRepr>(
        &self,
        dither: DitherRoute,
    ) -> Result<(), ResamplerBuildError> {
        if !self.supports_format::<R>() {
            return Err(ResamplerBuildError::UnsupportedFormat {
                backend: self.name(),
                domain: R::DOMAIN,
                bits: R::BIT_DEPTH,
            });
        }
        if !self.supports_precision::<R>() {
            return Err(ResamplerBuildError::UnqualifiedPrecision {
                backend: self.name(),
                domain: R::DOMAIN,
                bits: R::BIT_DEPTH,
            });
        }
        let state = self.dither_state::<R>();
        if !dither.allows_internal_dither() && state != BackendDither::Disabled {
            return Err(ResamplerBuildError::HiddenDither {
                backend: self.name(),
                domain: R::DOMAIN,
                bits: R::BIT_DEPTH,
                state,
            });
        }
        Ok(())
    }

    /// Check the prepared backend binding against the route dither contract.
    ///
    /// # Errors
    ///
    /// Returns [`ResamplerBuildError`] when the binding narrows precision or
    /// applies disallowed internal dither.
    fn validate_binding(&self, dither: DitherRoute) -> Result<(), ResamplerBuildError> {
        let _ = dither;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NoResamplerBackend;

pub struct NoResampler;

impl ResamplerBackend for NoResamplerBackend {
    type Resampler = NoResampler;

    fn build<S>(
        &self,
        _settings: &ResamplerSettings<S>,
    ) -> Result<Self::Resampler, ResamplerBuildError>
    where
        S: HasPool<f32>,
    {
        Err(ResamplerBuildError::BackendBuild {
            backend: self.name(),
            detail: "no resampler backend compiled".to_owned(),
        })
    }

    fn capabilities(&self) -> ResamplerCapabilities {
        ResamplerCapabilities::empty()
    }

    fn name(&self) -> &'static str {
        "none"
    }

    fn supports_format<R: SampleRepr>(&self) -> bool {
        false
    }

    fn supports_precision<R: SampleRepr>(&self) -> bool {
        false
    }

    fn validate_binding(&self, dither: DitherRoute) -> Result<(), ResamplerBuildError> {
        self.validate_route::<f32>(dither)
    }
}

impl Resampler for NoResampler {
    fn capabilities(&self) -> ResamplerCapabilities {
        ResamplerCapabilities::empty()
    }

    fn channels(&self) -> std::num::NonZeroUsize {
        std::num::NonZeroUsize::MIN
    }

    fn input_frames_max(&self) -> usize {
        0
    }

    fn input_frames_next(&self) -> usize {
        0
    }

    fn mode(&self) -> crate::ResamplerMode {
        crate::ResamplerMode::FixedRatio {
            source_sample_rate: std::num::NonZeroU32::MIN,
            target_sample_rate: std::num::NonZeroU32::MIN,
        }
    }

    fn output_frames_for_input(&self, _input_frames: usize) -> usize {
        0
    }

    fn output_frames_max(&self) -> usize {
        0
    }

    fn output_frames_next(&self) -> usize {
        0
    }

    fn process_into_buffer(
        &mut self,
        _input: &[&[f32]],
        _output: &mut [&mut [f32]],
    ) -> Result<crate::ResamplerProcess, crate::ResamplerError> {
        Err(crate::ResamplerError::Backend {
            op: "process",
            detail: "no resampler backend compiled".to_owned(),
        })
    }

    fn reset(&mut self) {}
}
