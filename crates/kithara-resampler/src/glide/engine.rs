use std::{
    num::NonZeroUsize,
    ops::{Deref, DerefMut},
};

use kithara_bufpool::{HasPool, SampleBuffer};
use kithara_dsp::{
    filter::{Biquad, Coefficients, Errors, FilterError, Hertz, Type},
    interp::{InterpError, Interpolation, interpolate},
};
use num_traits::cast::ToPrimitive;
use smallvec::SmallVec;

use crate::{ResamplerBuildError, ResamplerError, ResamplerMode, ResamplerSettings};

pub(in crate::glide) struct RenderRequest<'a, I, O> {
    pub(in crate::glide) input: &'a [I],
    pub(in crate::glide) output: &'a mut [O],
    /// Peak rate of the block when the anti-alias filter runs.
    pub(in crate::glide) filter_ratio: Option<f64>,
    pub(in crate::glide) produced: usize,
    pub(in crate::glide) consumed: usize,
}

mod consts {
    pub(super) const CUTOFF_TO_NYQUIST: f64 = 0.9;
    pub(super) const LOW_PASS_Q: f64 = std::f64::consts::FRAC_1_SQRT_2;
    pub(super) const FILTER_OP: &str = "glide anti-alias filter";
    pub(super) const INPUT_OP: &str = "glide input";
    pub(super) const POSITIONS_OP: &str = "glide positions";
    pub(super) const INTERP_OP: &str = "glide interpolation";
}

/// Per channel the window is `[history | input | tail]`: history is the last
/// consumed frame, the tail repeats the last input frame `after + 1` times,
/// so an exact span reads its last positions inside the window. With the
/// filter on, the persistent filter advances over consumed frames only and a
/// lookahead copy filters the rest, so the output does not depend on how
/// the stream is chunked.
#[derive(fieldwork::Fieldwork)]
pub(in crate::glide) struct GlideEngine {
    windows: SmallVec<[SampleBuffer; 8]>,
    positions: SampleBuffer,
    levels: SampleBuffer,
    filter: Biquad,
    lookahead: Biquad,
    tuned: Option<f64>,
    seeded: bool,
    interpolation: Interpolation,
    sample_rate: f64,
    max_input_frames: usize,
    #[field(get(copy, name = position_capacity, vis = "pub(in crate::glide)"))]
    max_output_frames: usize,
}

impl GlideEngine {
    pub(in crate::glide) fn new<S>(
        settings: &ResamplerSettings<S>,
        max_input_frames: usize,
        interpolation: Interpolation,
        backend: &'static str,
    ) -> Result<Self, ResamplerBuildError>
    where
        S: HasPool<f32>,
    {
        let pools = &settings.pools;
        let channels = settings.channels;
        let max_output_frames =
            max_output_frames(max_input_frames, settings.options.max_ratio_adjustment);
        let mut positions = pools.get::<f32>();
        ensure_build_len(&mut positions, max_output_frames, backend)?;
        let mut levels = pools.get::<f32>();
        ensure_build_len(&mut levels, channels.get(), backend)?;
        let mut windows = SmallVec::new();
        for _ in 0..channels.get() {
            let mut window = pools.get::<f32>();
            let window_len = max_input_frames
                .saturating_add(2)
                .saturating_add(usize::from(interpolation.padding().1));
            ensure_build_len(&mut window, window_len, backend)?;
            window.fill(0.0);
            windows.push(window);
        }
        Ok(Self {
            windows,
            positions,
            levels,
            interpolation,
            max_input_frames,
            max_output_frames,
            filter: low_pass_filter(channels, backend)?,
            lookahead: low_pass_filter(channels, backend)?,
            tuned: None,
            seeded: false,
            sample_rate: sample_rate(settings.mode),
        })
    }

    fn filter_window(
        &mut self,
        ratio: f64,
        consumed: usize,
        end: usize,
    ) -> Result<(), ResamplerError> {
        self.tune(ratio)?;
        let split = consumed.saturating_add(1);
        self.filter
            .process(&mut self.windows[..], 1..split)
            .map_err(filter_error)?;
        self.lookahead
            .copy_state(&self.filter)
            .map_err(filter_error)?;
        self.lookahead
            .process(&mut self.windows[..], split..end)
            .map_err(filter_error)
    }

    /// Keeps the history in step with an unfiltered passthrough block; the
    /// filter re-enters through `settle`.
    pub(in crate::glide) fn pass(&mut self, input: &[&[f32]], produced: usize) {
        if let Some(last) = produced.checked_sub(1) {
            for (window, input) in self.windows.iter_mut().zip(input) {
                window[0] = input[last];
            }
        }
        self.tuned = None;
    }

    pub(in crate::glide) fn positions_mut(
        &mut self,
        frames: usize,
    ) -> Result<&mut [f32], ResamplerError> {
        if frames > self.max_output_frames {
            return Err(ResamplerError::Backend {
                op: consts::POSITIONS_OP,
                detail: "output frame request exceeds preallocated position buffer".into(),
            });
        }
        Ok(&mut self.positions[..frames])
    }

