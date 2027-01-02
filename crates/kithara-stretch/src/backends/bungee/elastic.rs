use kithara_bufpool::HasPool;
use num_traits::ToPrimitive;

use super::stream::StreamCore;
use crate::{
    ElasticBoundary, ElasticCapabilities, ElasticConfig, ElasticDrain, ElasticEngine, ElasticError,
    ElasticLatency, ElasticRequest, ElasticSample, SampleFormat, elastic::PitchScale,
};

/// Exact-span Bungee engine.
#[derive(derive_more::Debug)]
pub struct BungeeElastic {
    capabilities: ElasticCapabilities,
    #[debug(skip)]
    last_request: Option<ElasticRequest>,
    #[debug(skip)]
    tail_remaining: Option<usize>,
    #[debug(skip)]
    core: StreamCore,
    #[debug(skip)]
    tail_armed: bool,
    #[debug(skip)]
    pitch: f64,
    #[debug(skip)]
    rate_age_frames: usize,
}

impl BungeeElastic {
    /// Reports capabilities using the native `f32` engine's prepared geometry.
    ///
    /// # Errors
    /// Returns an error when the engine cannot prepare the configured shape.
    pub fn capabilities_for<S: HasPool<f32>>(
        config: &ElasticConfig<S>,
    ) -> Result<ElasticCapabilities, ElasticError> {
        Self::capabilities_for_sample::<f32, S>(config)
    }

    /// Reports capabilities for sample element `T`, enforcing precision admission before activation.
    ///
    /// # Errors
    /// Returns [`ElasticError::UnsupportedSampleFormat`] in exact mode for non-`f32` samples,
    /// or returns the native preparation error.
    pub fn capabilities_for_sample<T: ElasticSample, S: HasPool<f32>>(
        config: &ElasticConfig<S>,
    ) -> Result<ElasticCapabilities, ElasticError> {
        let boundary =
            ElasticBoundary::resolve(T::FORMAT, SampleFormat::F32, config.precision_policy())?;
        Self::prepare_from_config(config)
            .map(|engine| engine.capabilities().with_boundary(boundary))
    }

    /// Allocates and initializes a native `f32` Bungee engine.
    ///
    /// # Errors
    /// Returns [`ElasticError`] when native preparation or pool allocation fails.
    pub fn prepare<S>(config: &ElasticConfig<S>) -> Result<Self, ElasticError>
    where
        S: HasPool<f32>,
    {
        Self::prepare_from_config(config)
    }

    fn exact_tail_frames(&self, request: ElasticRequest) -> Result<usize, ElasticError> {
        let latency = self.capabilities.latency();
        let source = Self::frame_count(self.rendered_source_frames(request))?;
        let output = Self::frame_count(request.output_frames())?;
        let source_tail = Self::frame_count(latency.first())?
            .checked_mul(output)
            .map(|frames| frames.div_ceil(source))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let total = source_tail
            .checked_add(Self::frame_count(latency.second())?)
            .ok_or(ElasticError::SampleCountOverflow)?;
        usize::try_from(total).map_err(|_| ElasticError::SampleCountOverflow)
    }

    fn frame_count(frames: usize) -> Result<u128, ElasticError> {
        frames.to_u128().ok_or(ElasticError::SampleCountOverflow)
    }

    fn latency<S>(
        core: &mut StreamCore,
        config: &ElasticConfig<S>,
    ) -> Result<ElasticLatency, ElasticError>
    where
        S: HasPool<f32>,
    {
        let probe_frames = config
            .max_source_frames()
            .min(config.max_output_frames())
            .min(core.unit_hop_frames()?);
        let request = ElasticRequest::new(probe_frames, probe_frames)?;
        for _ in 0..StreamCore::PIPELINE_GRAINS {
            core.probe_silence(request)?;
        }
        let source_frames = core.source_latency_frames()?;
        let output_position = core
            .output_position()
            .ok_or(ElasticError::EnginePreparation(
                "Bungee latency probe produced no timed output",
            ))?;
        let total_latency = f64::from(core.source_end()) - output_position;
        let total_frames = total_latency
            .ceil()
            .to_usize()
            .ok_or(ElasticError::SampleCountOverflow)?;
        let output_frames = total_frames
            .checked_sub(source_frames)
            .filter(|frames| *frames > 0)
            .ok_or(ElasticError::EnginePreparation(
                "Bungee latency probe produced no output-side latency",
            ))?;
        core.set_source_latency_frames(source_frames)?;
        core.discard()?;
        Ok(ElasticLatency::new(source_frames, output_frames))
    }

