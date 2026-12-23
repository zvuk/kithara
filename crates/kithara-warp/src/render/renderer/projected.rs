use kithara_bufpool::{HasPool, SampleBuffer};
use kithara_signal::SourceSpan;
use kithara_stretch::{
    BackendCapabilities, ElasticCapabilities, ElasticEngine, ElasticError, ElasticLatency,
    ElasticRequest,
};

use super::{
    super::trajectory::Fraction,
    core::WarpRenderer,
    mapping::{correction_stages, fraction, span_speed},
};

#[cfg(all(test, feature = "stretch-signalsmith"))]
#[path = "tests/projected_tests.rs"]
mod tests;

pub(in crate::render) struct Projection {
    pub(in crate::render) engines: [Box<dyn ElasticEngine>; 2],
    pub(in crate::render) buffers: [SampleBuffer; 2],
    pub(in crate::render) stages: usize,
    pub(in crate::render) feed: Option<u64>,
    /// Source frontier represented by the native engine's cached output.
    pub(in crate::render) audible: Option<u64>,
    /// Accepted geometry of the cached packet from the last boundary of the
    /// law inside it on, with the packet frame that geometry starts at.
    pub(in crate::render) cached_span: Option<(usize, SourceSpan)>,
    pub(in crate::render) offset: usize,
}

impl Projection {
    pub(in crate::render) fn has_cached_output(&self) -> bool {
        self.feed.is_some() || self.offset < self.buffers[0].len()
    }

    pub(in crate::render) fn discard_output(&mut self) {
        self.buffers[0].clear();
        self.buffers[1].clear();
        self.offset = 0;
    }
}

#[derive(Clone, Copy, Default)]
struct StagePlan {
    calls: usize,
    drop_out: usize,
    post: usize,
    pre: usize,
    ratio: usize,
    warm: usize,
}

fn pitch_factors(correction: f64, stages: usize) -> [f64; 3] {
    let mut remaining = correction;
    let mut factors = [1.0; 3];
    for factor in &mut factors[..stages] {
        *factor = remaining.clamp(0.25, 4.0);
        remaining /= *factor;
    }
    factors
}

fn resize_buffer(buffer: &mut SampleBuffer, samples: usize) -> Result<(), ElasticError> {
    if samples > buffer.capacity() {
        return Err(ElasticError::PoolCapacity);
    }
    buffer
        .ensure_len(samples)
        .map_err(|_| ElasticError::PoolCapacity)?;
    buffer.truncate(samples);
    Ok(())
}

pub(in crate::render) fn max_prime_history(capabilities: ElasticCapabilities) -> usize {
    let latency = capabilities.latency();
    if latency.first() == 0
        || latency.second() < 2
        || !capabilities.functions().contains(BackendCapabilities::RATE)
        || !capabilities.rate_envelope().contains_rate(0.5)
    {
        return 0;
    }
    let max_lookahead = latency
        .first()
        .saturating_add(latency.second())
        .saturating_mul(crate::consts::LEAD_HISTORY_FACTOR)
        .min(latency.first().saturating_mul(24));
    let mut max_history = 0;
    for stretch in 1..=3 {
        for stages in stretch..=3 {
            let plans = stage_plans(latency, stages, stretch);
            if plans[0]
                .post
                .checked_mul(1_usize << stretch)
                .is_some_and(|lookahead| lookahead <= max_lookahead)
            {
                max_history = max_history.max(plans[0].pre.saturating_mul(1_usize << stretch));
            }
        }
    }
    max_history
}

