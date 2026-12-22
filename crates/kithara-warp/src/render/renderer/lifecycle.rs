use std::{mem, num::NonZeroUsize, ops::ControlFlow};

use kithara_bufpool::{HasPool, SampleBuffer};
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, FrameCount, SampleCount, SourceSpan};
use kithara_stretch::ElasticError;
use kithara_test_macros as kithara;
use tracing::warn;

use super::{
    super::trajectory::Fraction,
    core::{CarriedPhase, PreparedQuantum, WarpRenderer},
};

fn copy_cached_tail(
    mapped_render: bool,
    projection: Option<&mut super::projected::Projection>,
    scratch: &mut [f32],
    mut start: usize,
    sample_limit: usize,
) -> usize {
    if mapped_render
        && let Some(projection) = projection
        && projection.has_cached_output()
    {
        let cached = (projection.buffers[0].len() - projection.offset).min(sample_limit - start);
        scratch[start..start + cached]
            .copy_from_slice(&projection.buffers[0][projection.offset..projection.offset + cached]);
        projection.offset += cached;
        if projection.feed.is_none() && projection.offset == projection.buffers[0].len() {
            projection.buffers[0].clear();
            projection.offset = 0;
        }
        start += cached;
    }
    start
}

fn finish_tail_drain(
    scratch: &mut SampleBuffer,
    start: usize,
    sample_limit: usize,
    channels: usize,
    drain: kithara_stretch::ElasticDrain,
) -> Result<bool, ElasticError> {
    let rendered_frames = FrameCount::new(drain.frames());
    let available_frames = (sample_limit - start) / channels;
    if rendered_frames.get() > available_frames {
        return Err(ElasticError::EngineOutputFrameCount {
            actual: rendered_frames.get(),
            expected: available_frames,
        });
    }
    let rendered_samples = rendered_frames
        .get()
        .checked_mul(channels)
        .map(SampleCount::new)
        .ok_or(ElasticError::SampleCountOverflow)?;
    scratch.truncate(start + rendered_samples.get());
    if !drain.complete() && rendered_frames.get() == 0 {
        return Err(ElasticError::EnginePreparation(
            "time-stretch terminal drain stopped advancing",
        ));
    }
    Ok(drain.complete())
}

