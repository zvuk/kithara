use std::{
    num::NonZeroUsize,
    ops::{Deref, DerefMut},
};

use kithara_bufpool::HasPool;
use kithara_dsp::interp::{Interpolation, RateRamp};
use num_traits::cast::ToPrimitive;

use super::{
    GlideConfig,
    engine::{GlideEngine, RenderRequest},
    sample::GlideSample,
};
use crate::{
    RatioGlide, Resampler, ResamplerBuildError, ResamplerCapabilities, ResamplerControl,
    ResamplerError, ResamplerMode, ResamplerOptions, ResamplerProcess, ResamplerSettings,
};

#[derive(Clone, Copy, Default)]
struct Cursor {
    position: f64,
    residual: f64,
    consumed: f64,
}

impl Cursor {
    fn advance(self, ramp: RateRamp, frames: usize) -> Self {
        let offset = ramp.offset(frames);
        let product_error = ramp.held().map_or(0.0, |rate| {
            rate.mul_add(frames.to_f64().unwrap_or(0.0), -offset)
        });
        let sum = self.position + offset;
        let step = sum - self.position;
        let error = (self.position - (sum - step)) + (offset - step);
        let correction = error + (self.residual + product_error);
        let position = sum + correction;
        Self {
            position,
            residual: correction - (position - sum),
            ..self
        }
    }

    fn local(self) -> f64 {
        (self.position - self.consumed + self.residual).max(0.0)
    }

    fn reached(self, ramp: RateRamp, span: f64) -> bool {
        self.local() + 1.0 >= span + 1.0
            || ramp
                .held()
                .is_some_and(|ratio| self.position / ratio >= (self.consumed + span) / ratio)
    }

    fn consumed(self, ramp: RateRamp, input_frames: usize, complete: bool) -> usize {
        if complete {
            return input_frames;
        }
        self.whole_frames(ramp).min(input_frames.saturating_sub(1))
    }

    fn whole_frames(self, ramp: RateRamp) -> usize {
        let whole = self.local().floor();
        let carry = self.reached(ramp, whole + 1.0);
        whole
            .to_usize()
            .unwrap_or(usize::MAX)
            .saturating_add(usize::from(carry))
    }
}

#[non_exhaustive]
pub struct GlideResampler<T: GlideSample = f32> {
    config: GlideConfig,
    engine: GlideEngine<T>,
    ramp: RateRamp,
    ramp_start: Cursor,
    progress: usize,
    channels: NonZeroUsize,
    mode: ResamplerMode,
    options: ResamplerOptions,
    cursor: Cursor,
    input_frames: usize,
    finished: bool,
}

impl<T: GlideSample> GlideResampler<T> {
    pub(super) fn new<S>(
        backend: &'static str,
        config: GlideConfig,
        settings: &ResamplerSettings<S>,
    ) -> Result<Self, ResamplerBuildError>
    where
        S: HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
    {
        let ratio = initial_ratio(settings.mode);
        validate_ratio_bounds(backend, settings.options, ratio)?;
        let ramp = initial_ramp(backend, settings.mode, settings.options, ratio)?;
        let input_frames = block_frames(settings.options.chunk_size, config.interpolation);
        let engine = GlideEngine::new(settings, input_frames, config.interpolation)?;
        Ok(Self {
            config,
            engine,
            ramp,
            ramp_start: Cursor::default(),
            progress: 0,
            channels: settings.channels,
            mode: settings.mode,
            options: settings.options,
            cursor: Cursor::default(),
            input_frames,
            finished: false,
        })
    }

    fn passthrough_skip(&self) -> Option<usize> {
        let ratio = self.ramp.held()?;
        let phase = self.cursor.local();
        if self.cursor.residual != 0.0 || phase.fract() != 0.0 {
            return None;
        }
        let skip = phase.to_usize()?;
        T::passthrough(ratio, self.options.passthrough_tolerance).then_some(skip)
    }

    fn output_ratio(&self) -> f64 {
        let ramp = self.ramp.after(self.progress);
        ramp.current().min(ramp.target())
    }