pub(super) fn cascade_for(
    capabilities: ElasticCapabilities,
    correction: (f64, f64),
    fastest: f64,
) -> Result<(usize, usize), ElasticError> {
    let (low, high) = correction;
    let raw_stages = correction_stages(low, high)?;
    let latency = capabilities.latency();
    if raw_stages <= 1
        || latency.first() == 0
        || latency.second() < 2
        || !capabilities.functions().contains(BackendCapabilities::RATE)
        || !capabilities.rate_envelope().contains_rate(0.5)
    {
        return Ok((raw_stages, 0));
    }
    let max_lookahead = latency
        .first()
        .saturating_add(latency.second())
        .saturating_mul(crate::consts::LEAD_HISTORY_FACTOR)
        .min(latency.first().saturating_mul(24));
    let max_history = latency
        .first()
        .saturating_mul(crate::consts::LEAD_HISTORY_FACTOR)
        .max(max_prime_history(capabilities));
    let mut stages = raw_stages;
    let mut stretch_stages = 0;
    while stretch_stages < raw_stages && fastest * f64::from(1_u32 << (stretch_stages + 1)) <= 1.0 {
        let next = stretch_stages + 1;
        let packet = f64::from(1_u32 << next);
        let Ok(next_stages) = correction_stages(low / packet, high / packet) else {
            break;
        };
        let next_stages = next_stages.max(next);
        let plans = stage_plans(latency, next_stages, next);
        let Some(lookahead) = plans[0].post.checked_mul(1_usize << next) else {
            break;
        };
        let Some(prime_history) = plans[0].pre.checked_mul(1_usize << next) else {
            break;
        };
        if lookahead > max_lookahead || prime_history > max_history {
            break;
        }
        let mut frames = 1;
        let fits = plans[..next_stages].iter().all(|plan| {
            let source = frames;
            frames *= plan.ratio;
            source <= capabilities.max_source_frames() && frames <= capabilities.max_output_frames()
        });
        if !fits {
            break;
        }
        stages = next_stages;
        stretch_stages = next;
    }
    Ok((stages, stretch_stages))
}

fn stage_plans(latency: ElasticLatency, stages: usize, stretch_stages: usize) -> [StagePlan; 3] {
    let history = latency.first();
    let warm = latency.second();
    let mut plans = [StagePlan::default(); 3];
    let mut pre_next = 0_usize;
    let mut post_next = 0_usize;
    for stage in (0..stages).rev() {
        let ratio = if stage < stretch_stages { 2 } else { 1 };
        let pre_out = pre_next.div_ceil(ratio) * ratio;
        let drop_out = pre_out - pre_next;
        let pre = pre_out / ratio + history;
        let post_tail = post_next / ratio;
        let mut stage_warm = warm / ratio;
        if stage > 0
            && stage - 1 < stretch_stages
            && !(history + stage_warm + post_tail).is_multiple_of(2)
        {
            stage_warm += 1;
        }
        let post = history + stage_warm + post_tail;
        let calls = (pre_out + post_next) / ratio;
        plans[stage] = StagePlan {
            calls,
            drop_out,
            post,
            pre,
            ratio,
            warm: stage_warm,
        };
        pre_next = pre;
        post_next = post;
    }
    plans
}

#[derive(Clone, Copy)]
struct SteppedWindow {
    frames: usize,
    pre: usize,
    start_output: usize,
    step: usize,
}

fn warm_stage<'a>(
    engine: &mut dyn ElasticEngine,
    input: &'a [f32],
    discarded: &mut SampleBuffer,
    plan: StagePlan,
) -> Result<(&'a [f32], usize), ElasticError> {
    let capabilities = engine.capabilities();
    let channels = capabilities.channels();
    let latency = capabilities.latency();
    let history = latency
        .first()
        .checked_mul(channels)
        .ok_or(ElasticError::SampleCountOverflow)?;
    let warm_in = plan
        .warm
        .checked_mul(channels)
        .ok_or(ElasticError::SampleCountOverflow)?;
    let warm_out = latency
        .second()
        .checked_mul(channels)
        .ok_or(ElasticError::SampleCountOverflow)?;
    resize_buffer(discarded, warm_out)?;
    let (history_input, future) = input.split_at(history);
    let (lookahead, future) = future.split_at(history);
    let (warm_input, source) = future.split_at(warm_in);
    engine.prime(
        ElasticRequest::new(plan.warm, latency.second())?,
        history_input,
        lookahead,
        warm_input,
        discarded,
    )?;
    Ok((source, channels))
}