impl<S> WarpRenderer<S>
where
    S: HasPool<f32>,
{
    pub(super) fn advance_transition(
        &mut self,
        channels: usize,
        replacement: Option<SampleBuffer>,
        output_limit: usize,
    ) -> Option<AudioChunk> {
        if !self.active {
            return self.emit_pending_unity(replacement, output_limit);
        }
        let complete = match self.drain_tail(channels, output_limit) {
            Ok(complete) => complete,
            Err(error) => {
                warn!(%error, "time-stretch transition tail failed; preserving queued unity");
                self.retire_transition_tail(replacement);
                return None;
            }
        };
        if complete {
            self.finish_transition_tail();
        }
        if self
            .scratch
            .as_deref()
            .is_some_and(|scratch| !scratch.is_empty())
        {
            return self.emit(replacement);
        }
        if complete {
            return self.emit_pending_unity(replacement, output_limit);
        }

        warn!("time-stretch transition tail stopped without output");
        self.retire_transition_tail(replacement);
        None
    }

    pub(super) fn begin_unity_transition(
        &mut self,
        meta: AudioChunkInfo,
        samples: &mut SampleBuffer,
    ) -> Result<(), ElasticError> {
        if let Some(scratch) = self.scratch.as_mut() {
            scratch.clear();
        }
        self.output_start_meta = self.last_input_meta.filter(|_| self.active);
        self.queue_unity(meta, samples)
    }

    pub(in crate::render) fn drain_tail(
        &mut self,
        channels: usize,
        output_limit: usize,
    ) -> Result<bool, ElasticError> {
        if !self.active {
            return Ok(true);
        }
        let frame_limit = self
            .engine
            .as_ref()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .capabilities()
            .max_output_frames()
            .min(output_limit)
            .min(
                self.scratch
                    .as_ref()
                    .map_or(0, |scratch| scratch.capacity() / channels),
            );
        let sample_limit = frame_limit
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let scratch = self
            .scratch
            .as_mut()
            .ok_or(ElasticError::EnginePreparation(
                "output scratch is unavailable",
            ))?;
        let start = scratch.len();
        if start >= sample_limit {
            return Ok(false);
        }
        scratch
            .ensure_len(sample_limit)
            .map_err(|_| ElasticError::PoolCapacity)?;
        let start = copy_cached_tail(
            self.mapped_render,
            self.projection.as_mut(),
            scratch,
            start,
            sample_limit,
        );
        if start == sample_limit {
            return Ok(false);
        }
        let engine = if self.mapped_render
            && self
                .projection
                .as_ref()
                .is_some_and(|projection| projection.stages > 1)
        {
            let projection = self.projection.as_mut().ok_or(ElasticError::PoolCapacity)?;
            projection.engines[projection.stages - 2].as_mut()
        } else {
            self.engine
                .as_mut()
                .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
                .as_mut()
        };
        let drain = engine.flush(&mut scratch[start..sample_limit])?;
        finish_tail_drain(scratch, start, sample_limit, channels, drain)
    }

    /// Assemble an output chunk from `scratch`, preserving the exact source
    /// start and the latest decoder frontier. `replacement` is retained for
    /// shell-side preparation before the next checked tick.
    ///
    /// A non-empty output always carries the live source spec, since the default metadata sentinel
    /// has zero channels and cannot reach the resampler.
    pub(super) fn emit(&mut self, replacement: Option<SampleBuffer>) -> Option<AudioChunk> {
        let total = self.scratch.as_deref().map_or(0, <[f32]>::len);
        if total == 0 {
            self.defer_scratch(replacement);
            return None;
        }
        let frames = match self.spec.frame_count(SampleCount::new(total)) {
            Ok(frames) => frames,
            Err(error) => {
                warn!(?error, total, "discarding malformed Warp output shape");
                self.scratch.take();
                self.defer_scratch(replacement);
                return None;
            }
        };
        let mut meta = self.last_input_meta.unwrap_or_default();
        meta.source_span = None;
        self.record_rendered_source_end(meta);
        meta.spec = self.spec;
        meta.frames = u32::try_from(frames.get()).unwrap_or(u32::MAX);
        if let Some(start) = self.output_start_meta.take() {
            if start.frame_offset != meta.frame_offset {
                meta.source_byte_offset = None;
                meta.source_bytes = 0;
            }
            meta.frame_offset = start.frame_offset;
            meta.timestamp = start.timestamp;
            meta.visible_origin = start.visible_origin;
            meta.source_revision = start.source_revision;
        }
        let samples = self.scratch.take()?;
        self.defer_scratch(replacement);
        Some(AudioChunk::new(meta, samples))
    }

    pub(super) fn emit_pending_unity(
        &mut self,
        replacement: Option<SampleBuffer>,
        output_limit: usize,
    ) -> Option<AudioChunk> {
        let meta = self.pending_unity_meta?;
        let channels = usize::from(meta.spec.channels());
        let frames = usize::try_from(meta.frames).ok()?;
        if frames > output_limit {
            return self.emit_unity_prefix(meta, frames, channels, replacement, output_limit);
        }
        let replacement = replacement
            .or_else(|| self.scratch.take())
            .or_else(|| self.deferred_scratch.take());
        let Some(mut replacement) = replacement else {
            warn!("time-stretch queued unity has no reusable buffer");
            return None;
        };
        replacement.clear();
        let Some(samples) = self.pending_source.take() else {
            self.pending_source = Some(replacement);
            warn!("time-stretch queued unity buffer is unavailable");
            return None;
        };
        self.pending_source = Some(replacement);
        self.pending_unity_meta = None;
        self.last_input_meta = Some(meta);
        self.output_start_meta = None;
        self.record_rendered_source_end(meta);
        Some(AudioChunk::new(meta, samples))
    }

    fn emit_unity_prefix(
        &mut self,
        mut meta: AudioChunkInfo,
        frames: usize,
        channels: usize,
        replacement: Option<SampleBuffer>,
        output_limit: usize,
    ) -> Option<AudioChunk> {
        let count = output_limit.checked_mul(channels)?;
        let scratch = self.scratch.as_mut()?;
        if count > scratch.capacity() {
            return None;
        }
        scratch.ensure_len(count).ok()?;
        let pending = self.pending_source.as_mut()?;
        scratch.copy_from_slice(pending.get(..count)?);
        drop(pending.drain(..count));
        let mut next = Self::meta_at_frame(
            meta,
            meta.frame_offset
                .checked_add(u64::try_from(output_limit).ok()?)?,
        )
        .ok()?;
        next.frames = u32::try_from(frames - output_limit).ok()?;
        self.pending_unity_meta = Some(next);
        meta.frames = u32::try_from(output_limit).ok()?;
        let samples = self.scratch.take()?;
        self.defer_scratch(replacement);
        Some(AudioChunk::new(meta, samples))
    }

    pub(super) fn finish_transition_tail(&mut self) {
        self.reset_pending |= self.active;
        self.applied_pitch = f64::NAN;
        self.active = false;
    }
}