    pub(in crate::glide) fn render<I, O>(
        &mut self,
        request: RenderRequest<'_, I, O>,
    ) -> Result<(), ResamplerError>
    where
        I: Deref<Target = [f32]>,
        O: DerefMut<Target = [f32]>,
    {
        let RenderRequest {
            input,
            output,
            filter_ratio,
            produced,
            consumed,
        } = request;
        let frames = input.first().map_or(0, |channel| channel.deref().len());
        if frames > self.max_input_frames {
            return Err(ResamplerError::Backend {
                op: consts::INPUT_OP,
                detail: "input frame count exceeds preallocated source buffer".into(),
            });
        }
        let end = frames.saturating_add(1);
        for (window, source) in self.windows.iter_mut().zip(input) {
            window[1..end].copy_from_slice(source.deref());
        }
        match filter_ratio {
            Some(ratio) => self.filter_window(ratio, consumed, end)?,
            None => self.tuned = None,
        }
        let tail = end.saturating_add(usize::from(self.interpolation.padding().1));
        for (window, target) in self.windows.iter_mut().zip(output.iter_mut()) {
            let last = window[frames];
            window[end..=tail].fill(last);
            interpolate(
                self.interpolation,
                &window[..=tail],
                &self.positions[..produced],
                &mut target.deref_mut()[..produced],
            )
            .map_err(interp_error)?;
            if consumed > 0 {
                window[0] = window[consumed];
            }
        }
        Ok(())
    }

    pub(in crate::glide) const fn reset(&mut self) {
        self.seeded = false;
        self.tuned = None;
    }

    /// Starts the history at the first input frame of a fresh stream.
    pub(in crate::glide) fn seed<I: Deref<Target = [f32]>>(&mut self, input: &[I]) {
        if self.seeded {
            return;
        }
        for (window, input) in self.windows.iter_mut().zip(input) {
            window[0] = input.first().copied().unwrap_or(0.0);
        }
        self.seeded = true;
    }

    /// Retunes both filters when the cutoff moves; entering filtering
    /// settles the persistent filter on the history frame.
    fn tune(&mut self, ratio: f64) -> Result<(), ResamplerError> {
        let cutoff = low_pass_cutoff(self.sample_rate, ratio);
        if self.tuned == Some(cutoff) {
            return Ok(());
        }
        let low_pass = low_pass_design(self.sample_rate, cutoff)
            .map_err(|_| filter_error(FilterError::Parameters))?;
        self.filter.retune(0, low_pass).map_err(filter_error)?;
        self.lookahead.retune(0, low_pass).map_err(filter_error)?;
        if self.tuned.is_none() {
            let channels = self.windows.len();
            for (level, window) in self.levels.iter_mut().zip(&self.windows) {
                *level = window[0];
            }
            self.filter
                .settle(&self.levels[..channels])
                .map_err(filter_error)?;
        }
        self.tuned = Some(cutoff);
        Ok(())
    }
}

/// The RBJ low-pass at `cutoff` Hz with the anti-alias quality.
fn low_pass_design(sample_rate: f64, cutoff: f64) -> Result<Coefficients<f64>, Errors> {
    Coefficients::from_params(
        Type::LowPass,
        Hertz::from_hz(sample_rate)?,
        Hertz::from_hz(cutoff)?,
        consts::LOW_PASS_Q,
    )
}

fn filter_error(err: FilterError) -> ResamplerError {
    ResamplerError::Backend {
        op: consts::FILTER_OP,
        detail: err.to_string(),
    }
}

fn interp_error(err: InterpError) -> ResamplerError {
    ResamplerError::Backend {
        op: consts::INTERP_OP,
        detail: err.to_string(),
    }
}

fn low_pass_filter(
    channels: NonZeroUsize,
    backend: &'static str,
) -> Result<Biquad, ResamplerBuildError> {
    Biquad::new(channels, NonZeroUsize::MIN).map_err(|err| ResamplerBuildError::BackendBuild {
        backend,
        detail: err.to_string(),
    })
}

fn ensure_build_len(
    buffer: &mut SampleBuffer,
    frames: usize,
    backend: &'static str,
) -> Result<(), ResamplerBuildError> {
    buffer
        .ensure_len(frames)
        .map_err(|err| ResamplerBuildError::BackendBuild {
            backend,
            detail: err.to_string(),
        })?;
    buffer.shrink_to_fit();
    Ok(())
}

fn low_pass_cutoff(sample_rate: f64, ratio: f64) -> f64 {
    consts::CUTOFF_TO_NYQUIST * sample_rate / (2.0 * ratio.max(1.0))
}

fn max_output_frames(input_frames: usize, max_ratio_adjustment: f64) -> usize {
    let Some(input_frames) = input_frames.to_f64() else {
        return usize::MAX;
    };
    let frames = (input_frames * max_ratio_adjustment).ceil();
    frames.to_usize().unwrap_or(usize::MAX).saturating_add(2)
}

fn sample_rate(mode: ResamplerMode) -> f64 {
    match mode {
        ResamplerMode::FixedRatio {
            source_sample_rate, ..
        } => f64::from(source_sample_rate.get()),
        ResamplerMode::VariableRatio { sample_rate, .. } => f64::from(sample_rate.get()),
    }
}
