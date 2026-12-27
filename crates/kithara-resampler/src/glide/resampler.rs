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

#[derive(Clone, Copy)]
struct Cursor {
    ramp: RateRamp,
    origin: (usize, f64),
    consumed: u64,
    progress: u64,
}

impl Cursor {
    fn new(origin: (usize, f64), ramp: RateRamp) -> Self {
        Self {
            origin,
            ramp,
            consumed: 0,
            progress: 0,
        }
    }

    fn active(self) -> RateRamp {
        self.ramp
            .after(self.progress.to_usize().unwrap_or(usize::MAX))
    }

    fn at(self, frames: usize) -> (usize, f64) {
        let total = self.progress + frames.to_u64().unwrap_or(0);
        let count = self.ramp.remaining();
        let rate = self.ramp.target();
        let steps = total.min(u64::from(count));
        let held = total - steps;
        let from = self.ramp.current();
        let k = steps.to_f64().unwrap_or(0.0);
        let offset = if steps < 2 {
            k * from
        } else {
            let n = f64::from(count);
            let pairs = k * (k - 1.0) * 0.5;
            ((k * n - pairs) * from + pairs * rate) / n
        };
        let start = self.origin.1 + offset;
        let (position, advance) = if rate == 1.0 {
            (start, held)
        } else {
            (start + held.to_f64().unwrap_or(0.0) * rate, 0)
        };
        let next = position.next_down().ceil().max(position.floor());
        let aligned = position + 1.0 >= next + 1.0 || (held > 0 && position / rate >= next / rate);
        let position = if aligned { next } else { position };
        let whole = self.origin.0.to_u64().unwrap_or(0) + advance + position.to_u64().unwrap_or(0);
        let pending = whole.saturating_sub(self.consumed);
        (pending.to_usize().unwrap_or(usize::MAX), position.fract())
    }

    fn positions<T: GlideSample>(self, span: usize, output: &mut [T::Position]) -> usize {
        for (i, dst) in output.chunks_exact_mut(T::POSITION_WIDTH).enumerate() {
            let (frame, phase) = self.at(i);
            if frame >= span {
                return i;
            }
            T::position(dst, frame + 1, phase);
        }
        output.len() / T::POSITION_WIDTH
    }
}

#[non_exhaustive]
pub struct GlideResampler<T: GlideSample = f32> {
    config: GlideConfig,
    engine: GlideEngine<T>,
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
            channels: settings.channels,
            mode: settings.mode,
            options: settings.options,
            cursor: Cursor::new((0, 0.0), ramp),
            input_frames,
            finished: false,
        })
    }

    fn output_ratio(&self) -> f64 {
        let ramp = self.cursor.active();
        ramp.current().min(ramp.target())
    }

    fn passthrough_skip(&self) -> Option<usize> {
        if self.cursor.progress != u64::from(self.cursor.ramp.remaining()) {
            return None;
        }
        let ratio = self.cursor.ramp.target();
        let (skip, phase) = self.cursor.at(0);
        (phase == 0.0 && T::passthrough(ratio, self.options.passthrough_tolerance)).then_some(skip)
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
        let pass = self.passthrough_skip();
        let (consumed, produced) = if let Some(skip) = pass.filter(|&n| n < input_frames) {
            let frames = (input_frames - skip).min(output_capacity);
            let end = skip + frames;
            self.engine.pass(input, end)?;
            let channels = self.channels.get();
            for (dst, src) in output[..channels].iter_mut().zip(&input[..channels]) {
                dst[..frames].copy_from_slice(&src[skip..end]);
            }
            self.cursor.consumed += skip.to_u64().unwrap_or(0);
            (end, frames)
        } else {
            let retain = !final_input && pass.is_none();
            self.render_interpolated(input, output, input_frames, output_capacity, retain)?
        };
        self.finished = final_input && consumed == input_frames;
        Ok(ResamplerProcess::new(consumed, produced))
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
        let positions = self.engine.positions_mut(output_frames);
        let cursor = Cursor::new((0, 0.0), RateRamp::hold(ratio));
        if cursor.positions::<T>(input_frames.saturating_add(1), positions) < output_frames {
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
        self.cursor = cursor;
        Ok(())
    }

    fn render_interpolated(
        &mut self,
        input: &[&[T]],
        output: &mut [&mut [T]],
        input_frames: usize,
        output_capacity: usize,
        retain: bool,
    ) -> Result<(usize, usize), ResamplerError> {
        let ramp = self.cursor.active();
        let peak = self.cursor.ramp.current().max(ramp.target());
        let peak = ramp.held().unwrap_or(peak);
        let mut position_capacity = self.engine.position_capacity().min(output_capacity);
        let retune = self.config.anti_alias && peak.max(1.0) > ramp.target().max(1.0);
        let bypass = T::passthrough(ramp.target(), self.options.passthrough_tolerance);
        if ramp.remaining() > 0 && (retune || bypass) {
            position_capacity =
                position_capacity.min(ramp.remaining().to_usize().unwrap_or(usize::MAX));
        }
        let positions = self.engine.positions_mut(position_capacity);
        let padding = usize::from(self.config.interpolation.padding().1);
        let span = input_frames.saturating_sub(if retain { padding } else { 0 });
        let produced = self.cursor.positions::<T>(span, positions);
        let limit = input_frames.saturating_sub(usize::from(retain));
        let consumed = self.cursor.at(produced).0.min(limit);
        if produced == 0 && consumed == 0 {
            return Ok((0, 0));
        }
        self.engine.render(RenderRequest {
            input,
            output,
            produced,
            consumed,
            filter_ratio: self.config.anti_alias.then_some(peak),
            pending: self.cursor.at(0).0,
        })?;
        self.cursor.consumed += consumed.to_u64().unwrap_or(0);
        self.cursor.progress += produced.to_u64().unwrap_or(0);
        Ok((consumed, produced))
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

    fn flush_into_buffer(
        &mut self,
        input: &[&[T]],
        output: &mut [&mut [T]],
    ) -> Result<ResamplerProcess, ResamplerError> {
        self.process_block(input, output, true)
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

    fn reset(&mut self) {
        let ramp = initial_ramp("glide", self.mode, self.options, initial_ratio(self.mode))
            .expect("Glide construction validated the initial ramp");
        self.engine.reset();
        self.cursor = Cursor::new((0, 0.0), ramp);
        self.finished = false;
    }
}

impl<T: GlideSample> ResamplerControl<T> for GlideResampler<T> {
    fn glide_ratio(&mut self, glide: RatioGlide) -> Result<(), ResamplerError> {
        validate_runtime_ratio(self.options, glide.target_ratio)?;
        let current = self.cursor.active().current();
        let ramp = RateRamp::new(current, glide.target_ratio, glide.frames);
        self.cursor = Cursor::new(self.cursor.at(0), ramp);
        Ok(())
    }

    fn set_ratio(&mut self, ratio: f64) -> Result<(), ResamplerError> {
        validate_runtime_ratio(self.options, ratio)?;
        self.cursor = Cursor::new(self.cursor.at(0), RateRamp::hold(ratio));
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
