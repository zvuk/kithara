use std::{
    num::NonZeroUsize,
    ops::{DerefMut, Range},
};

use kithara_bufpool::{
    HasPool, PoolKey, PoolKeyWithLen, PoolRegion, PooledVec, SampleBuffer, VecKey,
};
use kithara_dsp::{
    filter::{Biquad, Coefficients, StatefulSample, TypedFilter},
    interp::{Interpolation, RateRamp, interpolate, interpolate_working},
    pcm::Store,
};
use kithara_sample::{Sample, SamplePolicy};
use num_traits::ToPrimitive;

use crate::{ResamplerBuildError, ResamplerError};

fn build_error(error: impl std::fmt::Display) -> ResamplerBuildError {
    ResamplerBuildError::BackendBuild {
        backend: "glide",
        detail: error.to_string(),
    }
}

#[doc(hidden)]
pub trait WindowFilter<W>: Send + 'static {
    fn new(channels: NonZeroUsize, frames: NonZeroUsize) -> Result<Self, ResamplerBuildError>
    where
        Self: Sized;

    fn copy_state(&mut self, source: &Self) -> Result<(), ResamplerError>;

    fn process<B: DerefMut<Target = [W]>>(
        &mut self,
        planes: &mut [B],
        range: Range<usize>,
    ) -> Result<(), ResamplerError>;

    fn retune(&mut self, coefficients: Coefficients<f64>) -> Result<(), ResamplerError>;
    fn settle(&mut self, levels: &[W]) -> Result<(), ResamplerError>;
}

impl WindowFilter<f32> for Biquad {
    fn new(channels: NonZeroUsize, _: NonZeroUsize) -> Result<Self, ResamplerBuildError> {
        Self::new(channels, NonZeroUsize::MIN).map_err(build_error)
    }

    fn process<B: DerefMut<Target = [f32]>>(
        &mut self,
        planes: &mut [B],
        range: Range<usize>,
    ) -> Result<(), ResamplerError> {
        self.process(planes, range).map_err(Into::into)
    }

    fn retune(&mut self, c: Coefficients<f64>) -> Result<(), ResamplerError> {
        self.retune(0, c).map_err(Into::into)
    }

    delegate::delegate! {
        to self {
            #[expr($.map_err(Into::into))]
            fn copy_state(&mut self, source: &Self) -> Result<(), ResamplerError>;
            #[expr($.map_err(Into::into))]
            fn settle(&mut self, levels: &[f32]) -> Result<(), ResamplerError>;
        }
    }
}

impl<T, P> WindowFilter<T::History> for TypedFilter<T, P>
where
    T: StatefulSample + Send,
    T::History: Send + 'static,
    T::Storage: Send,
    P: SamplePolicy<T> + Send,
{
    fn new(channels: NonZeroUsize, frames: NonZeroUsize) -> Result<Self, ResamplerBuildError> {
        Self::one_pole(channels, frames, 0.0).map_err(build_error)
    }

    fn process<B: DerefMut<Target = [T::History]>>(
        &mut self,
        planes: &mut [B],
        range: Range<usize>,
    ) -> Result<(), ResamplerError> {
        self.process_working(planes, range).map_err(Into::into)
    }

    delegate::delegate! {
        to self {
            #[expr($.map_err(Into::into))]
            fn copy_state(&mut self, source: &Self) -> Result<(), ResamplerError>;
            #[expr($.map_err(Into::into))]
            fn retune(&mut self, c: Coefficients<f64>) -> Result<(), ResamplerError>;
            #[expr($.map_err(Into::into))]
            #[call(settle_working)]
            fn settle(&mut self, levels: &[T::History]) -> Result<(), ResamplerError>;
        }
    }
}

/// Storage and arithmetic binding for native Glide processing.
#[doc(hidden)]
pub trait GlideSample: Copy + Send + Sync + 'static {
    type Filter: WindowFilter<Self::Working>;
    type Output: PoolKey<Buffer: DerefMut<Target = [Self]> + Send + 'static>;
    type Pool: PoolKeyWithLen<Buffer: DerefMut<Target = [Self::Working]> + Send + 'static>;
    type Position: Copy + Send + 'static;
    type Positions: PoolKeyWithLen<Buffer: DerefMut<Target = [Self::Position]> + Send + 'static>;
    type Working: Copy + Send + 'static;

    fn output_buffer<S: HasPool<Self::Output>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<<Self::Output as PoolKey>::Buffer, ResamplerBuildError>;

    fn passthrough(ratio: f64, tolerance: f64) -> bool;
    fn positions(ramp: RateRamp, at: (usize, f64), end: f64, dst: &mut [Self::Position]) -> usize;

    fn read(self) -> Result<Self::Working, ResamplerError>;

    fn render(
        method: Interpolation,
        window: &[Self::Working],
        positions: &[Self::Position],
        unity_phase: Option<f64>,
        output: &mut [Self],
    ) -> Result<(), ResamplerError>;

    fn supports_format<R: kithara_sample::SampleRepr>() -> bool;
}

