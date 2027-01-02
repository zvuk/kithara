use std::marker::PhantomData;

use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use num_traits::ToPrimitive;

use crate::{
    ElasticBoundary, ElasticCapabilities, ElasticConfig, ElasticDrain, ElasticEngine, ElasticError,
    ElasticRequest, ElasticSample, SampleFormat,
};

fn prepare_scratch<S: HasPool<f32>>(
    pools: &PoolRegion<S>,
    samples: usize,
) -> Result<SampleBuffer, ElasticError> {
    let mut buffer = pools.get::<f32>();
    buffer
        .ensure_len(samples)
        .map_err(|_| ElasticError::PoolCapacity)?;
    buffer.shrink_to_fit();
    Ok(buffer)
}

/// Adapts a single-precision (`f32`) [`ElasticEngine`] to a caller-selected [`ElasticSample`].
///
/// Exact mode rejects non-`f32` requests before constructing the inner engine.
/// Adapted mode prepares reusable ingress and egress conversion scratch once and
/// preserves the inner engine's latency, seek, and terminal drain accounting.
#[derive(derive_more::Debug)]
#[non_exhaustive]
pub struct AdaptedElastic<E, T> {
    capabilities: ElasticCapabilities,
    #[debug(skip)]
    inner: E,
    #[debug(skip)]
    source_scratch: SampleBuffer,
    #[debug(skip)]
    output_scratch: SampleBuffer,
    #[debug(skip)]
    history_scratch: SampleBuffer,
    #[debug(skip)]
    lookahead_scratch: SampleBuffer,
    #[debug(skip)]
    _sample: PhantomData<fn() -> T>,
}

impl<E, T> AdaptedElastic<E, T>
where
    E: ElasticEngine<f32>,
    T: ElasticSample,
{
    /// Prepares an adapted engine using `build_inner` after enforcing precision admission.
    ///
    /// # Errors
    /// Returns [`ElasticError::UnsupportedSampleFormat`] in exact mode when `T` is not `f32`,
    /// or returns the inner preparation or pool allocation error.
    pub fn prepare_with<S, F>(
        config: ElasticConfig<S>,
        build_inner: F,
    ) -> Result<Self, ElasticError>
    where
        S: HasPool<f32>,
        F: FnOnce(ElasticConfig<S>) -> Result<E, ElasticError>,
    {
        let boundary =
            ElasticBoundary::resolve(T::FORMAT, SampleFormat::F32, config.precision_policy())?;
        let pools = config.pools().clone();
        let inner = build_inner(config)?;
        let capabilities = inner.capabilities().with_boundary(boundary);
        let latency = capabilities.latency();
        let history_samples = capabilities.samples(latency.first())?;
        let warm_source_frames = (latency
            .second()
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?
            * capabilities.rate_envelope().max_source_frames_per_output())
        .ceil()
        .to_usize()
        .ok_or(ElasticError::SampleCountOverflow)?;
        let source_samples =
            capabilities.samples(capabilities.max_source_frames().max(warm_source_frames))?;
        let output_samples =
            capabilities.samples(capabilities.max_output_frames().max(latency.second()))?;
        let source_scratch = prepare_scratch(&pools, source_samples)?;
        let output_scratch = prepare_scratch(&pools, output_samples)?;
        let history_scratch = prepare_scratch(&pools, history_samples)?;
        let lookahead_scratch = prepare_scratch(&pools, history_samples)?;
        Ok(Self {
            capabilities,
            inner,
            source_scratch,
            output_scratch,
            history_scratch,
            lookahead_scratch,
            _sample: PhantomData,
        })
    }
}

impl<E, T> ElasticEngine<T> for AdaptedElastic<E, T>
where
    E: ElasticEngine<f32>,
    T: ElasticSample,
{
    fn capabilities(&self) -> ElasticCapabilities {
        self.capabilities
    }

    fn flush(&mut self, output: &mut [T]) -> Result<ElasticDrain, ElasticError> {
        let channels = self.capabilities.channels();
        let scratch_len = self.output_scratch.len();
        let drain_len = if output.len() <= scratch_len {
            output.len()
        } else if output.len().is_multiple_of(channels) {
            (scratch_len / channels) * channels
        } else {
            scratch_len.min(channels.saturating_sub(1))
        };
        let drain = self.inner.flush(&mut self.output_scratch[..drain_len])?;
        let written = self.capabilities.samples(drain.frames())?;
        if written > output.len() {
            return Err(ElasticError::EngineOutputFrameCount {
                actual: drain.frames(),
                expected: output.len() / channels,
            });
        }
        for (dst, &src) in output[..written]
            .iter_mut()
            .zip(&self.output_scratch[..written])
        {
            *dst = T::decode_f32(src)?;
        }
        Ok(drain)
    }

    fn prime(
        &mut self,
        request: ElasticRequest,
        source_history: &[T],
        source_lookahead: &[T],
        source: &[T],
        discarded_output: &mut [T],
    ) -> Result<(), ElasticError> {
        self.capabilities.validate_prime(
            request,
            source_history.len(),
            source_lookahead.len(),
            source.len(),
            discarded_output.len(),
        )?;
        if source.len() > self.source_scratch.len()
            || discarded_output.len() > self.output_scratch.len()
            || source_history.len() > self.history_scratch.len()
            || source_lookahead.len() > self.lookahead_scratch.len()
        {
            return Err(ElasticError::PoolCapacity);
        }
        for (dst, &src) in self.history_scratch[..source_history.len()]
            .iter_mut()
            .zip(source_history)
        {
            *dst = src.encode_f32();
        }
        for (dst, &src) in self.lookahead_scratch[..source_lookahead.len()]
            .iter_mut()
            .zip(source_lookahead)
        {
            *dst = src.encode_f32();
        }
        for (dst, &src) in self.source_scratch[..source.len()].iter_mut().zip(source) {
            *dst = src.encode_f32();
        }
        self.inner.prime(
            request,
            &self.history_scratch[..source_history.len()],
            &self.lookahead_scratch[..source_lookahead.len()],
            &self.source_scratch[..source.len()],
            &mut self.output_scratch[..discarded_output.len()],
        )?;
        for (dst, &src) in discarded_output
            .iter_mut()
            .zip(&self.output_scratch[..discarded_output.len()])
        {
            *dst = T::decode_f32(src)?;
        }
        Ok(())
    }

    fn process(
        &mut self,
        request: ElasticRequest,
        source: &[T],
        output: &mut [T],
    ) -> Result<(), ElasticError> {
        self.capabilities
            .validate(request, source.len(), output.len())?;
        if source.len() > self.source_scratch.len() || output.len() > self.output_scratch.len() {
            return Err(ElasticError::PoolCapacity);
        }
        for (dst, &src) in self.source_scratch[..source.len()].iter_mut().zip(source) {
            *dst = src.encode_f32();
        }
        self.inner.process(
            request,
            &self.source_scratch[..source.len()],
            &mut self.output_scratch[..output.len()],
        )?;
        for (dst, &src) in output.iter_mut().zip(&self.output_scratch[..output.len()]) {
            *dst = T::decode_f32(src)?;
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<(), ElasticError> {
        self.inner.reset()
    }

    fn set_pitch(&mut self, scale: f64) -> Result<(), ElasticError> {
        self.inner.set_pitch(scale)
    }
}
