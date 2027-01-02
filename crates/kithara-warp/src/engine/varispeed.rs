use std::{
    num::{NonZeroU32, NonZeroUsize},
    ops::{Deref, DerefMut},
};

use kithara_bufpool::{HasPool, PoolKey};
use kithara_resampler::{
    Resampler, ResamplerBackend, ResamplerMode, ResamplerOptions, ResamplerSettings,
    glide::{GlideBackend, GlideResampler, GlideSample},
};
use kithara_stretch::{
    BackendCapabilities, ElasticBoundary, ElasticCapabilities, ElasticConfig, ElasticDrain,
    ElasticEngine, ElasticError, ElasticLatency, ElasticRequest, ElasticSample,
};
use smallvec::SmallVec;

struct BoundedPlane<B> {
    buffer: B,
    len: usize,
}

impl<B> BoundedPlane<B> {
    const fn new(buffer: B) -> Self {
        Self { buffer, len: 0 }
    }
}

impl<T, B: Deref<Target = [T]>> Deref for BoundedPlane<B> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.buffer[..self.len]
    }
}

impl<T, B: DerefMut<Target = [T]>> DerefMut for BoundedPlane<B> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.buffer[..self.len]
    }
}

type PlaneSet<T> = SmallVec<[BoundedPlane<<<T as GlideSample>::Output as PoolKey>::Buffer>; 8]>;

pub(crate) struct VarispeedElastic<T: GlideSample + ElasticSample = f32> {
    capabilities: ElasticCapabilities,
    resampler: GlideResampler<T>,
    input: PlaneSet<T>,
    output: PlaneSet<T>,
}

impl<T: GlideSample + ElasticSample> VarispeedElastic<T> {
    pub(crate) fn capabilities_for<S>(
        config: &ElasticConfig<S>,
    ) -> Result<ElasticCapabilities, ElasticError> {
        NonZeroUsize::new(config.channels()).ok_or(ElasticError::InvalidChannelCount)?;
        NonZeroU32::new(config.sample_rate()).ok_or(ElasticError::InvalidSampleRate)?;
        Ok(ElasticCapabilities::from_config(
            config,
            ElasticLatency::new(0, 0),
            BackendCapabilities::RATE,
        )
        .with_boundary(ElasticBoundary::native(T::FORMAT)))
    }

    pub(crate) fn prepare<S>(config: &ElasticConfig<S>) -> Result<Self, ElasticError>
    where
        S: HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
    {
        let channels =
            NonZeroUsize::new(config.channels()).ok_or(ElasticError::InvalidChannelCount)?;
        let sample_rate =
            NonZeroU32::new(config.sample_rate()).ok_or(ElasticError::InvalidSampleRate)?;
        let envelope = config.rate_envelope();
        let ratio_limit = envelope
            .max_source_frames_per_output()
            .max(envelope.min_source_frames_per_output().recip());
        let options = ResamplerOptions::builder()
            .chunk_size(config.max_source_frames())
            .max_ratio_adjustment(ratio_limit)
            .build();
        let settings = ResamplerSettings::builder()
            .channels(channels)
            .pools(config.pools().clone())
            .mode(ResamplerMode::VariableRatio {
                sample_rate,
                initial_ratio: 1.0,
                glide: None,
            })
            .options(options)
            .build();
        let resampler = GlideBackend::new()
            .for_sample::<T>()
            .build(&settings)
            .map_err(|_| ElasticError::EnginePreparation("Glide varispeed preparation failed"))?;
        let mut input = SmallVec::with_capacity(channels.get());
        let mut output = SmallVec::with_capacity(channels.get());
        for _ in 0..channels.get() {
            let source = T::output_buffer(config.pools(), config.max_source_frames())
                .map_err(|_| ElasticError::PoolCapacity)?;
            input.push(BoundedPlane::new(source));
            let target = T::output_buffer(config.pools(), config.max_output_frames())
                .map_err(|_| ElasticError::PoolCapacity)?;
            output.push(BoundedPlane::new(target));
        }
        let capabilities = Self::capabilities_for(config)?;
        Ok(Self {
            capabilities,
            resampler,
            input,
            output,
        })
    }
}