fn prime_stage(
    engine: &mut dyn ElasticEngine,
    input: &[f32],
    buffers: (&mut SampleBuffer, &mut SampleBuffer),
    plan: StagePlan,
) -> Result<(), ElasticError> {
    let (output, discarded) = buffers;
    let (source, channels) = warm_stage(engine, input, discarded, plan)?;
    let step_out = plan
        .ratio
        .checked_mul(channels)
        .ok_or(ElasticError::SampleCountOverflow)?;
    let produced = plan
        .calls
        .checked_mul(step_out)
        .ok_or(ElasticError::SampleCountOverflow)?;
    let needed_in = plan
        .calls
        .checked_mul(channels)
        .ok_or(ElasticError::SampleCountOverflow)?;
    if needed_in > source.len() {
        return Err(ElasticError::PoolCapacity);
    }
    resize_buffer(output, produced)?;
    let request = ElasticRequest::new(1, plan.ratio)?;
    for (src, dst) in source[..needed_in]
        .chunks_exact(channels)
        .zip(output.chunks_exact_mut(step_out))
    {
        engine.process(request, src, dst)?;
    }
    let drop_samples = plan
        .drop_out
        .checked_mul(channels)
        .ok_or(ElasticError::SampleCountOverflow)?;
    if drop_samples > 0 {
        output.copy_within(drop_samples..produced, 0);
        output.truncate(produced - drop_samples);
    }
    Ok(())
}

fn sample_projected_frame(
    resident: &super::residency::SourceResidency,
    position: Option<Fraction>,
    next: Option<Fraction>,
    span: SourceSpan,
    terminal_source_end: Option<u64>,
    output: &mut [f32],
) -> Result<(), ElasticError> {
    let Some(position) = position else {
        output.fill(0.0);
        return Ok(());
    };
    let source = u64::try_from(position.numerator / position.denominator)
        .map_err(|_| ElasticError::SampleCountOverflow)?;
    if terminal_source_end.is_some_and(|end| source >= end) {
        output.fill(0.0);
        return Ok(());
    }
    let speed = if let Some(next) = next {
        next.sub(position)
            .and_then(Fraction::as_f64)
            .ok_or(ElasticError::SampleCountOverflow)?
    } else {
        span_speed(span, 0)?
    };
    super::super::source_sample::source_frame(
        resident,
        super::super::source_sample::split_position((position.numerator, position.denominator))?,
        speed,
        terminal_source_end,
        output,
    )
}

fn process_projection_followers(
    engines: &mut [Box<dyn ElasticEngine>; 2],
    factors: [f64; 3],
    stages: usize,
    first: &[f32],
    second: &mut [f32],
    output: &mut [f32],
) -> Result<(), ElasticError> {
    if stages == 2 {
        engines[0].process(ElasticRequest::new(1, 1)?, first, output)?;
    } else {
        engines[0].process(ElasticRequest::new(1, 1)?, first, second)?;
        engines[1].set_pitch(factors[2])?;
        engines[1].process(ElasticRequest::new(1, 1)?, second, output)?;
    }
    Ok(())
}

fn process_projected_frame(
    engine: &mut dyn ElasticEngine,
    projection: Option<&mut Projection>,
    factors: [f64; 3],
    stages: usize,
    input: &[f32],
    output: &mut [f32],
    channels: usize,
) -> Result<(), ElasticError> {
    if stages == 1 {
        engine.process(ElasticRequest::new(1, 1)?, input, output)?;
    } else {
        let projection = projection.ok_or(ElasticError::PoolCapacity)?;
        let [first, second] = &mut projection.buffers;
        resize_buffer(first, channels)?;
        resize_buffer(second, channels)?;
        engine.process(ElasticRequest::new(1, 1)?, input, first)?;
        projection.engines[0].set_pitch(factors[1])?;
        process_projection_followers(
            &mut projection.engines,
            factors,
            stages,
            first,
            second,
            output,
        )?;
        first.clear();
        second.clear();
    }
    Ok(())
}