impl<S> WarpRenderer<S>
where
    S: HasPool<f32>,
{
    pub(super) fn process_unity(&mut self, mut chunk: AudioChunk) -> Option<AudioChunk> {
        let channels = usize::from(self.spec.channels().max(1));
        if !self.active {
            if let Some(resident) = self.residency.as_mut()
                && let Err(error) = resident.blend_replacement(&mut chunk.samples, channels)
            {
                warn!(%error, "time-stretch passthrough crossfade failed");
                return None;
            }
            self.record_rendered_source_end(chunk.meta);
            return Some(chunk);
        }

        let AudioChunk { meta, mut samples } = chunk;
        if let Err(error) = self.begin_unity_transition(meta, &mut samples) {
            warn!(%error, "time-stretch transition to passthrough failed; dropping chunk");
            self.retire_engine();
            self.clear_render_state();
            self.defer_scratch(Some(samples));
            return None;
        }

        self.advance_transition(channels, Some(samples), usize::MAX)
    }

    pub(super) fn queue_unity(
        &mut self,
        meta: AudioChunkInfo,
        samples: &mut SampleBuffer,
    ) -> Result<(), ElasticError> {
        let pending = self
            .pending_source
            .as_mut()
            .ok_or(ElasticError::PoolCapacity)?;
        if !pending.is_empty() {
            return Err(ElasticError::EnginePreparation(
                "time-stretch pending source was not committed before unity",
            ));
        }
        mem::swap(pending, samples);
        self.pending_unity_meta = Some(meta);
        Ok(())
    }

    pub(super) fn retire_transition_tail(&mut self, replacement: Option<SampleBuffer>) {
        self.retire_engine();
        self.clear_projection_cache();
        if let Some(scratch) = self.scratch.as_mut() {
            scratch.clear();
        }
        self.defer_scratch(replacement);
        self.output_start_meta = None;
        self.applied_pitch = f64::NAN;
        self.reset_pending = false;
        self.active = false;
    }
}

