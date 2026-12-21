use kithara_bufpool::{HasPool, SampleBuffer};
use kithara_signal::SourceSpan;
use kithara_stretch::{ElasticCapabilities, ElasticError, ElasticRequest};
use kithara_sync::SpeedCurve;
use kithara_test_macros as kithara;
use num_traits::ToPrimitive;

use super::{super::trajectory::Trajectory, core::WarpRenderer, residency::SourceResidency};

fn copy_source(
    resident: &SourceResidency,
    output: &mut SampleBuffer,
    start: u64,
    end: u64,
    terminal: Option<u64>,
    channels: usize,
) -> Result<(), ElasticError> {
    let count = usize::try_from(
        end.checked_sub(start)
            .ok_or(ElasticError::SampleCountOverflow)?,
    )
    .ok()
    .and_then(|frames| frames.checked_mul(channels))
    .ok_or(ElasticError::SampleCountOverflow)?;
    if count > output.capacity() {
        return Err(ElasticError::PoolCapacity);
    }
    output
        .ensure_len(count)
        .map_err(|_| ElasticError::PoolCapacity)?;
    output.truncate(count);
    output.fill(0.0);
    let physical_end = terminal.map_or(end, |terminal| terminal.min(end));
    if physical_end > start {
        let range = resident.range(
            i64::try_from(start).map_err(|_| ElasticError::SampleCountOverflow)?,
            physical_end,
            channels,
        )?;
        output[..range.len()].copy_from_slice(&resident.samples[range]);
    }
    Ok(())
}

impl<S: HasPool<f32>> WarpRenderer<S> {
    pub(super) fn native_boundary_at(
        &self,
        trajectory: &Trajectory,
        start: u64,
        output: usize,
    ) -> Result<u64, ElasticError> {
        let latency = self
            .engine
            .as_ref()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .capabilities()
            .latency();
        let offset = latency
            .second()
            .checked_add(output)
            .ok_or(ElasticError::SampleCountOverflow)?;
        self.native_source_boundary(trajectory, start, offset)?
            .checked_add(
                u64::try_from(latency.first()).map_err(|_| ElasticError::SampleCountOverflow)?,
            )
            .ok_or(ElasticError::SampleCountOverflow)
    }

    fn native_prime_feed(&self, start: u64) -> Result<u64, ElasticError> {
        let mut warm = self.trajectory.clone();
        if self.trajectory.speed()?.to_bits() == 1.0_f32.to_bits()
            && self
                .deferred_trajectory
                .as_ref()
                .is_some_and(Trajectory::constant_unity)
        {
            warm.replace(SpeedCurve::Constant(1.0))?;
        }
        self.native_boundary_at(&warm, start, 0)
    }

    /// Largest output span that the prepared source and output limits admit.
    /// The packet planner still selects the shortest valid control packet.
    pub(in crate::render) fn native_projection_packet(
        &self,
        speed: f64,
        capabilities: ElasticCapabilities,
    ) -> Result<usize, ElasticError> {
        let envelope = capabilities.rate_envelope();
        let source = self
            .source_block_frames
            .get()
            .min(capabilities.max_source_frames());
        let output = self
            .projection
            .as_ref()
            .ok_or(ElasticError::PoolCapacity)?
            .buffers[0]
            .capacity()
            .checked_div(usize::from(self.spec.channels()))
            .ok_or(ElasticError::SampleCountOverflow)?
            .min(capabilities.max_output_frames());
        if let Some(boundary) = [
            envelope.min_source_frames_per_output(),
            envelope.max_source_frames_per_output(),
        ]
        .into_iter()
        .find(|boundary| boundary.to_f32() == speed.to_f32())
        {
            return envelope
                .largest_request_at(boundary, source, output)
                .map(|request| request.output_frames())
                .ok_or(ElasticError::InvalidRate(speed));
        }
        ((source.saturating_sub(1))
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?
            / speed)
            .floor()
            .to_usize()
            .map(|frames| frames.min(output))
            .filter(|frames| *frames > 0)
            .ok_or(ElasticError::EmptyOutput)
    }

    pub(in crate::render) fn native_projection_rates(
        &self,
        capabilities: ElasticCapabilities,
        keylock: bool,
    ) -> Result<Option<(f64, f64)>, ElasticError> {
        self.native_rates_at(&self.trajectory, capabilities, keylock)
    }

