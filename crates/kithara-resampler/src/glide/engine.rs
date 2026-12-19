use std::{
    num::NonZeroUsize,
    ops::{Deref, DerefMut},
};

use kithara_bufpool::HasPool;
use kithara_dsp::{
    filter::{Coefficients, Errors, FilterError, Hertz, Type},
    interp::Interpolation,
};
use num_traits::cast::ToPrimitive;
use smallvec::SmallVec;

use super::sample::{GlideSample, WindowFilter};
use crate::{ResamplerBuildError, ResamplerError, ResamplerMode, ResamplerSettings};

pub(in crate::glide) struct RenderRequest<'a, I, O> {
    pub(in crate::glide) input: &'a [I],
    pub(in crate::glide) output: &'a mut [O],
    /// Cutoff bound selected by the ratio command.
    pub(in crate::glide) filter_ratio: Option<f64>,
    pub(in crate::glide) produced: usize,
    pub(in crate::glide) consumed: usize,
}

mod consts {
    pub(super) const CUTOFF_TO_NYQUIST: f64 = 0.9;
    pub(super) const LOW_PASS_Q: f64 = std::f64::consts::FRAC_1_SQRT_2;
    pub(super) const INPUT_OP: &str = "glide input";
    pub(super) const POSITIONS_OP: &str = "glide positions";
}

/// Each scratch window is `[history | input | tail]`.
/// The separate history buffer commits only after every channel succeeds.
/// `tail` repeats the last input `after + 1` times.
/// This lets an exact span read its final positions inside the window.
/// The persistent filter advances only over consumed frames.
/// A lookahead copy filters the rest, keeping output chunk-independent.
#[derive(fieldwork::Fieldwork)]
pub(in crate::glide) struct GlideEngine<T: GlideSample = f32> {
    windows: SmallVec<[T::Buffer; 8]>,
    positions: Box<[T::Position]>,
    levels: T::Buffer,
    history: T::Buffer,
    filter: T::Filter,
    lookahead: T::Filter,
    candidate: T::Filter,
    output: Box<[Box<[T]>]>,
    tuned: Option<f64>,
    seeded: bool,
    interpolation: Interpolation,
    sample_rate: f64,
    max_input_frames: usize,
    #[field(get(copy, name = position_capacity, vis = "pub(in crate::glide)"))]
    max_output_frames: usize,
}

impl<T: GlideSample> GlideEngine<T> {
    pub(in crate::glide) fn new<S>(
        settings: &ResamplerSettings<S>,
        max_input_frames: usize,
        interpolation: Interpolation,
        _backend: &'static str,
    ) -> Result<Self, ResamplerBuildError>
    where
        S: HasPool<T::Pool>,
    {
        let pools = &settings.pools;
        let channels = settings.channels;
        let max_output_frames =
            max_output_frames(max_input_frames, settings.options.max_ratio_adjustment);
        let mut positions = Vec::new();
        positions
            .try_reserve_exact(max_output_frames)
            .map_err(|error| ResamplerBuildError::BackendBuild {
                backend: "glide",
                detail: error.to_string(),
            })?;
        positions.resize(max_output_frames, T::Position::default());
        let positions = positions.into_boxed_slice();
        let levels = T::buffer(pools, channels.get())?;
        let history = T::buffer(pools, channels.get())?;
        let mut windows = SmallVec::new();
        for _ in 0..channels.get() {
            let window_len = max_input_frames
                .saturating_add(2)
                .saturating_add(usize::from(interpolation.padding().1));
            windows.push(T::buffer(pools, window_len)?);
        }
        let silence = T::silence()?;
        Ok(Self {
            output: (0..channels.get())
                .map(|_| vec![silence; max_output_frames].into_boxed_slice())
                .collect(),
            windows,
            positions,
            levels,
            history,
            interpolation,
            max_input_frames,
            max_output_frames,
            filter: T::Filter::new(
                channels,
                NonZeroUsize::new(max_input_frames).ok_or(ResamplerBuildError::InvalidOptions {
                    detail: "empty Glide window",
                })?,
            )?,
            lookahead: T::Filter::new(
                channels,
                NonZeroUsize::new(max_input_frames).ok_or(ResamplerBuildError::InvalidOptions {
                    detail: "empty Glide window",
                })?,
            )?,
            candidate: T::Filter::new(
                channels,
                NonZeroUsize::new(max_input_frames).ok_or(ResamplerBuildError::InvalidOptions {
                    detail: "empty Glide window",
                })?,
            )?,
            tuned: None,
            seeded: false,
            sample_rate: sample_rate(settings.mode),
        })
    }