impl<S> WarpRenderer<S>
where
    S: HasPool<f32>,
{
    fn drain_mapped(&mut self, output_limit: usize) -> Result<Option<AudioChunk>, ElasticError> {
        if !self.active
            && self.stateless_tail_owed.is_none()
            && self
                .residency
                .as_ref()
                .is_none_or(|resident| resident.replacement.is_empty())
        {
            return Ok(None);
        }
        let Some(meta) = self.last_input_meta else {
            return Ok(None);
        };
        let (_, span) = self.terminal_window(meta, output_limit)?;
        if span.output_frames() == 0 {
            self.active = false;
            self.reset_pending = true;
            self.prepared_quantum = None;
            self.clear_pending_source();
            self.clear_projection_cache();
            self.trajectory.reset();
            return Ok(None);
        }
        self.render_mapped(span)?;
        self.emit_mapped_drain(span).map(Some)
    }

    /// The next bounded output window of the fed source under its mapping law,
    /// and its prefix of outputs that start before the source's physical end.
    fn terminal_window(
        &mut self,
        meta: AudioChunkInfo,
        output_limit: usize,
    ) -> Result<(SourceSpan, SourceSpan), ElasticError> {
        let end = meta
            .frame_offset
            .checked_add(u64::from(meta.frames))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let end = *self.terminal_source_end.get_or_insert(end);
        let capability = self
            .engine
            .as_ref()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .capabilities()
            .max_output_frames();
        let quantum = self
            .render_quantum_frames
            .map_or(Self::MAX_OUTPUT_FRAMES, NonZeroUsize::get)
            .min(output_limit)
            .min(self.source_block_frames.get())
            .min(capability);
        let window = self.mapping_span(meta.frame_offset, meta.spec.sample_rate, quantum)?;
        let span = Self::terminal_span(window, end).ok_or(ElasticError::SampleCountOverflow)?;
        Ok((window, span))
    }

    /// Drains one bounded output chunk of the outgoing source before switching
    /// its decoder clock to `revision`. This emits outputs starting before the
    /// fed source ends. `None` means none remain; the renderer resets and
    /// starts `revision` at the phase after that end.
    ///
    /// # Errors
    /// Returns a service request when the engine needs re-priming, an empty
    /// output error for a zero `output_limit`, or the error of the bounded render.
    pub fn drain_source_cut(
        &mut self,
        output_limit: usize,
        revision: u64,
    ) -> Result<Option<AudioChunk>, crate::WarpRenderError> {
        if self.terminal_error.is_some() {
            return Err(crate::WarpRenderError::Terminated);
        }
        let output_limit = self.trajectory.output_limit(output_limit);
        if output_limit == 0 {
            return Err(ElasticError::EmptyOutput.into());
        }
        let Some(meta) = self.last_input_meta else {
            self.reset();
            return Ok(None);
        };
        let mut window = self.terminal_window(meta, output_limit)?;
        if window.1.output_frames() > 0 && self.unity_retirement_pending() {
            self.retire_for_reprime()?;
            self.prepare(self.spec);
            window = self.terminal_window(meta, output_limit)?;
        }
        if self.transition_pending() {
            return Err(crate::WarpRenderError::NeedsService);
        }
        let (window, span) = window;
        if span.output_frames() > 0 {
            self.render_mapped(span)?;
            return Ok(Some(self.emit_mapped_drain(span)?));
        }
        let (numerator, denominator) = window
            .source_ratio_at(0)
            .ok_or(crate::WarpRenderError::InvalidSourceGeometry)?;
        let end = self
            .terminal_source_end
            .ok_or(crate::WarpRenderError::InvalidSourceGeometry)?;
        let residual = Fraction::new(numerator, denominator.get())
            .zip(Fraction::new(u128::from(end), 1))
            .and_then(|(next, end)| next.sub(end))
            .ok_or(crate::WarpRenderError::InvalidSourceGeometry)?;
        let rate = meta.spec.sample_rate;
        self.reset();
        self.carried_phase = Some(CarriedPhase {
            residual,
            rate,
            revision,
        });
        Ok(None)
    }

    fn emit_mapped_drain(&mut self, span: SourceSpan) -> Result<AudioChunk, ElasticError> {
        let channels = usize::from(self.spec.channels());
        self.residency
            .as_mut()
            .ok_or(ElasticError::PoolCapacity)?
            .blend_replacement(
                self.scratch.as_mut().ok_or(ElasticError::PoolCapacity)?,
                channels,
            )?;
        let mut output = self.emit(None).ok_or(ElasticError::EmptyOutput)?;
        output.meta.render_revision = self.rate.revision();
        output.meta.source_span = Some(span);
        self.map_output(&mut output)?;
        Ok(output)
    }

    fn finish_flush(&mut self, output: Option<AudioChunk>, complete: bool) -> Option<AudioChunk> {
        let output = match output {
            Some(output) if output.frames() == 0 => {
                self.defer_scratch(Some(output.samples));
                None
            }
            output => output,
        };
        if complete {
            self.backend_transition_pending = false;
            self.reprime_pending = false;
            self.active = false;
            self.reset_pending = true;
        }
        output
    }

    /// Drain one buffered output chunk after source EOF or a transition.
    /// `output_limit` is an upper bound, further bounded by the backend and
    /// pending output. Keep draining until `None` to consume the entire tail.
    ///
    /// # Errors
    /// Returns a service request when the engine needs re-priming, or its
    /// admission error if the requested bounded run cannot be rendered.
    pub fn drain(
        &mut self,
        output_limit: usize,
    ) -> Result<Option<AudioChunk>, crate::WarpRenderError> {
        if self.terminal_error.is_some() {
            return Err(crate::WarpRenderError::Terminated);
        }
        let output_limit = self.trajectory.output_limit(output_limit);
        if output_limit == 0 {
            return Ok(None);
        }
        if self.unity_retirement_pending() {
            self.retire_for_reprime()?;
            self.prepare(self.spec);
        }
        if self.mapped_render {
            if self.transition_pending() {
                return Err(crate::WarpRenderError::NeedsService);
            }
            return self.drain_mapped(output_limit).map_err(Into::into);
        }
        if !self.requires_staging() {
            return Ok(None);
        }
        if let Some(scratch) = self.scratch.as_mut() {
            scratch.clear();
        } else {
            warn!("time-stretch output scratch was not serviced before flush");
            return Err(crate::WarpRenderError::NeedsService);
        }
        self.output_start_meta = None;
        let channels = usize::from(self.spec.channels().max(1));
        if self.pending_unity_meta.is_some() {
            return Ok(self.advance_transition(channels, None, output_limit));
        }
        let complete = match self.drain_tail(channels, output_limit) {
            Ok(complete) => complete,
            Err(error) => {
                warn!(%error, "time-stretch engine flush failed");
                self.retire_engine();
                self.clear_render_state();
                return Err(error.into());
            }
        };
        let output = self.emit(None);
        Ok(self.finish_flush(output, complete))
    }

    /// Prepare deferred renderer state for the current source format.
    pub fn prepare(&mut self, spec: AudioSpec) {
        self.service_target(spec);
    }

    fn render_at(&mut self, chunk: AudioChunk, prepared: PreparedQuantum) -> Option<AudioChunk> {
        if chunk.spec() != self.spec {
            warn!(
                expected = %self.spec,
                actual = %chunk.spec(),
                "time-stretch target was not serviced before a format change"
            );
            self.defer_scratch(Some(chunk.samples));
            return None;
        }
        if self.transition_pending() {
            warn!("time-stretch transition must drain before accepting new input");
            self.defer_scratch(Some(chunk.samples));
            return None;
        }

        let mut output = self.render_manual(chunk, prepared.source_span);
        if let Some(output) = output.as_mut()
            && let Err(error) = self.map_output(output)
        {
            warn!(
                %error,
                input = ?self.last_input_meta,
                physical_span = ?output.meta.source_span,
                "source mapping failed"
            );
            self.terminal_error = Some(error);
            return None;
        }
        if let Some(output) = output.as_ref() {
            self.report_rate_render(output, prepared.speed);
        }
        output
    }

    fn render_mapped_chunk(&mut self, chunk: AudioChunk, span: SourceSpan) -> Option<AudioChunk> {
        self.mapped_render = true;
        let channels = usize::from(self.spec.channels());
        if span.output_frames() == 0 {
            self.last_input_meta = Some(chunk.meta);
            self.defer_scratch(Some(chunk.samples));
            return None;
        }
        if (!self.requires_staging() || self.trajectory.unity_interval())
            && self.stateless_tail_owed.is_none()
            && span.source_ratio_at(0)
                == Some((
                    u128::from(chunk.meta.frame_offset),
                    std::num::NonZeroU128::MIN,
                ))
            && usize::try_from(span.output_frames()).ok() == Some(chunk.frames())
        {
            self.last_input_meta = Some(chunk.meta);
            let mut output = self.process_unity(chunk)?;
            output.meta.source_span = Some(span);
            return Some(output);
        }
        let result = self.render_mapped(span).and_then(|()| {
            let resident = self.residency.as_mut().ok_or(ElasticError::PoolCapacity)?;
            let scratch = self.scratch.as_mut().ok_or(ElasticError::PoolCapacity)?;
            resident.blend_replacement(scratch, channels)
        });
        match result {
            Ok(()) => {
                self.last_input_meta = Some(chunk.meta);
                let mut output = self.emit(Some(chunk.samples))?;
                output.meta.source_span = Some(span);
                Some(output)
            }
            Err(error) => {
                tracing::error!(%error, "source mapping terminated");
                self.terminal_error = Some(error);
                if let Some(scratch) = self.scratch.as_mut() {
                    scratch.clear();
                }
                self.defer_scratch(Some(chunk.samples));
                None
            }
        }
    }

    fn render_manual(&mut self, chunk: AudioChunk, span: SourceSpan) -> Option<AudioChunk> {
        if let Some(residency) = self.residency.as_mut()
            && let Err(error) = residency.retain_manual(
                chunk.meta,
                &chunk.samples,
                self.rendered_source_end.map(|(source, _)| source),
            )
        {
            warn!(%error, "source history retention failed");
            self.defer_scratch(Some(chunk.samples));
            return None;
        }
        self.render_mapped_chunk(chunk, span)
    }

    /// Render the physical source window selected by [`Self::prepare_source_window`].
    ///
    /// Returns the unchanged input if no matching quantum was prepared.
    pub fn render_quantum(
        &mut self,
        mut chunk: AudioChunk,
    ) -> ControlFlow<AudioChunk, Option<AudioChunk>> {
        if self.terminal_error.is_some() {
            tracing::error!(error = ?self.terminal_error, input = ?chunk.meta,
                "prepared Warp input reached a terminated renderer");
            return ControlFlow::Break(chunk);
        }
        let Some(prepared) = self.prepared_quantum else {
            tracing::error!(input = ?chunk.meta, "Warp input has no prepared quantum");
            return ControlFlow::Break(chunk);
        };
        if chunk.frames() != prepared.frames
            || chunk.meta.frame_offset != prepared.source_start
            || chunk.spec() != self.spec
            || self.transition_pending()
        {
            tracing::error!(input = ?chunk.meta, prepared_frames = prepared.frames,
                prepared_source_start = prepared.source_start, prepared_span = ?prepared.source_span,
                expected_spec = ?self.spec, transition_pending = self.transition_pending(),
                "Warp input does not match its prepared quantum");
            return ControlFlow::Break(chunk);
        }
        self.prepared_quantum = None;
        chunk.meta.render_revision = prepared.rate.revision();
        ControlFlow::Continue(self.render_at(chunk, prepared))
    }

    /// Discard renderer state after a source discontinuity.
    pub fn reset(&mut self) {
        self.withdraw_speed_ahead();
        self.carried_phase = None;
        self.terminal_error = None;
        self.reset_pending = true;
        self.clear_render_state();
        self.prepared_quantum = None;
    }
}

