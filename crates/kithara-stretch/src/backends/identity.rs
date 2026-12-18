use kithara_bufpool::HasPool;

use crate::{
    BackendCapabilities, ElasticCapabilities, ElasticConfig, ElasticDrain, ElasticEngine,
    ElasticError, ElasticLatency, ElasticRequest,
};

/// Unity-rate sample copy without pitch or rate changes.
pub struct IdentityElastic {
    capabilities: ElasticCapabilities,
}

impl IdentityElastic {
    /// Reports the unity engine's capabilities for the configured shape.
    #[must_use]
    pub fn capabilities_for<S>(config: &ElasticConfig<S>) -> ElasticCapabilities {
        ElasticCapabilities::new(
            config.shape(),
            ElasticLatency::new(0, 0),
            BackendCapabilities::empty(),
        )
    }
}

impl ElasticEngine for IdentityElastic {
    fn capabilities(&self) -> ElasticCapabilities {
        self.capabilities
    }

    fn flush(&mut self, _output: &mut [f32]) -> Result<ElasticDrain, ElasticError> {
        Ok(ElasticDrain::new(0, true))
    }

    fn prepare<S>(config: ElasticConfig<S>) -> Result<Self, ElasticError>
    where
        S: HasPool<f32>,
    {
        Ok(Self {
            capabilities: Self::capabilities_for(&config),
        })
    }

    fn prime(
        &mut self,
        _request: ElasticRequest,
        _source_history: &[f32],
        _source_lookahead: &[f32],
        _source: &[f32],
        _discarded_output: &mut [f32],
    ) -> Result<(), ElasticError> {
        Err(ElasticError::EnginePreparation(
            "zero-latency identity does not require priming",
        ))
    }

    fn process(
        &mut self,
        request: ElasticRequest,
        source: &[f32],
        output: &mut [f32],
    ) -> Result<(), ElasticError> {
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