fn prime_projection_followers(
    projection: &mut Projection,
    discarded: &mut SampleBuffer,
    plans: [StagePlan; 3],
    factors: [f64; 3],
) -> Result<(), ElasticError> {
    let [first, second] = &mut projection.buffers;
    if projection.stages > 1 {
        projection.engines[0].set_pitch(factors[1])?;
        prime_stage(
            projection.engines[0].as_mut(),
            first,
            (second, discarded),
            plans[1],
        )?;
    }
    if projection.stages > 2 {
        projection.engines[1].set_pitch(factors[2])?;
        prime_stage(
            projection.engines[1].as_mut(),
            second,
            (first, discarded),
            plans[2],
        )?;
    }
    projection.discard_output();
    Ok(())
}

fn process_stage_step(
    engine: &mut dyn ElasticEngine,
    counts: (usize, usize),
    channels: usize,
    io: (&[f32], &mut SampleBuffer),
) -> Result<(), ElasticError> {
    let (in_frames, out_frames) = counts;
    let (input, output) = io;
    let samples = out_frames
        .checked_mul(channels)
        .ok_or(ElasticError::SampleCountOverflow)?;
    resize_buffer(output, samples)?;
    engine.process(ElasticRequest::new(in_frames, out_frames)?, input, output)
}

fn process_projected_packet(
    engine: &mut dyn ElasticEngine,
    projection: &mut Projection,
    stage_spec: ([StagePlan; 3], [f64; 3], usize),
    input: &[f32],
) -> Result<(), ElasticError> {
    let (plans, factors, channels) = stage_spec;
    let [first, second] = &mut projection.buffers;
    let first_out = plans[0].ratio;
    match projection.stages {
        1 => {
            process_stage_step(engine, (1, first_out), channels, (input, first))?;
        }
        2 => {
            let second_out = first_out * plans[1].ratio;
            process_stage_step(engine, (1, first_out), channels, (input, second))?;
            projection.engines[0].set_pitch(factors[1])?;
            process_stage_step(
                projection.engines[0].as_mut(),
                (first_out, second_out),
                channels,
                (second, first),
            )?;
            second.clear();
        }
        _ => {
            let second_out = first_out * plans[1].ratio;
            let third_out = second_out * plans[2].ratio;
            process_stage_step(engine, (1, first_out), channels, (input, first))?;
            projection.engines[0].set_pitch(factors[1])?;
            process_stage_step(
                projection.engines[0].as_mut(),
                (first_out, second_out),
                channels,
                (first, second),
            )?;
            projection.engines[1].set_pitch(factors[2])?;
            process_stage_step(
                projection.engines[1].as_mut(),
                (second_out, third_out),
                channels,
                (second, first),
            )?;
            second.clear();
        }
    }
    projection.offset = 0;
    Ok(())
}

fn packet_speed(
    span: SourceSpan,
    affine_speed: Option<f64>,
    at: usize,
) -> Result<f64, ElasticError> {
    if let Some(speed) = affine_speed {
        return Ok(speed);
    }
    span_speed(
        span,
        u64::try_from(at).map_err(|_| ElasticError::SampleCountOverflow)?,
    )
}

impl<S: HasPool<f32>> WarpRenderer<S> {
    pub(super) fn projected_frontier_bound(
        &self,
        capabilities: ElasticCapabilities,
        frames: usize,
        cached: usize,
    ) -> Result<usize, crate::WarpRenderError> {
        let Some((_, maximum)) =
            self.native_projection_rates(capabilities, self.pitch_controls().keylock())?
        else {
            if self.current_pitch_engine && !self.keylocked_unity() && frames > cached {
                let (_, stretch_stages) = self.projection_cascade(capabilities)?;
                let packet = 1_usize << stretch_stages;
                return cached
                    .checked_add(
                        (frames - cached)
                            .div_ceil(packet)
                            .checked_mul(packet)
                            .ok_or(crate::WarpRenderError::InvalidSourceGeometry)?,
                    )
                    .ok_or(crate::WarpRenderError::InvalidSourceGeometry);
            }
            return Ok(frames.max(cached));
        };
        if frames > cached {
            frames
                .checked_add(
                    self.native_projection_packet(maximum, capabilities)?
                        .saturating_sub(1),
                )
                .ok_or(crate::WarpRenderError::InvalidSourceGeometry)
        } else {
            Ok(cached)
        }
    }