impl<S: HasPool<f32>> WarpRenderer<S> {
    pub(in crate::render) fn clear_projection_cache(&mut self) {
        if let Some(projection) = self.projection.as_mut() {
            projection.feed = None;
            projection.audible = None;
            projection.cached_span = None;
            projection.discard_output();
        }
    }

    /// Retire the audible side into the replacement the re-primed side fades from.
    pub(in crate::render) fn retire_for_reprime(&mut self) -> Result<(), ElasticError> {
        if self.mapped_render && self.stretch_target().1 && self.keylocked_unity() {
            self.trajectory.snap_to_frame()?;
        }
        if !self.mapped_render || (self.active && self.current_pitch_engine) {
            if let Err(error) = self.retain_replacement() {
                self.retire_engine();
                self.clear_render_state();
                return Err(error);
            }
            self.clear_projection_cache();
        } else {
            let captures_stateless = self
                .residency
                .as_ref()
                .is_some_and(|resident| !resident.fold_unplayed());
            if captures_stateless {
                self.stateless_tail_owed
                    .get_or_insert_with(|| self.trajectory.clone());
            }
        }
        self.clear_pending_source();
        self.backend_transition_pending = false;
        self.reprime_pending = false;
        self.active = false;
        self.applied_pitch = f64::NAN;
        self.reset_pending = false;
        Ok(())
    }

