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
    let mut buf = pools.get::<f32>();
    buf.ensure_len(samples)
        .map_err(|_| ElasticError::PoolCapacity)?;
    buf.shrink_to_fit();
    Ok(buf)
}

fn encode<T: ElasticSample>(src: &[T], dst: &mut [f32]) {
    for (out, &s) in dst[..src.len()].iter_mut().zip(src) {
        *out = s.encode_f32();
    }
}

fn decode<T: ElasticSample>(src: &[f32], dst: &mut [T]) -> Result<(), ElasticError> {
    for (out, &s) in dst.iter_mut().zip(src) {
        *out = T::decode_f32(s)?;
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
    prime_scratch: SampleBuffer,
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
        let prime_frames = lat
            .first()
            .checked_add(lat.first())
            .ok_or(ElasticError::SampleCountOverflow)?;
        let prime_samples = capabilities.samples(prime_frames)?;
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
            prime_scratch: prepare_scratch(&pools, prime_samples)?,
            _sample: PhantomData,
        })
    }
}

impl<E: ElasticEngine<f32>, T: ElasticSample> ElasticEngine<T> for AdaptedElastic<E, T> {
    fn capabilities(&self) -> ElasticCapabilities {
        self.capabilities
    }

    fn flush(&mut self, output: &mut [T]) -> Result<ElasticDrain, ElasticError> {
        let ch = self.capabilities.channels();
        let slen = self.output_scratch.len();
        let drain_len = if output.len() <= slen {
            output.len()
        } else if output.len().is_multiple_of(ch) {
            (slen / ch) * ch
        } else {
            slen.min(ch.saturating_sub(1))
        };
        let drain = self.inner.flush(&mut self.output_scratch[..drain_len])?;
        let written = self.capabilities.samples(drain.frames())?;
        if written > output.len() {
            return Err(ElasticError::EngineOutputFrameCount {
                actual: drain.frames(),
                expected: output.len() / ch,
            });
        }
        decode(&self.output_scratch[..written], &mut output[..written])?;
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
        let (h, l, s, d) = (
            source_history.len(),
            source_lookahead.len(),
            source.len(),
            discarded_output.len(),
        );
        self.capabilities.validate_prime(request, h, l, s, d)?;
        let total = h.checked_add(l).ok_or(ElasticError::SampleCountOverflow)?;
        if s > self.source_scratch.len()
            || d > self.output_scratch.len()
            || total > self.prime_scratch.len()
        {
            return Err(ElasticError::PoolCapacity);
        }
        encode(source_history, &mut self.prime_scratch[..h]);
        encode(source_lookahead, &mut self.prime_scratch[h..total]);
        encode(source, &mut self.source_scratch);
        self.inner.prime(
            request,
            &self.prime_scratch[..h],
            &self.prime_scratch[h..total],
            &self.source_scratch[..s],
            &mut self.output_scratch[..d],
        )?;
        decode(&self.output_scratch[..d], discarded_output)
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
        encode(source, &mut self.source_scratch);
        self.inner.process(
            request,
            &self.source_scratch[..source.len()],
            &mut self.output_scratch[..output.len()],
        )?;
        decode(&self.output_scratch[..output.len()], output)
    }

    fn reset(&mut self) -> Result<(), ElasticError> {
        self.inner.reset()
    }

    fn set_pitch(&mut self, scale: f64) -> Result<(), ElasticError> {
        self.inner.set_pitch(scale)
    }
}
