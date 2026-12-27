use std::{
    num::NonZeroUsize,
    ops::{DerefMut, Range},
};

use kithara_bufpool::{
    HasPool, PoolKey, PoolKeyWithLen, PoolRegion, PooledVec, SampleBuffer, VecKey,
};
use kithara_dsp::{
    filter::{Biquad, Coefficients, StatefulSample, TypedFilter},
    interp::{InterpError, Interpolation, interpolate_working},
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
        #[expr($.map_err(Into::into))]
        to self {
            fn copy_state(&mut self, source: &Self) -> Result<(), ResamplerError>;
            fn process<B: DerefMut<Target = [f32]>>(
                &mut self, planes: &mut [B], range: Range<usize>,
            ) -> Result<(), ResamplerError>;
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
        #[expr($.map_err(Into::into))]
        to self {
            fn copy_state(&mut self, source: &Self) -> Result<(), ResamplerError>;
            #[call(process_working)]
            fn process<B: DerefMut<Target = [T::History]>>(
                &mut self, planes: &mut [B], range: Range<usize>,
            ) -> Result<(), ResamplerError>;
            fn retune(&mut self, c: Coefficients<f64>) -> Result<(), ResamplerError>;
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
    const POSITION_WIDTH: usize;

    fn output_buffer<S: HasPool<Self::Output>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<<Self::Output as PoolKey>::Buffer, ResamplerBuildError>;

    fn passthrough(ratio: f64, tolerance: f64) -> bool;
    fn position(dst: &mut [Self::Position], frame: usize, phase: f64);
    fn read(self) -> Result<Self::Working, ResamplerError>;

    fn render(
        method: Interpolation,
        window: &[Self::Working],
        pos: &[Self::Position],
    ) -> Result<Self, ResamplerError>;

    fn supports_format<R: kithara_sample::SampleRepr>() -> bool;
}

impl GlideSample for f32 {
    type Filter = Biquad;
    type Output = Self;
    type Pool = Self;
    type Position = Self;
    type Positions = Self;
    type Working = Self;
    const POSITION_WIDTH: usize = 2;

    fn output_buffer<S: HasPool<Self>>(
        pools: &PoolRegion<S>,
        frames: usize,
    ) -> Result<SampleBuffer, ResamplerBuildError> {
        Self::prepare(pools, frames)
    }

    fn passthrough(ratio: f64, tolerance: f64) -> bool {
        (ratio - 1.0).abs() <= tolerance
    }

    fn position(dst: &mut [Self], frame: usize, phase: f64) {
        dst[0] = frame.to_f32().unwrap_or(Self::NAN);
        dst[1] = phase.to_f32().unwrap_or(Self::NAN);
    }

    fn read(self) -> Result<Self, ResamplerError> {
        Ok(self)
    }

    fn render(
        method: Interpolation,
        window: &[Self],
        pos: &[Self],
    ) -> Result<Self, ResamplerError> {
        if window.len() > 1 << 24 {
            return Err(InterpError::OutOfWindow.into());
        }
        let base = pos[0].to_usize().ok_or(InterpError::OutOfWindow)?;
        let taps = taps(method, window, base)?;
        if pos[1] == 1.0 {
            return Ok(taps[2]);
        }
        let value = interpolate_working::<Self>(method, taps.map(f64::from), f64::from(pos[1]))?;
        Ok(value.to_f32().unwrap_or(Self::NAN))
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
    const POSITION_WIDTH: usize = 1;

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

    fn position(dst: &mut [Self::Position], frame: usize, phase: f64) {
        dst[0] = (frame, phase);
    }

    fn read(self) -> Result<T::History, ResamplerError> {
        T::input(self).map_err(Into::into)
    }

    fn render(
        method: Interpolation,
        window: &[T::History],
        pos: &[Self::Position],
    ) -> Result<Self, ResamplerError> {
        let (base, phase) = pos[0];
        let value = interpolate_working::<T>(method, taps(method, window, base)?, phase)?;
        Ok(T::output(value, Store::Saturating)?)
    }

    fn supports_format<R: kithara_sample::SampleRepr>() -> bool {
        std::any::TypeId::of::<R>() == std::any::TypeId::of::<T>()
    }
}

fn taps<W: Copy + Default>(
    method: Interpolation,
    window: &[W],
    base: usize,
) -> Result<[W; 4], InterpError> {
    let (before, after) = method.padding();
    if base < usize::from(before) || base >= window.len().saturating_sub(usize::from(after)) {
        return Err(InterpError::OutOfWindow);
    }
    Ok([base.wrapping_sub(1), base, base + 1, base + 2]
        .map(|i| window.get(i).copied().unwrap_or_default()))
}