    fn cursor_after(&self, frames: usize) -> Cursor {
        if self.ramp.held().is_some() {
            return self.cursor.advance(self.ramp, frames);
        }
        let total = self.progress.saturating_add(frames);
        let mut cursor = self.ramp_start.advance(self.ramp, total);
        cursor.consumed = self.cursor.consumed;
        cursor
    }

    /// Render one exact source/output span without backend buffering.
    ///
    /// # Errors
    /// Returns [`ResamplerError`] when the planar shape or prepared limits do
    /// not match the requested span.
    pub fn process_exact_span<I, O>(
        &mut self,
        input: &[I],
        output: &mut [O],
    ) -> Result<(), ResamplerError>
    where
        I: Deref<Target = [T]>,
        O: DerefMut<Target = [T]>,
    {
        if self.finished {
            return Err(ResamplerError::InvalidBuffer {
                detail: "reset required after final Glide input",
            });
        }
        let input_frames = validate_input(input, self.channels.get())?;
        let output_frames = validate_output(output, self.channels.get())?;
        if input_frames == 0 || output_frames == 0 {
            return Err(ResamplerError::InvalidBuffer {
                detail: "exact Glide spans must be non-empty",
            });
        }
        if input_frames > self.input_frames || output_frames > self.engine.position_capacity() {
            return Err(ResamplerError::InvalidBuffer {
                detail: "exact Glide span exceeds prepared frame limits",
            });
        }
        let ratio = input_frames
            .to_f64()
            .and_then(|input| output_frames.to_f64().map(|output| input / output))
            .ok_or(ResamplerError::InvalidBuffer {
                detail: "exact Glide span ratio is not representable",
            })?;
        validate_runtime_ratio(self.options, ratio)?;
        let positions = self.engine.positions_mut(output_frames)?;
        let end = input_frames.saturating_add(2).to_f64().unwrap_or(0.0);
        if T::positions(RateRamp::hold(ratio), 1.0, end, positions) < output_frames {
            return Err(ResamplerError::InvalidBuffer {
                detail: "exact Glide source position is not representable",
            });
        }
        let within = T::passthrough(ratio, self.options.passthrough_tolerance);
        self.engine.render(RenderRequest {
            input,
            output,
            filter_ratio: (self.config.anti_alias && !within).then_some(ratio),
            pending: 0,
            produced: output_frames,
            consumed: input_frames,
        })?;
        self.ramp = RateRamp::hold(ratio);
        self.progress = 0;
        self.cursor = Cursor::default();
        Ok(())
    }

    fn render_interpolated(
        &mut self,
        input: &[&[T]],
        output: &mut [&mut [T]],
        input_frames: usize,
        output_capacity: usize,
        final_input: bool,
    ) -> Result<(usize, usize), ResamplerError> {
        let ramp = self.ramp.after(self.progress);
        let peak = self.ramp.current().max(self.ramp.target());
        let mut position_capacity = self.engine.position_capacity().min(output_capacity);
        let retune = self.config.anti_alias && peak.max(1.0) > ramp.target().max(1.0);
        if retune || T::passthrough(ramp.target(), self.options.passthrough_tolerance) {
            let remaining = usize::try_from(ramp.remaining()).unwrap_or(usize::MAX);
            if remaining > 0 {
                position_capacity = position_capacity.min(remaining);
            }
        }
        let positions = self.engine.positions_mut(position_capacity)?;
        let after = if final_input {
            0
        } else {
            usize::from(self.config.interpolation.padding().1)
        };
        let span = input_frames.saturating_sub(after).to_f64().unwrap_or(0.0);
        let mut produced = T::positions(ramp, self.cursor.local() + 1.0, span + 1.0, positions);
        while produced > 0 && self.cursor_after(produced - 1).reached(ramp, span) {
            produced -= 1;
        }
        let mut cursor = self.cursor_after(produced);
        let complete = final_input && cursor.reached(ramp, span);
        let consumed = cursor.consumed(ramp, input_frames, complete);
        if produced == 0 && consumed == 0 {
            return Ok((0, 0));
        }
        self.engine.render(RenderRequest {
            input,
            output,
            produced,
            consumed,
            filter_ratio: self.config.anti_alias.then_some(peak),
            pending: self.cursor.whole_frames(ramp),
        })?;
        cursor.consumed += consumed.to_f64().unwrap_or(0.0);
        self.cursor = if complete { Cursor::default() } else { cursor };
        if let Some(held) = ramp.after(produced).held() {
            self.ramp = RateRamp::hold(held);
            self.progress = 0;
        } else {
            self.progress = self.progress.saturating_add(produced);
        }
        Ok((consumed, produced))
    }

