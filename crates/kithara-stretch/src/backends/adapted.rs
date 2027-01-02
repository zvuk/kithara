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

fn encode_slice<T: ElasticSample>(src: &[T], dst: &mut [f32]) {
    for (out, &sample) in dst[..src.len()].iter_mut().zip(src) {
        *out = sample.encode_f32();
    }
}

fn decode_slice<T: ElasticSample>(src: &[f32], dst: &mut [T]) -> Result<(), ElasticError> {
    for (out, &sample) in dst.iter_mut().zip(src) {
        *out = T::decode_f32(sample)?;
    }
    Ok(())
}

/// Adapts a single-precision (`f32`) [`ElasticEngine`] to a caller-selected [`ElasticSample`].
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

impl<E: ElasticEngine<f32>, T: ElasticSample> AdaptedElastic<E, T> {
    /// Prepares an adapted engine using `build_inner` after enforcing precision admission.
    /// # Errors
    /// Returns [`ElasticError::UnsupportedSampleFormat`] in exact mode for non-`f32` samples.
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
        let lat = capabilities.latency();
        let hist_samples = capabilities.samples(lat.first())?;
        let warm_frames = (lat
            .second()
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?
            * capabilities.rate_envelope().max_source_frames_per_output())
        .ceil()
        .to_usize()
        .ok_or(ElasticError::SampleCountOverflow)?;
        let src_samples =
            capabilities.samples(capabilities.max_source_frames().max(warm_frames))?;
        let out_samples =
            capabilities.samples(capabilities.max_output_frames().max(lat.second()))?;
        Ok(Self {
            capabilities,
            inner,
            source_scratch: prepare_scratch(&pools, src_samples)?,
            output_scratch: prepare_scratch(&pools, out_samples)?,
            history_scratch: prepare_scratch(&pools, hist_samples)?,
            lookahead_scratch: prepare_scratch(&pools, hist_samples)?,
            _sample: PhantomData,
        })
    }
}

impl<E: ElasticEngine<f32>, T: ElasticSample> ElasticEngine<T> for AdaptedElastic<E, T> {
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
        decode_slice(&self.output_scratch[..written], &mut output[..written])?;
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
        let (h, l, s, d) = (
            source_history.len(),
            source_lookahead.len(),
            source.len(),
            discarded_output.len(),
        );
        if s > self.source_scratch.len()
            || d > self.output_scratch.len()
            || h > self.history_scratch.len()
            || l > self.lookahead_scratch.len()
        {
            return Err(ElasticError::PoolCapacity);
        }
        encode_slice(source_history, &mut self.history_scratch);
        encode_slice(source_lookahead, &mut self.lookahead_scratch);
        encode_slice(source, &mut self.source_scratch);
        self.inner.prime(
            request,
            &self.history_scratch[..h],
            &self.lookahead_scratch[..l],
            &self.source_scratch[..s],
            &mut self.output_scratch[..d],
        )?;
        decode_slice(&self.output_scratch[..d], discarded_output)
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
        encode_slice(source, &mut self.source_scratch);
        self.inner.process(
            request,
            &self.source_scratch[..source.len()],
            &mut self.output_scratch[..output.len()],
        )?;
        decode_slice(&self.output_scratch[..output.len()], output)
    }

    fn reset(&mut self) -> Result<(), ElasticError> {
        self.inner.reset()
    }

    fn set_pitch(&mut self, scale: f64) -> Result<(), ElasticError> {
        self.inner.set_pitch(scale)
    }
}
