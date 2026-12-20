use std::num::NonZeroUsize;

use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
#[cfg(not(target_arch = "wasm32"))]
use kithara_platform::time::{Duration, ThreadTime, WallInstant};
use kithara_signal::{AudioSpec, SampleCount};
use kithara_stretch::{
    BackendCapabilities, ElasticCapabilities, ElasticConfig, ElasticEngine, ElasticError,
    StretchKind,
};
use num_traits::ToPrimitive;
use tracing::warn;

use super::{core::WarpRenderer, residency::SourceResidency};
use crate::{WarpControls, backend_capabilities, build_engine, build_varispeed_engine};

struct ResidencyBounds {
    history_frames: usize,
    replacement_frames: usize,
    resident_frames: usize,
}

#[derive(Default)]
pub(in crate::render) struct PreparedTarget {
    pub(in crate::render) projection: Option<super::projected::Projection>,
    pub(in crate::render) activation_scratch: Option<SampleBuffer>,
    pub(in crate::render) engine: Option<Box<dyn ElasticEngine>>,
    pub(in crate::render) pending_source: Option<SampleBuffer>,
    pub(in crate::render) residency: Option<SourceResidency>,
    pub(in crate::render) scratch: Option<SampleBuffer>,
}

impl<S> WarpRenderer<S>
where
    S: HasPool<f32>,
{
    fn accumulate_residency_bounds(
        bounds: &mut ResidencyBounds,
        capabilities: ElasticCapabilities,
        source_block_frames: NonZeroUsize,
    ) -> Result<(), ElasticError> {
        let latency = capabilities.latency();
        bounds.history_frames = bounds
            .history_frames
            .max(latency.first().saturating_mul(12));
        let source_tail = Self::latency_source_tail(capabilities);
        bounds.replacement_frames = bounds
            .replacement_frames
            .max(latency.second().saturating_add(source_tail));
        let warm = Self::latency_warm_source(capabilities);
        bounds.resident_frames = bounds.resident_frames.max(
            latency
                .first()
                .saturating_mul(2)
                .saturating_add(warm)
                .saturating_add(source_block_frames.get().saturating_mul(2)),
        );
        let source_frames = SourceResidency::required_frames(
            bounds.history_frames,
            latency,
            source_block_frames
                .get()
                .checked_mul(4)
                .ok_or(ElasticError::SampleCountOverflow)?,
        )?;
        bounds.resident_frames = bounds.resident_frames.max(source_frames);
        Ok(())
    }

    fn build_target_engine(
        kind: StretchKind,
        pitch_engine: bool,
        config: &crate::WarpConfig,
        spec: AudioSpec,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn ElasticEngine>, ElasticError> {
        let elastic = Self::config_for(kind, config, spec, pools)?;
        if pitch_engine || !kind.capabilities().contains(BackendCapabilities::RATE) {
            build_engine(elastic)
        } else {
            build_varispeed_engine(elastic)
        }
    }

    pub(in crate::render) fn config_for(
        backend: StretchKind,
        config: &crate::WarpConfig,
        spec: AudioSpec,
        pools: &PoolRegion<S>,
    ) -> Result<ElasticConfig<S>, ElasticError> {
        let build = |max_output_frames| {
            ElasticConfig::builder()
                .backend(backend)
                .backends(config.backends())
                .sample_rate(spec.sample_rate.get())
                .channels(usize::from(spec.channels().max(1)))
                .pools(pools.clone())
                .max_source_frames(config.source_block_frames().get())
                .max_output_frames(max_output_frames)
                .build()
        };
        let prepared = build(Self::MAX_OUTPUT_FRAMES)?;
        let Some(quantum) = config.render_quantum_frames().filter(|_| {
            !backend
                .capabilities()
                .contains(BackendCapabilities::KEYLOCK)
        }) else {
            return Ok(prepared);
        };
        let minimum = prepared
            .rate_envelope()
            .min_source_frames_per_output()
            .recip()
            .ceil()
            .to_usize()
            .ok_or(ElasticError::SampleCountOverflow)?;
        build(quantum.get().max(minimum).min(Self::MAX_OUTPUT_FRAMES))
    }

    fn latency_source_tail(capabilities: ElasticCapabilities) -> usize {
        (capabilities.latency().first().to_f64().unwrap_or(f64::MAX)
            / capabilities.rate_envelope().min_source_frames_per_output())
        .ceil()
        .to_usize()
        .unwrap_or(usize::MAX)
    }

    fn latency_warm_source(capabilities: ElasticCapabilities) -> usize {
        (capabilities.latency().second().to_f64().unwrap_or(f64::MAX)
            * capabilities.rate_envelope().max_source_frames_per_output())
        .ceil()
        .to_usize()
        .unwrap_or(usize::MAX)
    }

    pub(in crate::render) fn prepare_buffer(
        pools: &PoolRegion<S>,
        reusable: Option<SampleBuffer>,
        samples: usize,
    ) -> Result<SampleBuffer, ElasticError> {
        let mut buffer = reusable.unwrap_or_else(|| pools.get::<f32>());
        buffer.clear();
        buffer
            .try_reserve(samples)
            .map_err(|_| ElasticError::PoolCapacity)?;
        buffer.shrink_to(samples);
        Ok(buffer)
    }

    fn prepare_projection(
        kind: StretchKind,
        config: &crate::WarpConfig,
        spec: AudioSpec,
        pools: &PoolRegion<S>,
        projection_frames: usize,
    ) -> Result<super::projected::Projection, ElasticError> {
        let first = Self::config_for(kind, config, spec, pools).and_then(build_engine)?;
        let second = Self::config_for(kind, config, spec, pools).and_then(build_engine)?;
        let samples = projection_frames
            .max(config.source_block_frames().get())
            .checked_mul(usize::from(spec.channels().max(1)))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let mut first_buffer = Self::prepare_buffer(pools, None, samples)?;
        let mut second_buffer = Self::prepare_buffer(pools, None, samples)?;
        first_buffer
            .ensure_len(samples)
            .map_err(|_| ElasticError::PoolCapacity)?;
        first_buffer.clear();
        second_buffer
            .ensure_len(samples)
            .map_err(|_| ElasticError::PoolCapacity)?;
        second_buffer.clear();
        Ok(super::projected::Projection {
            engines: [first, second],
            buffers: [first_buffer, second_buffer],
            stages: 1,
            feed: None,
            audible: None,
            cached_span: None,
            offset: 0,
        })
    }

    fn prepare_residency_bounds(
        config: &crate::WarpConfig,
        spec: AudioSpec,
        pools: &PoolRegion<S>,
        engine_capabilities: ElasticCapabilities,
        reusable_residency: Option<&SourceResidency>,
        measure_capabilities: bool,
    ) -> Result<ResidencyBounds, ElasticError> {
        let (kind, pitch_engine) = Self::stretch_for(config.backend(), config.controls().pitch());
        let channels = usize::from(spec.channels().max(1));
        let source_block_frames = config.source_block_frames();
        let mut bounds = ResidencyBounds {
            history_frames: reusable_residency
                .map_or(0, |resident| resident.history_frames)
                .max(32),
            resident_frames: reusable_residency.map_or_else(
                || source_block_frames.get(),
                |resident| resident.samples.capacity() / channels,
            ),
            replacement_frames: reusable_residency
                .map_or(0, |resident| resident.replacement.capacity() / channels),
        };
        if measure_capabilities {
            Self::accumulate_residency_bounds(
                &mut bounds,
                engine_capabilities,
                source_block_frames,
            )?;
            if !pitch_engine && kind.capabilities().contains(BackendCapabilities::KEYLOCK) {
                let capabilities =
                    backend_capabilities(&Self::config_for(kind, config, spec, pools)?)?;
                Self::accumulate_residency_bounds(&mut bounds, capabilities, source_block_frames)?;
            }
        }
        let source_frames = SourceResidency::required_frames(
            bounds.history_frames,
            engine_capabilities.latency(),
            source_block_frames
                .get()
                .checked_mul(2)
                .ok_or(ElasticError::SampleCountOverflow)?,
        )?;
        bounds.resident_frames = bounds.resident_frames.max(source_frames);
        Ok(bounds)
    }

    pub(in crate::render) fn prepare_target(
        config: &crate::WarpConfig,
        spec: AudioSpec,
        pools: &PoolRegion<S>,
        reusable: PreparedTarget,
        measure_capabilities: bool,
    ) -> Result<PreparedTarget, ElasticError> {
        let (kind, pitch_engine) = Self::stretch_for(config.backend(), config.controls().pitch());
        let source_block_frames = config.source_block_frames();
        let PreparedTarget {
            projection: reusable_projection,
            residency: reusable_residency,
            activation_scratch: reusable_activation_scratch,
            engine: reusable_engine,
            pending_source: reusable_pending,
            scratch: reusable_scratch,
        } = reusable;
        drop(reusable_projection);
        drop(reusable_engine);
        let channels = usize::from(spec.channels().max(1));
        let engine = Self::build_target_engine(kind, pitch_engine, config, spec, pools)?;
        let bounds = Self::prepare_residency_bounds(
            config,
            spec,
            pools,
            engine.capabilities(),
            reusable_residency.as_ref(),
            measure_capabilities,
        )?;
        let projection_frames = Self::projection_window_frames(engine.capabilities())?;
        let pending_samples = SampleCount::new(
            source_block_frames
                .get()
                .max(projection_frames)
                .checked_mul(channels)
                .ok_or(ElasticError::SampleCountOverflow)?,
        );
        let pending = Self::prepare_buffer(pools, reusable_pending, pending_samples.get())?;
        let scratch_samples = Self::scratch_samples(
            engine.as_ref(),
            spec,
            config.render_quantum_frames(),
            source_block_frames,
        )?;
        let scratch = Self::prepare_buffer(pools, reusable_scratch, scratch_samples.get())?;
        let activation_samples = engine
            .capabilities()
            .latency()
            .second()
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let activation_scratch =
            Self::prepare_buffer(pools, reusable_activation_scratch, activation_samples)?;
        let residency = SourceResidency::prepare(
            pools,
            reusable_residency,
            bounds.history_frames,
            bounds.resident_frames,
            bounds.replacement_frames,
            channels,
        )?;
        let projection = pitch_engine
            .then(|| Self::prepare_projection(kind, config, spec, pools, projection_frames))
            .transpose()?;
        Ok(PreparedTarget {
            projection,
            activation_scratch: Some(activation_scratch),
            engine: Some(engine),
            pending_source: Some(pending),
            residency: Some(residency),
            scratch: Some(scratch),
        })
    }

    fn projection_window_frames(capabilities: ElasticCapabilities) -> Result<usize, ElasticError> {
        let latency = capabilities.latency();
        latency
            .first()
            .checked_mul(6)
            .and_then(|history| {
                latency
                    .second()
                    .checked_mul(3)
                    .and_then(|future| history.checked_add(future))
            })
            .ok_or(ElasticError::SampleCountOverflow)
    }

    fn scratch_samples(
        engine: &dyn ElasticEngine,
        spec: AudioSpec,
        render_quantum_frames: Option<NonZeroUsize>,
        source_block_frames: NonZeroUsize,
    ) -> Result<SampleCount, ElasticError> {
        let capabilities = engine.capabilities();
        let max_output_frames = capabilities.max_output_frames();
        let frames = if capabilities
            .functions()
            .contains(BackendCapabilities::KEYLOCK)
        {
            render_quantum_frames.map_or(max_output_frames, |quantum| {
                quantum
                    .get()
                    .max(capabilities.latency().second())
                    .max(source_block_frames.get())
                    .min(max_output_frames)
            })
        } else {
            max_output_frames
        };
        frames
            .checked_mul(usize::from(spec.channels().max(1)))
            .map(SampleCount::new)
            .ok_or(ElasticError::SampleCountOverflow)
    }

    fn service_scratch(&mut self) {
        if self.scratch.is_some() {
            drop(self.deferred_scratch.take());
            return;
        }
        let Some(engine) = self.engine.as_deref() else {
            drop(self.deferred_scratch.take());
            return;
        };
        let required = match Self::scratch_samples(
            engine,
            self.spec,
            self.render_quantum_frames,
            self.source_block_frames,
        ) {
            Ok(required) => required,
            Err(error) => {
                warn!(%error, "time-stretch output scratch sizing failed");
                drop(self.deferred_scratch.take());
                return;
            }
        };
        let mut scratch = match self.deferred_scratch.take() {
            Some(buffer) if buffer.capacity() >= required.get() => buffer,
            other => {
                let scratch = self.pools.get::<f32>();
                drop(other);
                scratch
            }
        };
        scratch.clear();
        if scratch.try_reserve(required.get()).is_err() {
            warn!("pool capacity exhausted while preparing time-stretch output scratch");
            return;
        }
        self.scratch = Some(scratch);
    }

    /// Service backend/spec changes and deferred destruction from the
    /// scheduler shell, never from the checked render core.
    pub(in crate::render) fn service_target(&mut self, spec: AudioSpec) {
        drop(self.deferred_trajectory.take());
        self.reprime_pending |= self.active && self.mapped_render && self.keylocked_unity();
        drop(self.retired_engine.take());
        if (self.transition_pending() || self.prepared_quantum.is_some()) && spec == self.spec {
            self.service_scratch();
            return;
        }
        let (kind, pitch_engine) = self.stretch_target();
        let entering_unity =
            self.holds_stream_at(spec) && self.unity_passthrough(self.rate.speed());
        if entering_unity {
            self.service_scratch();
            return;
        }
        let backend_changed =
            kind != self.current_kind || pitch_engine != self.current_pitch_engine;
        if backend_changed && self.holds_stream_at(spec) {
            self.backend_transition_pending = true;
            self.service_scratch();
            return;
        }
        if backend_changed || spec != self.spec || self.rebuild_pending {
            self.rebuild_target(spec, kind, pitch_engine);
            return;
        }

        self.service_scratch();
        self.apply_deferred_reset();
    }
}

impl<S> WarpRenderer<S>
where
    S: HasPool<f32>,
{
    fn apply_deferred_reset(&mut self) {
        if !self.reset_pending {
            return;
        }
        self.reset_pending = false;
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = engine.reset()
        {
            warn!(%error, "time-stretch deferred reset failed");
            self.engine = None;
            self.rebuild_pending = true;
        }
    }

    fn holds_stream_at(&self, spec: AudioSpec) -> bool {
        spec == self.spec && self.active
    }

    fn rebuild_target(&mut self, spec: AudioSpec, kind: StretchKind, pitch_engine: bool) {
        #[cfg(not(target_arch = "wasm32"))]
        let started = {
            let started = tracing::enabled!(target: "warp_target_cost", tracing::Level::DEBUG)
                .then(|| (WallInstant::now(), ThreadTime::try_now()));
            tracing::debug!(
                target: "warp_target_cost",
                phase = "begin",
                rate = spec.sample_rate.get(),
                backend = %kind,
                pitch_engine,
            );
            started
        };
        drop(self.deferred_scratch.take());
        if spec != self.spec || (self.rebuild_pending && self.engine.is_none()) {
            self.clear_render_state();
        }
        self.rebuild_pending = false;
        let mut reusable = PreparedTarget {
            projection: self.projection.take(),
            residency: self.residency.take(),
            activation_scratch: self.activation_scratch.take(),
            engine: self.engine.take(),
            pending_source: self.pending_source.take(),
            scratch: self.scratch.take(),
        };
        if spec != self.spec {
            reusable = PreparedTarget::default();
        }
        let config = crate::WarpConfig::builder()
            .backend(kind)
            .controls(WarpControls::builder().pitch(self.requested_pitch).build())
            .backends(self.backends)
            .source_block_frames(self.source_block_frames)
            .maybe_render_quantum_frames(self.render_quantum_frames)
            .build();
        let target = Self::prepare_target(&config, spec, &self.pools, reusable, spec != self.spec)
            .unwrap_or_else(|error| {
                warn!(%kind, %error, "time-stretch engine preparation failed");
                PreparedTarget::default()
            });
        self.residency = target.residency;
        self.projection = target.projection;
        self.activation_scratch = target.activation_scratch;
        self.engine = target.engine;
        self.pending_source = target.pending_source;
        self.scratch = target.scratch;
        self.current_kind = kind;
        self.current_pitch_engine = pitch_engine;
        self.applied_pitch = f64::NAN;
        self.spec = spec;
        self.reset_pending = false;
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((wall, cpu)) = started {
            let cpu = cpu.and_then(|start| start.try_elapsed());
            tracing::debug!(
                target: "warp_target_cost",
                phase = "end",
                rate = spec.sample_rate.get(),
                backend = %kind,
                pitch_engine,
                wall_us = wall.elapsed().as_micros(),
                cpu_us = cpu.as_ref().ok().map(Duration::as_micros),
                cpu_error = ?cpu.err(),
            );
        }
    }
}
