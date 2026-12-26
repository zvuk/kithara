use std::{
    num::NonZeroUsize,
    ops::{Deref, DerefMut},
};

use kithara_bufpool::{HasPool, PoolKey};
use kithara_dsp::{
    filter::{Coefficients, Errors, FilterError, Hertz, Type},
    interp::Interpolation,
};
use num_traits::cast::ToPrimitive;
use smallvec::SmallVec;

use super::sample::{GlideSample, WindowFilter};
use crate::{ResamplerBuildError, ResamplerError, ResamplerMode, ResamplerSettings};

type Buffer<K> = <K as PoolKey>::Buffer;

pub(in crate::glide) struct RenderRequest<'a, I, O> {
    pub(in crate::glide) input: &'a [I],
    pub(in crate::glide) output: &'a mut [O],
    pub(in crate::glide) filter_ratio: Option<f64>,
    pub(in crate::glide) unity_phase: Option<f64>,
    pub(in crate::glide) pending: usize,
    pub(in crate::glide) produced: usize,
    pub(in crate::glide) consumed: usize,
}

mod consts {
    pub(super) const CUTOFF_TO_NYQUIST: f64 = 0.9;
    pub(super) const LOW_PASS_Q: f64 = std::f64::consts::FRAC_1_SQRT_2;
}

/// Each scratch window is `[history | input | tail]`.
/// `tail` repeats the last input `after + 1` times.
/// This lets an exact span read its final positions inside the window.
/// The persistent filter advances only over consumed frames.
/// A lookahead copy filters the rest, keeping output chunk-independent.
#[derive(fieldwork::Fieldwork)]
pub(in crate::glide) struct GlideEngine<T: GlideSample = f32> {
    windows: SmallVec<[Buffer<T::Pool>; 8]>,
    positions: Buffer<T::Positions>,
    levels: Buffer<T::Pool>,
    history: Buffer<T::Pool>,
    filter: T::Filter,
    lookahead: T::Filter,
    candidate: T::Filter,
    output: SmallVec<[Buffer<T::Output>; 8]>,
    tuned: Option<Coefficients<f64>>,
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
    ) -> Result<Self, ResamplerBuildError>
    where
        S: HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
    {
        let pools = &settings.pools;
        let channels = settings.channels;
        let frames =
            NonZeroUsize::new(max_input_frames).ok_or(ResamplerBuildError::InvalidOptions {
                detail: "empty Glide window",
            })?;
        let max_output_frames =
            max_output_frames(max_input_frames, settings.options.max_ratio_adjustment);
        let positions = pools.get_with_len::<T::Positions>(max_output_frames)?;
        let levels = pools.get_with_len::<T::Pool>(channels.get())?;
        let history = pools.get_with_len::<T::Pool>(channels.get())?;
        let mut windows = SmallVec::new();
        let mut output = SmallVec::new();
        let window_len = max_input_frames
            .saturating_add(2)
            .saturating_add(usize::from(interpolation.padding().1));
        for _ in 0..channels.get() {
            windows.push(pools.get_with_len::<T::Pool>(window_len)?);
            output.push(T::output_buffer(pools, max_output_frames)?);
        }
        Ok(Self {
            windows,
            positions,
            levels,
            history,
            filter: T::Filter::new(channels, frames)?,
            lookahead: T::Filter::new(channels, frames)?,
            candidate: T::Filter::new(channels, frames)?,
            output,
            tuned: None,
            seeded: false,
            interpolation,
            sample_rate: sample_rate(settings.mode),
            max_input_frames,
            max_output_frames,
        })
    }

    fn filter_window(
        &mut self,
        ratio: f64,
        pending: usize,
        consumed: usize,
        end: usize,
    ) -> Result<Coefficients<f64>, ResamplerError> {
        let cutoff = low_pass_cutoff(self.sample_rate, ratio);
        let low_pass =
            low_pass_design(self.sample_rate, cutoff).map_err(|_| FilterError::Parameters)?;
        self.candidate.copy_state(&self.filter)?;
        let mut start = 1;
        if let Some(previous) = self.tuned.filter(|_| pending > 0) {
            start = pending.min(consumed).saturating_add(1);
            self.candidate.retune(previous)?;
            self.candidate.process(&mut self.windows[..], 1..start)?;
            if pending > consumed {
                return Ok(previous);
            }
        }
        self.candidate.retune(low_pass)?;
        self.lookahead.retune(low_pass)?;
        if self.tuned.is_none() {
            for (level, window) in self.levels.iter_mut().zip(&self.windows) {
                *level = window[0];
            }
            self.candidate.settle(&self.levels)?;
        }
        let split = consumed.saturating_add(1);
        self.candidate
            .process(&mut self.windows[..], start..split)?;
        self.lookahead.copy_state(&self.candidate)?;
        self.lookahead.process(&mut self.windows[..], split..end)?;
        Ok(low_pass)
    }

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
            return Err(ResamplerError::InvalidBuffer {
                detail: "output frame request exceeds preallocated position buffer",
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
            pending,
            unity_phase,
            produced,
            consumed,
        } = request;
        let frames = input.first().map_or(0, |channel| channel.deref().len());
        if frames > self.max_input_frames {
            return Err(ResamplerError::InvalidBuffer {
                detail: "input frame count exceeds preallocated source buffer",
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
        let tuned = filter_ratio
            .map(|rate| self.filter_window(rate, pending, consumed, end))
            .transpose()?;
        let tail = end.saturating_add(usize::from(self.interpolation.padding().1));
        for (window, target) in self.windows.iter_mut().zip(self.output.iter_mut()) {
            let last = window[frames];
            window[end..=tail].fill(last);
            T::render(
                self.interpolation,
                &window[..=tail],
                &self.positions[..produced],
                unity_phase,
                &mut target.deref_mut()[..produced],
            )?;
        }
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

fn low_pass_design(sample_rate: f64, cutoff: f64) -> Result<Coefficients<f64>, Errors> {
    Coefficients::from_params(
        Type::LowPass,
        Hertz::from_hz(sample_rate)?,
        Hertz::from_hz(cutoff)?,
        consts::LOW_PASS_Q,
    )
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
