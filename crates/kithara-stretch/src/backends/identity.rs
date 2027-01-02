use crate::{
    BackendCapabilities, ElasticBoundary, ElasticCapabilities, ElasticConfig, ElasticDrain,
    ElasticEngine, ElasticError, ElasticLatency, ElasticRequest, ElasticSample,
};

/// Unity-rate sample copy without pitch or rate changes.
pub struct IdentityElastic {
    capabilities: ElasticCapabilities,
}

impl IdentityElastic {
    /// Reports the unity engine's `f32` capabilities for the configured shape.
    #[must_use]
    pub fn capabilities_for<S>(config: &ElasticConfig<S>) -> ElasticCapabilities {
        Self::capabilities_for_sample::<f32, S>(config)
    }

    /// Reports the unity engine's capabilities for sample element `T`.
    #[must_use]
    pub fn capabilities_for_sample<T: ElasticSample, S>(
        config: &ElasticConfig<S>,
    ) -> ElasticCapabilities {
        ElasticCapabilities::new(
            config.shape(),
            ElasticLatency::new(0, 0),
            BackendCapabilities::empty(),
        )
        .with_boundary(ElasticBoundary::native(T::FORMAT))
    }

    /// Prepares a unity engine for `f32` samples.
    ///
    /// # Errors
    /// Returns [`ElasticError`] if preparation fails.
    pub fn prepare<S>(config: &ElasticConfig<S>) -> Result<Self, ElasticError> {
        Self::prepare_for::<f32, S>(config)
    }

    /// Prepares a unity engine for sample element `T`.
    ///
    /// # Errors
    /// Returns [`ElasticError`] if preparation fails.
    pub fn prepare_for<T: ElasticSample, S>(
        config: &ElasticConfig<S>,
    ) -> Result<Self, ElasticError> {
        Ok(Self {
            capabilities: Self::capabilities_for_sample::<T, S>(config),
        })
    }
}

impl<T: ElasticSample> ElasticEngine<T> for IdentityElastic {
    fn capabilities(&self) -> ElasticCapabilities {
        self.capabilities
    }

    fn flush(&mut self, _output: &mut [T]) -> Result<ElasticDrain, ElasticError> {
        Ok(ElasticDrain::new(0, true))
    }

    fn prime(
        &mut self,
        _request: ElasticRequest,
        _source_history: &[T],
        _source_lookahead: &[T],
        _source: &[T],
        _discarded_output: &mut [T],
    ) -> Result<(), ElasticError> {
        Err(ElasticError::EnginePreparation(
            "zero-latency identity does not require priming",
        ))
    }

    fn process(
        &mut self,
        request: ElasticRequest,
        source: &[T],
        output: &mut [T],
    ) -> Result<(), ElasticError> {
        if self.capabilities.boundary().requested() != T::FORMAT {
            return Err(ElasticError::UnsupportedSampleFormat {
                requested: T::FORMAT,
                native: self.capabilities.boundary().requested(),
            });
        }
        self.capabilities
            .validate(request, source.len(), output.len())?;
        output.copy_from_slice(source);
        Ok(())
    }

    fn reset(&mut self) -> Result<(), ElasticError> {
        Ok(())
    }

    fn set_pitch(&mut self, scale: f64) -> Result<(), ElasticError> {
        if scale == 1.0 {
            Ok(())
        } else {
            Err(ElasticError::InvalidPitch(scale))
        }
    }
}