    pub(in crate::glide) const fn can_passthrough(&self) -> bool {
        self.tuned.is_none()
    }

    fn filter_window(
        &mut self,
        ratio: f64,
        consumed: usize,
        end: usize,
    ) -> Result<f64, ResamplerError> {
        let cutoff = low_pass_cutoff(self.sample_rate, ratio);
        let low_pass = low_pass_design(self.sample_rate, cutoff)
            .map_err(|_| filter_error(FilterError::Parameters))?;
        self.candidate.copy_state(&self.filter)?;
        self.candidate.retune(low_pass)?;
        self.lookahead.retune(low_pass)?;
        if self.tuned.is_none() {
            for (level, window) in self.levels.iter_mut().zip(&self.windows) {
                *level = window[0];
            }
            self.candidate.settle(&self.levels)?;
        }
        let split = consumed.saturating_add(1);
        self.candidate.process(&mut self.windows[..], 1..split)?;
        self.lookahead.copy_state(&self.candidate)?;
        self.lookahead.process(&mut self.windows[..], split..end)?;
        Ok(cutoff)
    }

    /// Keeps the history in step with an unfiltered passthrough block; the
    /// filter re-enters through `settle`.
    pub(in crate::glide) fn pass(
        &mut self,
        input: &[&[T]],
        produced: usize,
    ) -> Result<(), ResamplerError> {
        if let Some(last) = produced.checked_sub(1) {
            for (level, input) in self.levels.iter_mut().zip(input) {
                *level = input[last].read()?;
            }
            self.history.copy_from_slice(&self.levels);
        }
        self.tuned = None;
        self.seeded = true;
        Ok(())
    }

    pub(in crate::glide) fn positions_mut(
        &mut self,
        frames: usize,
    ) -> Result<&mut [T::Position], ResamplerError> {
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
        I: Deref<Target = [T]>,
        O: DerefMut<Target = [T]>,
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
        for ((window, source), &history) in
            self.windows.iter_mut().zip(input).zip(self.history.iter())
        {
            window[0] = history;
            if !self.seeded {
                if let Some(&first) = source.first() {
                    window[0] = first.read()?;
                }
            }
            for (slot, &sample) in window[1..end].iter_mut().zip(source.deref()) {
                *slot = sample.read()?;
            }
        }
        let tuned = match filter_ratio {
            Some(ratio) => Some(self.filter_window(ratio, consumed, end)?),
            None => None,
        };
        let tail = end.saturating_add(usize::from(self.interpolation.padding().1));
        for (window, target) in self.windows.iter_mut().zip(self.output.iter_mut()) {
            let last = window[frames];
            window[end..=tail].fill(last);
            T::render(
                self.interpolation,
                &window[..=tail],
                &self.positions[..produced],
                &mut target.deref_mut()[..produced],
            )?;
        }
        // Commit only after every channel and arithmetic operation succeeds.
        for (((window, target), rendered), history) in self
            .windows
            .iter()
            .zip(output.iter_mut())
            .zip(&self.output)
            .zip(self.history.iter_mut())
        {
            target[..produced].copy_from_slice(&rendered[..produced]);
            *history = window[consumed];
        }
        if tuned.is_some() {
            std::mem::swap(&mut self.filter, &mut self.candidate);
        }
        self.tuned = tuned;
        self.seeded = true;
        Ok(())
    }

    pub(in crate::glide) const fn reset(&mut self) {
        self.seeded = false;
        self.tuned = None;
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
        op: "glide anti-alias filter",
        detail: err.to_string(),
    }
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