    pub(super) fn native_rates_at(
        &self,
        trajectory: &Trajectory,
        capabilities: ElasticCapabilities,
        keylock: bool,
    ) -> Result<Option<(f64, f64)>, ElasticError> {
        if !keylock {
            return Ok(None);
        }
        let (minimum, maximum) = trajectory.speed_bounds();
        let minimum = f64::from(minimum);
        let maximum = f64::from(maximum);
        let envelope = capabilities.rate_envelope();
        if minimum.recip() >= crate::consts::MAX_NATIVE_STRETCH
            || !envelope.contains_rate(minimum)
            || !envelope.contains_rate(maximum)
        {
            return Ok(None);
        }
        let source = self
            .source_block_frames
            .get()
            .min(capabilities.max_source_frames());
        if capabilities.max_output_frames() <= 1
            || (source
                .saturating_sub(1)
                .to_f64()
                .ok_or(ElasticError::SampleCountOverflow)?
                / maximum)
                .floor()
                <= 1.0
        {
            return Ok(None);
        }
        Ok(Some((minimum, maximum)))
    }

    pub(super) fn native_source_boundary(
        &self,
        trajectory: &Trajectory,
        start: u64,
        output: usize,
    ) -> Result<u64, ElasticError> {
        let (numerator, denominator) = trajectory.at_offset(
            start,
            self.spec.sample_rate,
            u64::try_from(output).map_err(|_| ElasticError::SampleCountOverflow)?,
        )?;
        u64::try_from(numerator / denominator).map_err(|_| ElasticError::SampleCountOverflow)
    }
}

impl<S: HasPool<f32>> WarpRenderer<S> {
    fn check_native_origin(&self, span: SourceSpan) -> Result<u64, ElasticError> {
        let actual = span
            .source_ratio_at(0)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let start =
            u64::try_from(actual.0 / actual.1).map_err(|_| ElasticError::SampleCountOverflow)?;
        let expected = self.trajectory.at_offset(start, self.spec.sample_rate, 0)?;
        if actual != expected {
            return Err(ElasticError::DiscontinuousSource {
                expected: expected
                    .0
                    .to_f64()
                    .ok_or(ElasticError::SampleCountOverflow)?
                    / expected
                        .1
                        .get()
                        .to_f64()
                        .ok_or(ElasticError::SampleCountOverflow)?,
                actual: actual.0.to_f64().ok_or(ElasticError::SampleCountOverflow)?
                    / actual
                        .1
                        .get()
                        .to_f64()
                        .ok_or(ElasticError::SampleCountOverflow)?,
            });
        }
        Ok(start)
    }

    fn feed_native_packet(
        &mut self,
        start: u64,
        frame: usize,
        packet: usize,
        channels: usize,
    ) -> Result<(), ElasticError> {
        let plan = self
            .native_packet_plan(&self.trajectory, start, frame, packet)?
            .ok_or(ElasticError::EnginePreparation(
                "native controls exceed the prepared packet window",
            ))?;
        let source_range = plan.source;
        let request = plan.request;
        let packet = request.output_frames();
        let cached_span = self.native_cached_span(start, frame, packet)?;
        let audible = plan.audible;
        let resident = self.residency.as_ref().ok_or(ElasticError::PoolCapacity)?;
        let projection = self.projection.as_mut().ok_or(ElasticError::PoolCapacity)?;
        let [output, source] = &mut projection.buffers;
        copy_source(
            resident,
            source,
            source_range.start,
            source_range.end,
            self.terminal_source_end,
            channels,
        )?;
        let count = packet
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        if count > output.capacity() {
            return Err(ElasticError::PoolCapacity);
        }
        output
            .ensure_len(count)
            .map_err(|_| ElasticError::PoolCapacity)?;
        output.truncate(count);
        self.engine
            .as_mut()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .process(request, source, output)?;
        projection.feed = Some(source_range.end);
        projection.audible = Some(audible);
        projection.cached_span = Some(cached_span);
        projection.offset = 0;
        Ok(())
    }

    fn prepare_native_history(
        &mut self,
        cue: u64,
        history_start: i64,
        history_frames: usize,
        channels: usize,
    ) -> Result<usize, ElasticError> {
        let resident = self.residency.as_ref().ok_or(ElasticError::PoolCapacity)?;
        let history = self
            .pending_source
            .as_mut()
            .ok_or(ElasticError::PoolCapacity)?;
        let history_samples = history_frames
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        history
            .ensure_len(history_samples)
            .map_err(|_| ElasticError::PoolCapacity)?;
        history.truncate(history_samples);
        history.fill(0.0);
        let origin = i64::try_from(resident.origin.ok_or(ElasticError::EmptySource)?)
            .map_err(|_| ElasticError::SampleCountOverflow)?;
        let available = resident.range(history_start.max(origin), cue, channels)?;
        let source_history = &resident.samples[available];
        let missing = history.len() - source_history.len();
        history[missing..].copy_from_slice(source_history);
        Ok(history_samples)
    }

    fn prepare_native_input(
        &mut self,
        cue: u64,
        feed: u64,
        channels: usize,
    ) -> Result<(), ElasticError> {
        let resident = self.residency.as_ref().ok_or(ElasticError::PoolCapacity)?;
        let source = &mut self
            .projection
            .as_mut()
            .ok_or(ElasticError::PoolCapacity)?
            .buffers[1];
        copy_source(
            resident,
            source,
            cue,
            feed,
            self.terminal_source_end,
            channels,
        )
    }