    fn prepare_exact_tail(&mut self) -> Result<(), ElasticError> {
        if self.tail_remaining.is_some()
            || self.rate_age_frames != self.capabilities.latency().second()
        {
            return Ok(());
        }
        let request = self.last_request.ok_or(ElasticError::EnginePreparation(
            "Bungee exact tail has no source request",
        ))?;
        self.tail_remaining = Some(self.exact_tail_frames(request)?);
        Ok(())
    }

    fn prepare_from_config<S>(config: &ElasticConfig<S>) -> Result<Self, ElasticError>
    where
        S: HasPool<f32>,
    {
        let mut core = StreamCore::new(config, config.max_source_frames())?;
        let latency = Self::latency(&mut core, config)?;
        let maximum_warm_source = config.rate_envelope().max_source_frames_per_output()
            * latency
                .second()
                .to_f64()
                .ok_or(ElasticError::SampleCountOverflow)?;
        let maximum_warm_source = maximum_warm_source
            .ceil()
            .to_usize()
            .ok_or(ElasticError::SampleCountOverflow)?;
        let prime_context = latency
            .first()
            .checked_add(latency.first())
            .and_then(|frames| frames.checked_add(maximum_warm_source))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let retained = core.max_input_frames().max(prime_context);
        let input_capacity = config
            .max_source_frames()
            .checked_add(retained)
            .ok_or(ElasticError::SampleCountOverflow)?;
        core.prepare_input_capacity(input_capacity)?;
        let capabilities = ElasticCapabilities::new(
            config.shape(),
            latency,
            crate::BackendCapabilities::RATE.union(crate::BackendCapabilities::KEYLOCK),
        )
        .with_boundary(ElasticBoundary::fixed_native(SampleFormat::F32));
        Ok(Self {
            core,
            capabilities,
            last_request: None,
            pitch: 1.0,
            rate_age_frames: 0,
            tail_armed: false,
            tail_remaining: None,
        })
    }

    fn record_request(&mut self, request: ElasticRequest) -> Result<(), ElasticError> {
        let latency_frames = self.capabilities.latency().second();
        let same_rate = self.last_request.map(|previous| {
            Ok::<_, ElasticError>(
                Self::frame_count(self.rendered_source_frames(previous))?
                    * Self::frame_count(request.output_frames())?
                    == Self::frame_count(self.rendered_source_frames(request))?
                        * Self::frame_count(previous.output_frames())?,
            )
        });
        self.rate_age_frames = if same_rate.transpose()?.unwrap_or(false) {
            self.rate_age_frames
                .saturating_add(request.output_frames())
                .min(latency_frames)
        } else {
            request.output_frames().min(latency_frames)
        };
        self.last_request = Some(request);
        self.tail_remaining = None;
        Ok(())
    }

    fn rendered_source_frames(&self, request: ElasticRequest) -> usize {
        if self.core.anchor.is_some() {
            request.output_source_frames()
        } else {
            request.source_frames()
        }
    }

    const fn reset_rate(&mut self) {
        self.last_request = None;
        self.rate_age_frames = 0;
        self.tail_remaining = None;
    }
}

impl ElasticEngine for BungeeElastic {
    fn capabilities(&self) -> ElasticCapabilities {
        self.capabilities
    }

    fn flush(&mut self, output: &mut [f32]) -> Result<ElasticDrain, ElasticError> {
        if !self.tail_armed {
            return Ok(ElasticDrain::new(0, true));
        }
        self.prepare_exact_tail()?;
        let capacity = self.capabilities.output_capacity(output.len())?;
        let capacity = self
            .tail_remaining
            .map_or(capacity, |remaining| capacity.min(remaining));
        let mut chunk = self.core.terminal_tail(output, capacity)?;
        if let Some(remaining) = self.tail_remaining {
            let remaining =
                remaining
                    .checked_sub(chunk.frames())
                    .ok_or(ElasticError::EnginePreparation(
                        "Bungee terminal output exceeded its exact span",
                    ))?;
            if chunk.complete() && remaining > 0 {
                self.tail_armed = false;
                self.reset_rate();
                return Err(ElasticError::EnginePreparation(
                    "Bungee terminal output ended before its exact span",
                ));
            }
            if remaining == 0 {
                if !chunk.complete() {
                    self.core.discard()?;
                }
                chunk = ElasticDrain::new(chunk.frames(), true);
            } else {
                self.tail_remaining = Some(remaining);
            }
        }
        self.tail_armed = !chunk.complete();
        if chunk.complete() {
            self.reset_rate();
        }
        Ok(chunk)
    }