    fn process_block(
        &mut self,
        input: &[&[T]],
        output: &mut [&mut [T]],
        final_input: bool,
    ) -> Result<ResamplerProcess, ResamplerError> {
        if self.finished {
            return Err(ResamplerError::InvalidBuffer {
                detail: "reset required after final Glide input",
            });
        }
        let input_frames = validate_input(input, self.channels.get())?;
        let output_capacity = validate_output(output, self.channels.get())?;
        if input_frames == 0 || output_capacity == 0 {
            return Ok(ResamplerProcess::new(0, 0));
        }
        if input_frames > self.input_frames {
            return Err(ResamplerError::InvalidBuffer {
                detail: "Glide source exceeds prepared frame limit",
            });
        }
        let (consumed, produced) = if let Some(skip) = self.passthrough_skip() {
            let skip = skip.min(input_frames);
            let frames = input_frames.saturating_sub(skip).min(output_capacity);
            let end = skip.saturating_add(frames);
            self.engine.pass(input, end)?;
            for (dst, src) in output.iter_mut().zip(input).take(self.channels.get()) {
                dst[..frames].copy_from_slice(&src[skip..end]);
            }
            self.cursor.consumed += skip.to_f64().unwrap_or(0.0);
            (end, frames)
        } else {
            self.render_interpolated(input, output, input_frames, output_capacity, final_input)?
        };
        self.finished = final_input && consumed == input_frames;
        Ok(ResamplerProcess::new(consumed, produced))
    }
}

impl<T: GlideSample> Resampler<T> for GlideResampler<T> {
    fn capabilities(&self) -> ResamplerCapabilities {
        ResamplerCapabilities::FIXED_RATIO
            | ResamplerCapabilities::VARIABLE_RATIO
            | ResamplerCapabilities::RATIO_GLIDE
            | ResamplerCapabilities::REALTIME_SAFE
            | ResamplerCapabilities::STANDALONE
    }

    fn channels(&self) -> NonZeroUsize {
        self.channels
    }

    fn control_mut(&mut self) -> Option<&mut dyn ResamplerControl<T>> {
        Some(self)
    }

    fn input_frames_max(&self) -> usize {
        self.input_frames
    }

    fn input_frames_next(&self) -> usize {
        self.input_frames
    }

    fn mode(&self) -> ResamplerMode {
        self.mode
    }

    fn output_frames_for_input(&self, input_frames: usize) -> usize {
        frames_for_ratio(input_frames, self.output_ratio())
    }

    fn output_frames_max(&self) -> usize {
        self.output_frames_next()
    }

    fn output_frames_next(&self) -> usize {
        self.output_frames_for_input(self.input_frames)
            .saturating_add(2)
    }

    fn process_into_buffer(
        &mut self,
        input: &[&[T]],
        output: &mut [&mut [T]],
    ) -> Result<ResamplerProcess, ResamplerError> {
        self.process_block(input, output, false)
    }
    fn flush_into_buffer(
        &mut self,
        input: &[&[T]],
        output: &mut [&mut [T]],
    ) -> Result<ResamplerProcess, ResamplerError> {
        self.process_block(input, output, true)
    }

    fn reset(&mut self) {
        let ratio = initial_ratio(self.mode);
        self.ramp = match self.mode {
            ResamplerMode::VariableRatio {
                glide: Some(glide), ..
            } => RateRamp::new(ratio, glide.target_ratio, glide.frames),
            _ => RateRamp::hold(ratio),
        };
        self.progress = 0;
        self.ramp_start = Cursor::default();
        self.engine.reset();
        self.cursor = Cursor::default();
        self.finished = false;
    }
}