    fn prepare_native_output(
        &mut self,
        span: SourceSpan,
        speed: f64,
    ) -> Result<(usize, usize, usize), ElasticError> {
        let channels = usize::from(self.spec.channels());
        let frames =
            usize::try_from(span.output_frames()).map_err(|_| ElasticError::SampleCountOverflow)?;
        let count = frames
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let scratch = self.scratch.as_mut().ok_or(ElasticError::PoolCapacity)?;
        if count > scratch.capacity() {
            return Err(ElasticError::PoolCapacity);
        }
        scratch
            .ensure_len(count)
            .map_err(|_| ElasticError::PoolCapacity)?;
        scratch.truncate(count);
        let capabilities = self
            .engine
            .as_ref()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .capabilities();
        let packet = self.native_projection_packet(speed, capabilities)?;
        Ok((frames, channels, packet))
    }

    fn prime_native_engine(
        &mut self,
        feed: u64,
        lookahead_end: u64,
        history_samples: usize,
        warm_frames: usize,
        channels: usize,
    ) -> Result<(), ElasticError> {
        let history = self
            .pending_source
            .as_ref()
            .ok_or(ElasticError::PoolCapacity)?;
        let source = &self
            .projection
            .as_ref()
            .ok_or(ElasticError::PoolCapacity)?
            .buffers[1];
        let (lookahead, warm) = source.split_at(history_samples);
        let discarded = self
            .activation_scratch
            .as_mut()
            .ok_or(ElasticError::PoolCapacity)?;
        let discarded_samples = warm_frames
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        discarded
            .ensure_len(discarded_samples)
            .map_err(|_| ElasticError::PoolCapacity)?;
        discarded.truncate(discarded_samples);
        let request = ElasticRequest::new(
            usize::try_from(feed - lookahead_end).map_err(|_| ElasticError::SampleCountOverflow)?,
            warm_frames,
        )?;
        self.engine
            .as_mut()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .prime(request, history, lookahead, warm, discarded)?;
        Ok(())
    }

    fn prime_native_projection(&mut self, cue: u64) -> Result<(), ElasticError> {
        let channels = usize::from(self.spec.channels());
        let latency = self
            .engine
            .as_ref()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .capabilities()
            .latency();
        let lookahead_end = cue
            .checked_add(
                u64::try_from(latency.first()).map_err(|_| ElasticError::SampleCountOverflow)?,
            )
            .ok_or(ElasticError::SampleCountOverflow)?;
        let feed = self.native_prime_feed(cue)?;
        let history_start = i64::try_from(cue)
            .ok()
            .and_then(|cue| cue.checked_sub(i64::try_from(latency.first()).ok()?))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let history_samples =
            self.prepare_native_history(cue, history_start, latency.first(), channels)?;
        self.prepare_native_input(cue, feed, channels)?;
        self.prime_native_engine(
            feed,
            lookahead_end,
            history_samples,
            latency.second(),
            channels,
        )?;
        let projection = self.projection.as_mut().ok_or(ElasticError::PoolCapacity)?;
        projection.feed = Some(feed);
        projection.audible = Some(cue);
        projection.cached_span = None;
        projection.offset = 0;
        projection.buffers[0].clear();
        self.clear_pending_source();
        self.active = true;
        Ok(())
    }

    #[kithara::hang_watchdog]
    pub(in crate::render) fn render_native_projection(
        &mut self,
        span: SourceSpan,
        speed: f64,
    ) -> Result<(), ElasticError> {
        let start = self.check_native_origin(span)?;
        self.apply_pitch(self.target_pitch(speed))?;
        if !self.active {
            self.prime_native_projection(start)?;
        }
        let (frames, channels, packet) = self.prepare_native_output(span, speed)?;
        let mut frame = 0;
        while frame < frames {
            hang_tick!();
            let projection = self.projection.as_ref().ok_or(ElasticError::PoolCapacity)?;
            if projection.offset == projection.buffers[0].len() {
                self.feed_native_packet(start, frame, packet, channels)?;
            }
            let projection = self.projection.as_mut().ok_or(ElasticError::PoolCapacity)?;
            let available = (projection.buffers[0].len() - projection.offset) / channels;
            let take = available.min(frames - frame);
            let samples = take * channels;
            let output = &projection.buffers[0][projection.offset..projection.offset + samples];
            self.scratch.as_mut().ok_or(ElasticError::PoolCapacity)?
                [frame * channels..(frame + take) * channels]
                .copy_from_slice(output);
            projection.offset += samples;
            frame += take;
            hang_reset!();
        }
        Ok(())
    }
}
