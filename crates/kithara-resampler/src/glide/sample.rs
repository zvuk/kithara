use std::{
    num::NonZeroUsize,
    ops::{DerefMut, Range},
};

use kithara_bufpool::{
    HasPool, PoolKey, PoolKeyWithLen, PoolRegion, PooledVec, SampleBuffer, VecKey,
};
use kithara_dsp::{
    filter::{Biquad, Coefficients, StatefulSample, TypedFilter},
    interp::{Interpolation, interpolate, interpolate_working},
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
pub trait WindowFilter<W>: Send + Sized + 'static {
    fn new(channels: NonZeroUsize, frames: NonZeroUsize) -> Result<Self, ResamplerBuildError>;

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

    fn retune(&mut self, c: Coefficients<f64>) -> Result<(), ResamplerError> {
        self.retune(0, c).map_err(Into::into)
    }

    delegate::delegate! {
        to self {
            #[expr($.map_err(Into::into))]
            fn copy_state(&mut self, source: &Self) -> Result<(), ResamplerError>;
            #[expr($.map_err(Into::into))]
            fn process<B: DerefMut<Target = [f32]>>(
                &mut self, planes: &mut [B], range: Range<usize>,
            ) -> Result<(), ResamplerError>;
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

    delegate::delegate! {
        to self {
            #[expr($.map_err(Into::into))]
            fn copy_state(&mut self, source: &Self) -> Result<(), ResamplerError>;
            #[expr($.map_err(Into::into))]
            #[call(process_working)]
            fn process<B: DerefMut<Target = [T::History]>>(
                &mut self, planes: &mut [B], range: Range<usize>,
            ) -> Result<(), ResamplerError>;
            #[expr($.map_err(Into::into))]
            fn retune(&mut self, c: Coefficients<f64>) -> Result<(), ResamplerError>;
            #[expr($.map_err(Into::into))]
            #[call(settle_working)]
            fn settle(&mut self, levels: &[T::History]) -> Result<(), ResamplerError>;
        }
    }
}

#[doc(hidden)]
pub trait ScratchKey: PoolKeyWithLen + Sized {
    fn prepare<S: HasPool<Self>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<Self::Buffer, ResamplerBuildError> {
        let mut buffer = pools.get_with_len::<Self>(frames)?;
        Self::trim(&mut buffer);
        Ok(buffer)
    }

    fn trim(buffer: &mut Self::Buffer);
}

impl<T: Clone + Default + Send + 'static> ScratchKey for VecKey<T, 8> {
    fn trim(buffer: &mut Self::Buffer) {
        buffer.shrink_to_fit();
    }
}

impl ScratchKey for f32 {
    fn trim(buffer: &mut Self::Buffer) {
        buffer.shrink_to_fit();
    }
}

/// Storage and arithmetic binding for native Glide processing.
#[doc(hidden)]
pub trait GlideSample: Copy + Send + Sync + 'static {
    type Filter: WindowFilter<Self::Working>;
    type Output: PoolKey<Buffer: DerefMut<Target = [Self]> + Send + 'static>;
    type Pool: ScratchKey<Buffer: DerefMut<Target = [Self::Working]> + Send + 'static>;
    type Position: Copy + Send + 'static;
    type Positions: ScratchKey<Buffer: DerefMut<Target = [Self::Position]> + Send + 'static>;
    type Working: Copy + Send + 'static;

    fn output_buffer<S: HasPool<Self::Output>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<<Self::Output as PoolKey>::Buffer, ResamplerBuildError>;

    fn passthrough(ratio: f64, tolerance: f64) -> bool;
    fn position(frame: usize, phase: f64) -> Self::Position;

    fn read(self) -> Result<Self::Working, ResamplerError>;

    fn render(
        method: Interpolation,
        window: &[Self::Working],
        positions: &[Self::Position],
        output: &mut [Self],
    ) -> Result<(), ResamplerError>;

    fn supports_format<R: kithara_sample::SampleRepr>() -> bool;
}

impl GlideSample for f32 {
    type Filter = Biquad;
    type Output = Self;

    type Pool = Self;

    type Position = Self;
    type Positions = Self;
    type Working = Self;

    fn output_buffer<S: HasPool<Self>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<SampleBuffer, ResamplerBuildError> {
        Self::prepare(pools, frames)
    }

    fn passthrough(ratio: f64, tolerance: f64) -> bool {
        (ratio - 1.0).abs() <= tolerance
    }

    fn position(frame: usize, phase: f64) -> Self::Position {
        (frame.to_f64().unwrap_or(0.0) + phase)
            .to_f32()
            .unwrap_or(0.0)
    }

    fn read(self) -> Result<Self, ResamplerError> {
        Ok(self)
    }

    fn render(
        method: Interpolation,
        window: &[Self],
        positions: &[Self],
        output: &mut [Self],
    ) -> Result<(), ResamplerError> {
        interpolate(method, window, positions, output)?;
        Ok(())
    }

    fn supports_format<R: kithara_sample::SampleRepr>() -> bool {
        std::any::TypeId::of::<R>() == std::any::TypeId::of::<Self>()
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

    type Position = (usize, f64);
    type Positions = VecKey<Self::Position, 8>;
    type Working = T::History;

    fn output_buffer<S: HasPool<Self::Output>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<PooledVec<Self, 8>, ResamplerBuildError> {
        let silence = Self::silence().map_err(build_error)?;
        let mut buffer = pools.get::<Self::Output>();
        buffer.try_reserve(frames)?;
        buffer.try_extend(std::iter::repeat_n(silence, frames))?;
        buffer.shrink_to_fit();
        Ok(buffer)
    }

    fn passthrough(ratio: f64, _: f64) -> bool {
        ratio == 1.0
    }

    fn position(frame: usize, phase: f64) -> Self::Position {
        (frame, phase)
    }

    fn read(self) -> Result<T::History, ResamplerError> {
        T::input(self).map_err(Into::into)
    }

    fn render(
        method: Interpolation,
        window: &[T::History],
        positions: &[Self::Position],
        output: &mut [Self],
    ) -> Result<(), ResamplerError> {
        let (before, after) = method.padding();
        let valid = usize::from(before)..window.len().saturating_sub(usize::from(after));
        for (&(base, phase), slot) in positions.iter().zip(output) {
            if !valid.contains(&base) {
                return Err(ResamplerError::InvalidBuffer {
                    detail: "source position outside prepared window",
                });
            }
            let tap = |index: usize| window.get(index).copied().unwrap_or(T::ZERO);
            let taps = [base.wrapping_sub(1), base, base + 1, base + 2].map(tap);
            let value = interpolate_working::<T>(method, taps, phase)?;
            *slot = T::output(value, Store::Saturating)?;
        }
        Ok(())
    }

    fn supports_format<R: kithara_sample::SampleRepr>() -> bool {
        std::any::TypeId::of::<R>() == std::any::TypeId::of::<T>()
    }
}