    pub(super) fn projected_cascade_lookahead(
        &self,
        capabilities: ElasticCapabilities,
    ) -> Result<usize, ElasticError> {
        let (stages, stretch_stages) = self.projection_cascade(capabilities)?;
        let plans = stage_plans(capabilities.latency(), stages, stretch_stages);
        plans[0]
            .post
            .checked_mul(1_usize << stretch_stages)
            .ok_or(ElasticError::SampleCountOverflow)
    }

    fn prepare_prime_source(
        &mut self,
        span: SourceSpan,
        plan: StagePlan,
        stretch_stages: usize,
    ) -> Result<(), ElasticError> {
        let from = i64::try_from(plan.pre)
            .map_err(|_| ElasticError::SampleCountOverflow)?
            .checked_neg()
            .ok_or(ElasticError::SampleCountOverflow)?;
        let count = plan
            .pre
            .checked_add(plan.post)
            .ok_or(ElasticError::SampleCountOverflow)?;
        if stretch_stages == 0 {
            self.project_source(span, from, count)
        } else {
            self.project_stepped(
                span,
                SteppedWindow {
                    frames: count,
                    pre: plan.pre,
                    start_output: 0,
                    step: 1_usize << stretch_stages,
                },
            )
        }
    }

    fn prepare_projected_output(
        &mut self,
        span: SourceSpan,
        lookahead: usize,
        channels: usize,
    ) -> Result<usize, ElasticError> {
        let frames = self.prepare_scratch_frames(span, channels)?;
        self.project_source(
            span,
            i64::try_from(lookahead).map_err(|_| ElasticError::SampleCountOverflow)?,
            frames,
        )?;
        Ok(frames)
    }

    fn prepare_projection_buffer(&mut self, frames: usize) -> Result<(), ElasticError> {
        let channels = usize::from(self.spec.channels());
        let count = frames
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let pending = self
            .pending_source
            .as_mut()
            .ok_or(ElasticError::PoolCapacity)?;
        resize_buffer(pending, count)
    }

    fn prime_projected(
        &mut self,
        span: SourceSpan,
        stages: usize,
        stretch_stages: usize,
    ) -> Result<(), ElasticError> {
        let capabilities = self
            .engine
            .as_ref()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .capabilities();
        let latency = capabilities.latency();
        if latency.first() == 0 || latency.second() == 0 {
            return Ok(());
        }
        let plans = stage_plans(latency, stages, stretch_stages);
        self.prepare_prime_source(span, plans[0], stretch_stages)?;
        let speed = self.mapped_frame_speed(span.start(), self.spec.sample_rate, 0)?;
        let packet = f64::from(1_u32 << stretch_stages);
        let factors = pitch_factors(self.target_pitch(speed) / (speed * packet), stages);
        self.apply_pitch(factors[0])?;
        self.prime_projected_stages(stages, plans, factors)?;
        self.clear_pending_source();
        self.active = true;
        Ok(())
    }

    fn prime_projected_stages(
        &mut self,
        stages: usize,
        plans: [StagePlan; 3],
        factors: [f64; 3],
    ) -> Result<(), ElasticError> {
        let input = self
            .pending_source
            .as_deref()
            .ok_or(ElasticError::PoolCapacity)?;
        let discarded = self
            .activation_scratch
            .as_mut()
            .ok_or(ElasticError::PoolCapacity)?;
        let engine = self
            .engine
            .as_mut()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?;
        let projection = self.projection.as_mut().ok_or(ElasticError::PoolCapacity)?;
        projection.stages = stages;
        projection.feed = None;
        projection.audible = None;
        projection.cached_span = None;
        prime_stage(
            engine.as_mut(),
            input,
            (&mut projection.buffers[0], discarded),
            plans[0],
        )?;
        prime_projection_followers(projection, discarded, plans, factors)
    }