impl GlideSample for f32 {
    type Filter = Biquad;
    type Output = f32;

    type Pool = f32;

    type Position = f32;
    type Positions = f32;
    type Working = f32;

    fn output_buffer<S: HasPool<f32>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<SampleBuffer, ResamplerBuildError> {
        Ok(pools.get_with_len::<f32>(frames)?)
    }

    fn passthrough(ratio: f64, tolerance: f64) -> bool {
        (ratio - 1.0).abs() <= tolerance
    }

    fn positions(ramp: RateRamp, start: (usize, f64), end: f64, output: &mut [f32]) -> usize {
        let base = start.0.to_f64().unwrap_or(0.0) + 1.0;
        let limit = if ramp.held() == Some(1.0) {
            end.next_up()
        } else {
            end
        };
        ramp.positions(base + start.1, limit, output)
    }

    fn read(self) -> Result<f32, ResamplerError> {
        Ok(self)
    }

    fn render(
        method: Interpolation,
        window: &[f32],
        positions: &[f32],
        _: Option<f64>,
        output: &mut [f32],
    ) -> Result<(), ResamplerError> {
        interpolate(method, window, positions, output)?;
        Ok(())
    }

    fn supports_format<R: kithara_sample::SampleRepr>() -> bool {
        std::any::TypeId::of::<R>() == std::any::TypeId::of::<f32>()
    }
}

impl<T, P> GlideSample for Sample<T, P>
where
    T: StatefulSample + Send + Sync,
    T::History: Send + Default + 'static,
    T::Storage: Send + Sync,
    P: SamplePolicy<T> + Send + Sync + 'static,
{
    type Filter = TypedFilter<T, P>;
    type Output = VecKey<Self, 8>;

    type Pool = VecKey<T::History, 8>;

    type Position = f64;
    type Positions = VecKey<f64, 8>;
    type Working = T::History;

    fn output_buffer<S: HasPool<Self::Output>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<PooledVec<Self, 8>, ResamplerBuildError> {
        let silence = Sample::silence().map_err(build_error)?;
        let mut buffer = pools.get::<Self::Output>();
        buffer.try_reserve(frames)?;
        buffer.try_extend(std::iter::repeat_n(silence, frames))?;
        Ok(buffer)
    }

    fn passthrough(ratio: f64, _: f64) -> bool {
        ratio == 1.0
    }

    fn positions(ramp: RateRamp, start: (usize, f64), end: f64, output: &mut [f64]) -> usize {
        let base = start.0.to_f64().unwrap_or(0.0) + 1.0;
        let unity = ramp.held() == Some(1.0);
        let start = if unity { base } else { base + start.1 };
        for (index, slot) in output.iter_mut().enumerate() {
            let position = start + ramp.offset(index);
            if !position.is_finite() || position >= end {
                return index;
            }
            *slot = position;
        }
        output.len()
    }

    fn read(self) -> Result<T::History, ResamplerError> {
        T::input(self).map_err(Into::into)
    }

    fn render(
        method: Interpolation,
        window: &[T::History],
        positions: &[Self::Position],
        unity_phase: Option<f64>,
        output: &mut [Self],
    ) -> Result<(), ResamplerError> {
        let (before, after) = method.padding();
        if positions.iter().any(|&p| {
            !(p >= f64::from(before) && p < window.len().to_f64().unwrap_or(0.0) - f64::from(after))
        }) {
            return Err(ResamplerError::InvalidBuffer {
                detail: "source position outside prepared window",
            });
        }
        for (&position, slot) in positions.iter().zip(output) {
            let base = position.to_usize().ok_or(ResamplerError::InvalidBuffer {
                detail: "source position exceeds usize",
            })?;
            let tap = |index: usize| window.get(index).copied().unwrap_or(T::ZERO);
            let taps = [base.wrapping_sub(1), base, base + 1, base + 2].map(tap);
            let phase = unity_phase.unwrap_or_else(|| position.fract());
            let value = interpolate_working::<T>(method, taps, phase)?;
            *slot = T::output(value, Store::Saturating)?;
        }
        Ok(())
    }

    fn supports_format<R: kithara_sample::SampleRepr>() -> bool {
        std::any::TypeId::of::<R>() == std::any::TypeId::of::<T>()
    }
}