    fn prime(
        &mut self,
        request: ElasticRequest,
        source_history: &[f32],
        source_lookahead: &[f32],
        source: &[f32],
        discarded_output: &mut [f32],
    ) -> Result<(), ElasticError> {
        self.capabilities.validate_prime(
            request,
            source_history.len(),
            source_lookahead.len(),
            source.len(),
            discarded_output.len(),
        )?;
        self.tail_armed = false;
        self.reset_rate();
        self.core.prime(
            source_history,
            source_lookahead,
            request,
            source,
            self.pitch,
            discarded_output,
        )?;
        self.record_request(request)?;
        self.tail_armed = true;
        Ok(())
    }

    fn process(
        &mut self,
        request: ElasticRequest,
        source: &[f32],
        output: &mut [f32],
    ) -> Result<(), ElasticError> {
        self.capabilities
            .validate(request, source.len(), output.len())?;
        if self.core.anchor.is_none() && request.source_frames() != request.output_source_frames() {
            return Err(ElasticError::EnginePreparation(
                "distinct admitted and audible source spans require a primed Bungee engine",
            ));
        }
        self.core
            .render(Some(source), request, self.pitch, Some(output))?;
        self.record_request(request)?;
        self.tail_armed = true;
        Ok(())
    }

    fn reset(&mut self) -> Result<(), ElasticError> {
        self.core.discard()?;
        self.tail_armed = false;
        self.reset_rate();
        Ok(())
    }