    /// Output frames of the running engine's tail that source supports: its
    /// cached projection output plus its output latency.
    pub(in crate::render) fn supported_tail_frames(&self) -> Result<usize, ElasticError> {
        let channels = usize::from(self.spec.channels().max(1));
        let cached_frames = self
            .projection
            .as_ref()
            .filter(|projection| self.mapped_render && projection.has_cached_output())
            .map(|projection| {
                projection.buffers[0]
                    .len()
                    .checked_sub(projection.offset)
                    .map(|samples| samples / channels)
                    .ok_or(ElasticError::SampleCountOverflow)
            })
            .transpose()?
            .unwrap_or(0);
        let output_latency = self
            .engine
            .as_ref()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .capabilities()
            .latency()
            .second();
        cached_frames
            .checked_add(output_latency)
            .ok_or(ElasticError::SampleCountOverflow)
    }

    fn reset_active_tail_engine(&mut self) -> Result<(), ElasticError> {
        let engine = if self.mapped_render
            && self
                .projection
                .as_ref()
                .is_some_and(|projection| projection.stages > 1)
        {
            let projection = self.projection.as_mut().ok_or(ElasticError::PoolCapacity)?;
            projection.engines[projection.stages - 2].as_mut()
        } else {
            self.engine
                .as_mut()
                .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
                .as_mut()
        };
        engine.reset()
    }

