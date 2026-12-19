use std::{
    num::NonZeroUsize,
    ops::{DerefMut, Range},
};

use kithara_bufpool::{HasPool, PoolKey, PoolRegion, PooledVec, SampleBuffer, VecKey};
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

fn process_error(error: impl std::fmt::Display) -> ResamplerError {
    ResamplerError::Backend {
        op: "glide arithmetic",
        detail: error.to_string(),
    }
}

/// Prepared filter over the resampler's unpacked source window.
#[doc(hidden)]
pub trait WindowFilter<W>: Send + 'static {
    fn new(channels: NonZeroUsize, frames: NonZeroUsize) -> Result<Self, ResamplerBuildError>
    where
        Self: Sized;
    fn process<B: DerefMut<Target = [W]>>(
        &mut self,
        planes: &mut [B],
        range: Range<usize>,
    ) -> Result<(), ResamplerError>;
    fn copy_state(&mut self, source: &Self) -> Result<(), ResamplerError>;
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
        self.process(planes, range).map_err(process_error)
    }
    fn copy_state(&mut self, source: &Self) -> Result<(), ResamplerError> {
        self.copy_state(source).map_err(process_error)
    }
    fn retune(&mut self, c: Coefficients<f64>) -> Result<(), ResamplerError> {
        self.retune(0, c).map_err(process_error)
    }
    fn settle(&mut self, levels: &[f32]) -> Result<(), ResamplerError> {
        self.settle(levels).map_err(process_error)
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
        self.process_working(planes, range).map_err(process_error)
    }
    fn copy_state(&mut self, source: &Self) -> Result<(), ResamplerError> {
        self.copy_state(source).map_err(process_error)
    }
    fn retune(&mut self, c: Coefficients<f64>) -> Result<(), ResamplerError> {
        self.retune(c).map_err(process_error)
    }
    fn settle(&mut self, levels: &[T::History]) -> Result<(), ResamplerError> {
        self.settle_working(levels).map_err(process_error)
    }
}

/// Storage and arithmetic binding for native Glide processing.
/// Raw `f32` keeps its existing route. Typed samples use unpacked history.
#[doc(hidden)]
pub trait GlideSample: Copy + Send + Sync + 'static {
    type Working: Copy + Send + 'static;
    type Position: Copy + Default + Send + 'static;
    fn positions(ramp: RateRamp, start: f64, end: f64, output: &mut [Self::Position]) -> usize;
    type Pool: PoolKey;
    type Buffer: DerefMut<Target = [Self::Working]> + Send + 'static;
    type Filter: WindowFilter<Self::Working>;
    fn passthrough(ratio: f64, tolerance: f64) -> bool;
    fn supports_format<R: kithara_sample::SampleRepr>() -> bool;
    fn buffer<S: HasPool<Self::Pool>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<Self::Buffer, ResamplerBuildError>;
    fn silence() -> Result<Self, ResamplerBuildError>;
    fn read(self) -> Result<Self::Working, ResamplerError>;
    fn render(
        method: Interpolation,
        window: &[Self::Working],
        positions: &[Self::Position],
        output: &mut [Self],
    ) -> Result<(), ResamplerError>;
}

impl GlideSample for f32 {
    type Working = f32;
    type Position = f32;
    fn positions(ramp: RateRamp, start: f64, end: f64, output: &mut [f32]) -> usize {
        ramp.positions(start, end, output)
    }
    type Pool = f32;
    type Buffer = SampleBuffer;
    type Filter = Biquad;
    fn passthrough(ratio: f64, tolerance: f64) -> bool {
        (ratio - 1.0).abs() <= tolerance
    }
    fn supports_format<R: kithara_sample::SampleRepr>() -> bool {
        std::any::TypeId::of::<R>() == std::any::TypeId::of::<f32>()
    }
    fn buffer<S: HasPool<f32>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<SampleBuffer, ResamplerBuildError> {
        let mut buffer = pools.get::<f32>();
        buffer.ensure_len(frames).map_err(build_error)?;
        buffer.shrink_to_fit();
        buffer.fill(0.0);
        Ok(buffer)
    }
    fn silence() -> Result<Self, ResamplerBuildError> {
        Ok(0.0)
    }
    fn read(self) -> Result<f32, ResamplerError> {
        Ok(self)
    }
    fn render(
        method: Interpolation,
        window: &[f32],
        positions: &[f32],
        output: &mut [f32],
    ) -> Result<(), ResamplerError> {
        interpolate(method, window, positions, output).map_err(process_error)?;
        Ok(())
    }
}

impl<T, P> GlideSample for Sample<T, P>
where
    T: StatefulSample + Send + Sync,
    T::History: Send + Default + 'static,
    T::Storage: Send + Sync,
    P: SamplePolicy<T> + Send + Sync + 'static,
{
    type Working = T::History;
    type Position = f64;
    fn positions(ramp: RateRamp, start: f64, end: f64, output: &mut [f64]) -> usize {
        let mut written = 0;
        for (index, slot) in output.iter_mut().enumerate() {
            let position = start + ramp.offset(index);
            if !position.is_finite() || position >= end {
                break;
            }
            *slot = position;
            written += 1;
        }
        written
    }
    type Pool = VecKey<T::History, 8>;
    type Buffer = PooledVec<T::History, 8>;
    type Filter = TypedFilter<T, P>;
    fn passthrough(ratio: f64, _: f64) -> bool {
        ratio == 1.0
    }
    fn supports_format<R: kithara_sample::SampleRepr>() -> bool {
        std::any::TypeId::of::<R>() == std::any::TypeId::of::<T>()
    }
    fn buffer<S: HasPool<Self::Pool>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<Self::Buffer, ResamplerBuildError> {
        let mut buffer = pools.get::<Self::Pool>();
        buffer.ensure_len(frames).map_err(build_error)?;
        buffer.fill(T::ZERO);
        Ok(buffer)
    }
    fn silence() -> Result<Self, ResamplerBuildError> {
        Sample::silence().map_err(build_error)
    }
    fn read(self) -> Result<T::History, ResamplerError> {
        T::input(self).map_err(process_error)
    }
    fn render(
        method: Interpolation,
        window: &[T::History],
        positions: &[Self::Position],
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
            let base = position
                .floor()
                .to_usize()
                .ok_or(ResamplerError::InvalidBuffer {
                    detail: "source position exceeds usize",
                })?;
            let tap = |index: usize| window.get(index).copied().unwrap_or(T::ZERO);
            let taps = [
                tap(base.wrapping_sub(1)),
                tap(base),
                tap(base + 1),
                tap(base + 2),
            ];
            let value =
                interpolate_working::<T>(method, taps, position.fract()).map_err(process_error)?;
            *slot = T::output(value, Store::Saturating).map_err(process_error)?;
        }
        Ok(())
    }
}