impl<T: GlideSample> ResamplerControl<T> for GlideResampler<T> {
    fn glide_ratio(&mut self, glide: RatioGlide) -> Result<(), ResamplerError> {
        validate_runtime_ratio(self.options, glide.target_ratio)?;
        let current = self.ramp.after(self.progress).current();
        self.ramp = RateRamp::new(current, glide.target_ratio, glide.frames);
        self.ramp_start = self.cursor;
        self.progress = 0;
        Ok(())
    }

    fn set_ratio(&mut self, ratio: f64) -> Result<(), ResamplerError> {
        validate_runtime_ratio(self.options, ratio)?;
        self.ramp = RateRamp::hold(ratio);
        self.progress = 0;
        Ok(())
    }
}

/// Frames of one buffered block: `chunk_size`, but at least one more than the
/// interpolation reads past a position. In a shorter block no position can
/// sample, so the block would never be taken.
fn block_frames(chunk_size: usize, interpolation: Interpolation) -> usize {
    chunk_size.max(usize::from(interpolation.padding().1).saturating_add(1))
}

fn frames_for_ratio(input_frames: usize, ratio: f64) -> usize {
    let Some(input_frames) = input_frames.to_f64() else {
        return usize::MAX;
    };
    crate::traits::ceil_to_frames(input_frames / ratio)
}

fn initial_ramp(
    backend: &'static str,
    mode: ResamplerMode,
    options: ResamplerOptions,
    initial_ratio: f64,
) -> Result<RateRamp, ResamplerBuildError> {
    let ResamplerMode::VariableRatio {
        glide: Some(glide), ..
    } = mode
    else {
        return Ok(RateRamp::hold(initial_ratio));
    };
    validate_ratio_bounds(backend, options, glide.target_ratio)?;
    Ok(RateRamp::new(
        initial_ratio,
        glide.target_ratio,
        glide.frames,
    ))
}

fn initial_ratio(mode: ResamplerMode) -> f64 {
    match mode {
        ResamplerMode::FixedRatio {
            source_sample_rate,
            target_sample_rate,
        } => f64::from(source_sample_rate.get()) / f64::from(target_sample_rate.get()),
        ResamplerMode::VariableRatio { initial_ratio, .. } => initial_ratio,
    }
}

fn validate_input<T, I: Deref<Target = [T]>>(
    input: &[I],
    channels: usize,
) -> Result<usize, ResamplerError> {
    validate_buffer(
        input,
        channels,
        "not enough input channels for glide resampler",
        "input channels must have equal frame counts",
    )
}

fn validate_output<T, O: Deref<Target = [T]>>(
    output: &[O],
    channels: usize,
) -> Result<usize, ResamplerError> {
    validate_buffer(
        output,
        channels,
        "not enough output channels for glide resampler",
        "output channels must have equal frame counts",
    )
}

fn validate_buffer<T, B: Deref<Target = [T]>>(
    planes: &[B],
    channels: usize,
    short_detail: &'static str,
    mismatch_detail: &'static str,
) -> Result<usize, ResamplerError> {
    if planes.len() < channels {
        return Err(ResamplerError::InvalidBuffer {
            detail: short_detail,
        });
    }
    let frames = planes[0].deref().len();
    if planes
        .iter()
        .take(channels)
        .any(|channel| channel.deref().len() != frames)
    {
        return Err(ResamplerError::InvalidBuffer {
            detail: mismatch_detail,
        });
    }
    Ok(frames)
}

fn validate_ratio_bounds(
    backend: &'static str,
    options: ResamplerOptions,
    ratio: f64,
) -> Result<(), ResamplerBuildError> {
    if !ratio.is_finite() || ratio <= 0.0 {
        return Err(ResamplerBuildError::InvalidRatio {
            ratio,
            resource: "glide",
        });
    }
    if validate_runtime_ratio(options, ratio).is_err() {
        return Err(ResamplerBuildError::BackendBuild {
            backend,
            detail: "glide ratio exceeds configured max_ratio_adjustment".into(),
        });
    }
    Ok(())
}

fn validate_runtime_ratio(options: ResamplerOptions, ratio: f64) -> Result<(), ResamplerError> {
    let max = options.max_ratio_adjustment;
    if !(max.recip()..=max).contains(&ratio) {
        return Err(ResamplerError::InvalidRatio(ratio));
    }
    Ok(())
}