    fn finish_replacement(
        &mut self,
        complete: bool,
        supported_samples: usize,
    ) -> Result<(), ElasticError> {
        if !complete {
            self.reset_active_tail_engine()?;
        }
        let resident = self.residency.as_mut().ok_or(ElasticError::PoolCapacity)?;
        resident.next_replacement.truncate(supported_samples);
        resident.finish_fold();
        Ok(())
    }

    fn collect_replacement_step(
        &mut self,
        channels: usize,
        quantum: usize,
        supported_frames: usize,
        supported_samples: usize,
    ) -> Result<(bool, bool), ElasticError> {
        let collected = self
            .residency
            .as_ref()
            .ok_or(ElasticError::PoolCapacity)?
            .next_replacement
            .len()
            / channels;
        let remaining = supported_frames.saturating_sub(collected);
        self.scratch
            .as_mut()
            .ok_or(ElasticError::PoolCapacity)?
            .clear();
        let complete = self.drain_tail(channels, quantum.min(remaining))?;
        let resident = self.residency.as_mut().ok_or(ElasticError::PoolCapacity)?;
        let output = self.scratch.as_mut().ok_or(ElasticError::PoolCapacity)?;
        let folded = resident.fold_supply(output, channels)? > 0;
        output.clear();
        let reached = resident.next_replacement.len() >= supported_samples;
        if complete || reached {
            self.finish_replacement(complete, supported_samples)?;
            return Ok((true, folded));
        }
        Ok((false, folded))
    }

    /// Drain the running engine's tail and keep its source-supported prefix
    /// as the replacement the next engine fades from. A fade still under way
    /// blends into it on the way, so the next fade starts from what sounds
    /// now and runs over that prefix.
    #[kithara::hang_watchdog]
    fn retain_replacement(&mut self) -> Result<(), ElasticError> {
        let channels = usize::from(self.spec.channels().max(1));
        let supported_frames = self.supported_tail_frames()?;
        let supported_samples = supported_frames
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let output_latency = self
            .engine
            .as_ref()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .capabilities()
            .latency()
            .second();
        let resident = self.residency.as_mut().ok_or(ElasticError::PoolCapacity)?;
        resident.next_replacement.clear();
        if supported_frames == 0 {
            return self.finish_replacement(!self.active, 0);
        }
        let capacity = resident.next_replacement.capacity() / channels;
        let quantum = output_latency.max(1);
        for _ in 0..=capacity.div_ceil(quantum) {
            hang_tick!();
            let (done, folded) = self.collect_replacement_step(
                channels,
                quantum,
                supported_frames,
                supported_samples,
            )?;
            if folded {
                hang_reset!();
            }
            if done {
                return Ok(());
            }
        }
        Err(ElasticError::EnginePreparation(
            "backend drain exceeds its capability bound",
        ))
    }
}