    fn project_source(
        &mut self,
        span: SourceSpan,
        from: i64,
        frames: usize,
    ) -> Result<(), ElasticError> {
        self.prepare_projection_buffer(frames)?;
        let mut cursor = self.trajectory.clone();
        cursor.advance_by(
            span.start(),
            self.spec.sample_rate,
            from.max(0).unsigned_abs(),
        )?;
        self.residency.as_ref().ok_or(ElasticError::PoolCapacity)?;
        let mut first = 0;
        while first < frames {
            let offset = from
                .checked_add(i64::try_from(first).map_err(|_| ElasticError::SampleCountOverflow)?)
                .ok_or(ElasticError::SampleCountOverflow)?;
            let count = if offset < 0 {
                usize::try_from(offset.unsigned_abs())
                    .map_err(|_| ElasticError::SampleCountOverflow)?
                    .min(frames - first)
            } else {
                cursor.output_limit(frames - first)
            };
            let nominal = if offset < 0 {
                None
            } else {
                Some(cursor.span(span.start(), self.spec.sample_rate, count)?)
            };
            self.project_source_segment(span, offset, first..first + count, nominal)?;
            if let Some(nominal) = nominal {
                cursor.advance(nominal)?;
            }
            first += count;
        }
        Ok(())
    }
}

impl<S: HasPool<f32>> WarpRenderer<S> {
    fn project_source_segment(
        &mut self,
        span: SourceSpan,
        offset: i64,
        output: std::ops::Range<usize>,
        nominal: Option<SourceSpan>,
    ) -> Result<(), ElasticError> {
        let channels = usize::from(self.spec.channels());
        let resident = self.residency.as_ref().ok_or(ElasticError::PoolCapacity)?;
        if output.is_empty() {
            return Ok(());
        }
        let mut position = nominal
            .map(|nominal| {
                nominal
                    .source_ratio_at(0)
                    .ok_or(ElasticError::SampleCountOverflow)
            })
            .transpose()?;
        for (frame, output) in output.enumerate() {
            let frame_offset =
                i64::try_from(frame).map_err(|_| ElasticError::SampleCountOverflow)?;
            let offset = offset
                .checked_add(frame_offset)
                .ok_or(ElasticError::SampleCountOverflow)?;
            let frame = u64::try_from(frame).map_err(|_| ElasticError::SampleCountOverflow)?;
            let next = nominal
                .map(|nominal| {
                    nominal
                        .source_ratio_at(frame + 1)
                        .ok_or(ElasticError::SampleCountOverflow)
                })
                .transpose()?;
            let current = match nominal {
                Some(_) => position,
                None => resident.history_position(offset.unsigned_abs()),
            };
            let pending = self
                .pending_source
                .as_mut()
                .ok_or(ElasticError::PoolCapacity)?;
            let output = output * channels;
            sample_projected_frame(
                resident,
                current.map(fraction),
                next.map(fraction),
                span,
                self.terminal_source_end,
                &mut pending[output..output + channels],
            )?;
            position = next;
        }
        Ok(())
    }