    fn set_pitch(&mut self, scale: f64) -> Result<(), ElasticError> {
        self.pitch =
            f64::from(PitchScale::checked(scale).ok_or(ElasticError::InvalidPitch(scale))?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{BungeeConfig, ElasticBackendConfig, test_pools::pools};

    /// A probe of one grain hop measures the latency a probe of a whole
    /// quantum measures, at every rate, layout and grain size.
    #[kithara::test(timeout(Long))]
    #[case::rate_8000_channels_1_hop_smaller(8_000, 1, -1)]
    #[case::rate_8000_channels_1_hop_default(8_000, 1, 0)]
    #[case::rate_8000_channels_1_hop_larger(8_000, 1, 1)]
    #[case::rate_8000_channels_2_hop_smaller(8_000, 2, -1)]
    #[case::rate_8000_channels_2_hop_default(8_000, 2, 0)]
    #[case::rate_8000_channels_2_hop_larger(8_000, 2, 1)]
    #[case::rate_8000_channels_6_hop_smaller(8_000, 6, -1)]
    #[case::rate_8000_channels_6_hop_default(8_000, 6, 0)]
    #[case::rate_8000_channels_6_hop_larger(8_000, 6, 1)]
    #[case::rate_22050_channels_1_hop_smaller(22_050, 1, -1)]
    #[case::rate_22050_channels_1_hop_default(22_050, 1, 0)]
    #[case::rate_22050_channels_1_hop_larger(22_050, 1, 1)]
    #[case::rate_22050_channels_2_hop_smaller(22_050, 2, -1)]
    #[case::rate_22050_channels_2_hop_default(22_050, 2, 0)]
    #[case::rate_22050_channels_2_hop_larger(22_050, 2, 1)]
    #[case::rate_22050_channels_6_hop_smaller(22_050, 6, -1)]
    #[case::rate_22050_channels_6_hop_default(22_050, 6, 0)]
    #[case::rate_22050_channels_6_hop_larger(22_050, 6, 1)]
    #[case::rate_44100_channels_1_hop_smaller(44_100, 1, -1)]
    #[case::rate_44100_channels_1_hop_default(44_100, 1, 0)]
    #[case::rate_44100_channels_1_hop_larger(44_100, 1, 1)]
    #[case::rate_44100_channels_2_hop_smaller(44_100, 2, -1)]
    #[case::rate_44100_channels_2_hop_default(44_100, 2, 0)]
    #[case::rate_44100_channels_2_hop_larger(44_100, 2, 1)]
    #[case::rate_44100_channels_6_hop_smaller(44_100, 6, -1)]
    #[case::rate_44100_channels_6_hop_default(44_100, 6, 0)]
    #[case::rate_44100_channels_6_hop_larger(44_100, 6, 1)]
    #[case::rate_48000_channels_1_hop_smaller(48_000, 1, -1)]
    #[case::rate_48000_channels_1_hop_default(48_000, 1, 0)]
    #[case::rate_48000_channels_1_hop_larger(48_000, 1, 1)]
    #[case::rate_48000_channels_2_hop_smaller(48_000, 2, -1)]
    #[case::rate_48000_channels_2_hop_default(48_000, 2, 0)]
    #[case::rate_48000_channels_2_hop_larger(48_000, 2, 1)]
    #[case::rate_48000_channels_6_hop_smaller(48_000, 6, -1)]
    #[case::rate_48000_channels_6_hop_default(48_000, 6, 0)]
    #[case::rate_48000_channels_6_hop_larger(48_000, 6, 1)]
    #[case::rate_96000_channels_1_hop_smaller(96_000, 1, -1)]
    #[case::rate_96000_channels_1_hop_default(96_000, 1, 0)]
    #[case::rate_96000_channels_1_hop_larger(96_000, 1, 1)]
    #[case::rate_96000_channels_2_hop_smaller(96_000, 2, -1)]
    #[case::rate_96000_channels_2_hop_default(96_000, 2, 0)]
    #[case::rate_96000_channels_2_hop_larger(96_000, 2, 1)]
    #[case::rate_96000_channels_6_hop_smaller(96_000, 6, -1)]
    #[case::rate_96000_channels_6_hop_default(96_000, 6, 0)]
    #[case::rate_96000_channels_6_hop_larger(96_000, 6, 1)]
    #[case::rate_192000_channels_1_hop_smaller(192_000, 1, -1)]
    #[case::rate_192000_channels_1_hop_default(192_000, 1, 0)]
    #[case::rate_192000_channels_1_hop_larger(192_000, 1, 1)]
    #[case::rate_192000_channels_2_hop_smaller(192_000, 2, -1)]
    #[case::rate_192000_channels_2_hop_default(192_000, 2, 0)]
    #[case::rate_192000_channels_2_hop_larger(192_000, 2, 1)]
    #[case::rate_192000_channels_6_hop_smaller(192_000, 6, -1)]
    #[case::rate_192000_channels_6_hop_default(192_000, 6, 0)]
    #[case::rate_192000_channels_6_hop_larger(192_000, 6, 1)]
    fn a_one_hop_latency_probe_measures_the_whole_quantum_latency(
        #[case] rate: u32,
        #[case] channels: usize,
        #[case] adjust: i32,
    ) {
        const QUANTUM: usize = 8192;
        let config = || {
            ElasticConfig::builder()
                .backends(
                    ElasticBackendConfig::builder()
                        .bungee(
                            BungeeConfig::builder()
                                .log2_synthesis_hop_adjust(adjust)
                                .build(),
                        )
                        .build(),
                )
                .pools(pools())
                .sample_rate(rate)
                .channels(channels)
                .max_source_frames(QUANTUM)
                .max_output_frames(QUANTUM)
                .build()
                .expect("valid preparation")
        };
        let engine = BungeeElastic::prepare(&config()).expect("prepared Bungee");
        let config = config();
        let mut core = StreamCore::new(&config, QUANTUM).expect("probe core");
        let request = ElasticRequest::new(QUANTUM, QUANTUM).expect("whole quantum");
        for _ in 0..StreamCore::PIPELINE_GRAINS {
            core.probe_silence(request).expect("the probe renders");
        }
        let source = core.source_latency_frames().expect("source latency");
        let total = (f64::from(core.source_end()) - core.output_position().expect("timed output"))
            .ceil()
            .to_usize()
            .expect("total latency");
        assert_eq!(
            engine.capabilities().latency(),
            ElasticLatency::new(source, total - source),
            "rate {rate}, channels {channels}, hop adjust {adjust}"
        );
    }

    #[kithara::test]
    fn unprimed_bungee_rejects_distinct_audible_span_before_rendering() {
        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(64)
            .max_output_frames(64)
            .build()
            .expect("valid preparation");
        let mut engine = BungeeElastic::prepare(&config).expect("prepared Bungee");
        let request = ElasticRequest::new(32, 16)
            .expect("physical span")
            .with_output_source_frames(16)
            .expect("audible span");
        let mut output = [0.25; 32];
        let input_end = engine.core.source_end();
        assert_eq!(
            engine.process(request, &[0.5; 64], &mut output),
            Err(ElasticError::EnginePreparation(
                "distinct admitted and audible source spans require a primed Bungee engine",
            ))
        );
        assert_eq!(engine.core.source_end(), input_end);
        assert_eq!(output, [0.25; 32]);
        assert!(engine.last_request.is_none());
    }
}