impl<T: GlideSample + ElasticSample> ElasticEngine<T> for VarispeedElastic<T> {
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
            "zero-latency varispeed does not require priming",
        ))
    }

    fn process(
        &mut self,
        request: ElasticRequest,
        source: &[T],
        output: &mut [T],
    ) -> Result<(), ElasticError> {
        self.capabilities
            .validate(request, source.len(), output.len())?;
        let channels = self.input.len();
        let source_frames = request.source_frames();
        let output_frames = request.output_frames();
        for (channel, plane) in self.input.iter_mut().enumerate() {
            plane.len = source_frames;
            for (sample, source) in plane
                .iter_mut()
                .zip(source.iter().skip(channel).step_by(channels))
            {
                *sample = *source;
            }
        }
        for plane in &mut self.output {
            plane.len = output_frames;
        }
        self.resampler
            .process_exact_span(&self.input, &mut self.output)
            .map_err(|_| ElasticError::EnginePreparation("Glide varispeed render failed"))?;
        for (channel, plane) in self.output.iter().enumerate() {
            for (target, sample) in output
                .iter_mut()
                .skip(channel)
                .step_by(channels)
                .zip(plane.iter())
            {
                *target = *sample;
            }
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<(), ElasticError> {
        self.resampler.reset();
        Ok(())
    }

    fn set_pitch(&mut self, scale: f64) -> Result<(), ElasticError> {
        if self.capabilities.rate_envelope().contains_rate(scale) {
            Ok(())
        } else {
            Err(ElasticError::InvalidPitch(scale))
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::{bufpool::pools, kithara};

    use super::*;

    #[kithara::test]
    async fn wide_varispeed_reuses_prepared_storage_when_the_ratio_changes() {
        const CHANNELS: usize = 9;
        const FRAMES: usize = 64;

        #[kithara::allow_block]
        fn prepare() -> VarispeedElastic {
            let config = ElasticConfig::builder()
                .backend(crate::StretchKind::default())
                .pools(pools())
                .sample_rate(48_000)
                .channels(CHANNELS)
                .max_source_frames(FRAMES)
                .max_output_frames(FRAMES)
                .build()
                .expect("valid wide-channel preparation");
            VarispeedElastic::prepare(&config).expect("prepared varispeed")
        }

        #[kithara::no_block(budget_ms = 1_000)]
        async fn process(
            engine: &mut VarispeedElastic,
            request: ElasticRequest,
            source: &[f32],
            output: &mut [f32],
        ) -> Result<(), ElasticError> {
            engine.process(request, source, output)
        }

        #[kithara::allow_block]
        fn release(engine: VarispeedElastic) {
            drop(engine);
        }
        let mut engine = prepare();
        assert_eq!(engine.capabilities().functions(), BackendCapabilities::RATE);
        let mut source = [0.0; CHANNELS * FRAMES];
        for (index, sample) in source.iter_mut().enumerate() {
            *sample = f32::from(u8::try_from(index % CHANNELS).expect("channel fits u8")) / 16.0;
        }
        let mut output = [0.0; CHANNELS * FRAMES];
        for (input_frames, output_frames) in [(64, 64), (32, 16), (64, 16), (32, 64), (64, 64)] {
            let request =
                ElasticRequest::new(input_frames, output_frames).expect("non-empty request");
            process(
                &mut engine,
                request,
                &source[..input_frames * CHANNELS],
                &mut output[..output_frames * CHANNELS],
            )
            .await
            .expect("prepared span renders without allocation");
            let rendered = &output[..output_frames * CHANNELS];
            assert!(rendered.iter().all(|sample| sample.is_finite()));
            if input_frames == output_frames {
                assert_eq!(rendered, &source[..input_frames * CHANNELS]);
            }
        }
        release(engine);
    }
}