    fn project_stepped(
        &mut self,
        span: SourceSpan,
        window: SteppedWindow,
    ) -> Result<(), ElasticError> {
        self.prepare_projection_buffer(window.frames)?;
        let channels = usize::from(self.spec.channels().max(1));
        let start_u64 =
            u64::try_from(window.start_output).map_err(|_| ElasticError::SampleCountOverflow)?;
        let step_u64 = u64::try_from(window.step).map_err(|_| ElasticError::SampleCountOverflow)?;
        let mut cursor = self.trajectory.clone();
        cursor.advance_by(span.start(), self.spec.sample_rate, start_u64)?;
        let mut position = fraction(cursor.at_offset(span.start(), self.spec.sample_rate, 0)?);
        let resident = self.residency.as_ref().ok_or(ElasticError::PoolCapacity)?;
        let pending = self
            .pending_source
            .as_mut()
            .ok_or(ElasticError::PoolCapacity)?;
        for (index, dst) in pending.chunks_exact_mut(channels).enumerate() {
            let (current, next) = if index < window.pre {
                let before = u64::try_from(window.pre - index)
                    .map_err(|_| ElasticError::SampleCountOverflow)?
                    .checked_mul(step_u64)
                    .ok_or(ElasticError::SampleCountOverflow)?;
                (
                    resident.history_position(before).map(fraction),
                    resident.history_position(before - step_u64).map(fraction),
                )
            } else {
                let current = position;
                cursor.advance_by(span.start(), self.spec.sample_rate, step_u64)?;
                let next = fraction(cursor.at_offset(span.start(), self.spec.sample_rate, 0)?);
                position = next;
                (Some(current), Some(next))
            };
            sample_projected_frame(resident, current, next, span, self.terminal_source_end, dst)?;
        }
        Ok(())
    }
}

impl<S: HasPool<f32>> WarpRenderer<S> {
    fn drain_projected_cache(
        &mut self,
        written: usize,
        frames: usize,
        channels: usize,
    ) -> Result<usize, ElasticError> {
        let projection = self.projection.as_mut().ok_or(ElasticError::PoolCapacity)?;
        let available = (projection.buffers[0].len() - projection.offset) / channels;
        if available == 0 {
            return Ok(written);
        }
        let take = available.min(frames - written);
        let samples = take * channels;
        let output = &projection.buffers[0][projection.offset..projection.offset + samples];
        self.scratch.as_mut().ok_or(ElasticError::PoolCapacity)?
            [written * channels..(written + take) * channels]
            .copy_from_slice(output);
        projection.offset += samples;
        if projection.offset == projection.buffers[0].len() {
            projection.buffers[0].clear();
            projection.offset = 0;
        }
        Ok(written + take)
    }

    fn prepare_scratch_frames(
        &mut self,
        span: SourceSpan,
        channels: usize,
    ) -> Result<usize, ElasticError> {
        let frames =
            usize::try_from(span.output_frames()).map_err(|_| ElasticError::SampleCountOverflow)?;
        let count = frames
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let scratch = self.scratch.as_mut().ok_or(ElasticError::PoolCapacity)?;
        resize_buffer(scratch, count)?;
        Ok(frames)
    }

    pub(in crate::render) fn render_projected(
        &mut self,
        span: SourceSpan,
    ) -> Result<(), ElasticError> {
        let capabilities = self
            .engine
            .as_ref()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .capabilities();
        if let Some((_, speed)) =
            self.native_projection_rates(capabilities, self.pitch_controls().keylock())?
        {
            return self.render_native_projection(span, speed);
        }
        let (stages, stretch_stages) = self.projection_cascade(capabilities)?;
        if !self.active {
            self.prime_projected(span, stages, stretch_stages)?;
        }
        if stretch_stages > 0 {
            let plans = stage_plans(capabilities.latency(), stages, stretch_stages);
            return self.render_projected_packets(span, stages, stretch_stages, plans);
        }
        self.render_projected_frames(span, capabilities, stages)
    }

    fn render_projected_frames(
        &mut self,
        span: SourceSpan,
        capabilities: ElasticCapabilities,
        stages: usize,
    ) -> Result<(), ElasticError> {
        let channels = usize::from(self.spec.channels());
        let latency = capabilities.latency();
        let lookahead = latency
            .first()
            .checked_add(latency.second())
            .and_then(|frames| frames.checked_mul(stages))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let frames = self.prepare_projected_output(span, lookahead, channels)?;
        let affine_speed = (frames != 0 && span.is_affine())
            .then(|| span_speed(span, 0))
            .transpose()?;
        let mut position = span.source_ratio_at(0).map(fraction);
        for frame in 0..frames {
            let speed = if let Some(speed) = affine_speed {
                speed
            } else {
                let next = u64::try_from(frame)
                    .ok()
                    .and_then(|frame| frame.checked_add(1))
                    .and_then(|frame| span.source_ratio_at(frame))
                    .map(fraction);
                let speed = position
                    .zip(next)
                    .and_then(|(position, next)| next.sub(position))
                    .and_then(Fraction::as_f64)
                    .ok_or(ElasticError::SampleCountOverflow)?;
                position = next;
                speed
            };
            self.render_projected_frame(speed, frame, channels, stages)?;
        }
        self.clear_pending_source();
        self.active = true;
        Ok(())
    }

    fn render_projected_frame(
        &mut self,
        speed: f64,
        frame: usize,
        channels: usize,
        stages: usize,
    ) -> Result<(), ElasticError> {
        let factors = pitch_factors(self.target_pitch(speed) / speed, stages);
        self.apply_pitch(factors[0])?;
        let input = self
            .pending_source
            .as_deref()
            .ok_or(ElasticError::PoolCapacity)?;
        let input = &input[frame * channels..(frame + 1) * channels];
        let scratch = self.scratch.as_mut().ok_or(ElasticError::PoolCapacity)?;
        let output = &mut scratch[frame * channels..(frame + 1) * channels];
        let engine = self
            .engine
            .as_mut()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?;
        process_projected_frame(
            engine.as_mut(),
            self.projection.as_mut(),
            factors,
            stages,
            input,
            output,
            channels,
        )?;
        Ok(())
    }
}

impl<S: HasPool<f32>> WarpRenderer<S> {
    fn render_projected_packet(
        &mut self,
        packet_index: usize,
        plans: [StagePlan; 3],
        factors: [f64; 3],
    ) -> Result<(), ElasticError> {
        self.apply_pitch(factors[0])?;
        let channels = usize::from(self.spec.channels());
        let input = self
            .pending_source
            .as_deref()
            .ok_or(ElasticError::PoolCapacity)?;
        let input = &input[packet_index * channels..(packet_index + 1) * channels];
        let engine = self
            .engine
            .as_mut()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?;
        let projection = self.projection.as_mut().ok_or(ElasticError::PoolCapacity)?;
        process_projected_packet(
            engine.as_mut(),
            projection,
            (plans, factors, channels),
            input,
        )
    }

    fn render_projected_packets(
        &mut self,
        span: SourceSpan,
        stages: usize,
        stretch_stages: usize,
        plans: [StagePlan; 3],
    ) -> Result<(), ElasticError> {
        let channels = usize::from(self.spec.channels());
        let frames = self.prepare_scratch_frames(span, channels)?;
        let emitted = self.drain_projected_cache(0, frames, channels)?;
        if emitted == frames {
            self.active = true;
            return Ok(());
        }
        let packet = 1_usize << stretch_stages;
        let packet_f64 = f64::from(1_u32 << stretch_stages);
        let start_output = plans[0]
            .post
            .checked_mul(packet)
            .and_then(|lookahead| lookahead.checked_add(emitted))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let packets = (frames - emitted).div_ceil(packet);
        self.project_stepped(
            span,
            SteppedWindow {
                frames: packets,
                pre: 0,
                start_output,
                step: packet,
            },
        )?;
        let affine_speed = span.is_affine().then(|| span_speed(span, 0)).transpose()?;
        let mut written = emitted;
        for index in 0..packets {
            let at = (emitted + index * packet).min(frames - 1);
            let speed = packet_speed(span, affine_speed, at)?;
            let factors = pitch_factors(self.target_pitch(speed) / (speed * packet_f64), stages);
            self.render_projected_packet(index, plans, factors)?;
            written = self.drain_projected_cache(written, frames, channels)?;
        }
        self.clear_pending_source();
        self.active = true;
        Ok(())
    }
}
