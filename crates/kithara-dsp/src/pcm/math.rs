use std::{
    num::{NonZeroU128, NonZeroUsize},
    ops::Add,
};

use kithara_sample::{
    FloatSample, IntSample, RoundNearest, Sample, SampleError, SamplePolicy, SampleRepr,
};

use super::gain::{BinaryGain, PcmError, Store};

pub(crate) fn policy<T: SampleRepr, P: SamplePolicy<T>>() -> Result<(), PcmError> {
    P::validate().map_err(PcmError::Policy)
}

fn at(index: usize, source: SampleError) -> PcmError {
    PcmError::Sample { index, source }
}

fn max_abs<T: IntSample>() -> i128 {
    let eq = T::EQUILIBRIUM_I128;
    eq.saturating_sub(T::MIN_I128)
        .max(T::MAX_I128.saturating_sub(eq))
}

pub(crate) fn prepare_int<T: IntSample>(
    gain: Option<BinaryGain>,
    fan_in: usize,
    addend: bool,
) -> Result<(), PcmError> {
    let width = max_abs::<T>();
    let fan = i128::try_from(fan_in).map_err(|_| PcmError::BoundExceeded)?;
    let (mantissa, bits) = match gain {
        Some(g) => (i128::from(g.mantissa()), g.fractional_bits()),
        None => (1, 0),
    };
    let mag = i128::try_from(mantissa.unsigned_abs()).map_err(|_| PcmError::BoundExceeded)?;
    let product = width.checked_mul(mag).ok_or(PcmError::BoundExceeded)?;
    let shifted = if addend {
        width
            .checked_mul(1_i128.checked_shl(bits).ok_or(PcmError::BoundExceeded)?)
            .ok_or(PcmError::BoundExceeded)?
    } else {
        0
    };
    product
        .checked_mul(fan)
        .and_then(|sum| sum.checked_add(shifted))
        .ok_or(PcmError::BoundExceeded)?;
    Ok(())
}

pub(crate) fn round_nearest(code: i128, divisor: i128) -> Result<i128, SampleError> {
    let divisor = u128::try_from(divisor)
        .ok()
        .and_then(NonZeroU128::new)
        .ok_or(SampleError::ArithmeticOverflow)?;
    Ok(RoundNearest::ratio(code, divisor))
}

pub(crate) fn round_shift(code: i128, bits: u32) -> Result<i128, SampleError> {
    if bits == 0 {
        Ok(code)
    } else {
        round_nearest(
            code,
            1_i128
                .checked_shl(bits)
                .ok_or(SampleError::ArithmeticOverflow)?,
        )
    }
}

pub(crate) fn centered<T: IntSample, P: SamplePolicy<T>>(
    sample: Sample<T, P>,
) -> Result<i128, SampleError> {
    T::to_i128(T::try_from_raw(sample.get())?)
        .checked_sub(T::EQUILIBRIUM_I128)
        .ok_or(SampleError::ArithmeticOverflow)
}

pub(crate) fn finish_int<T: IntSample, P: SamplePolicy<T>>(
    centered: i128,
    store: Store,
) -> Result<Sample<T, P>, SampleError> {
    P::validate()?;
    let raw = centered
        .checked_add(T::EQUILIBRIUM_I128)
        .ok_or(SampleError::ArithmeticOverflow)?;
    let storage = match store {
        Store::Checked => {
            let storage = T::from_i128_checked(raw)?;
            P::check(storage)?;
            storage
        }
        Store::Saturating => P::clip(T::from_i128_checked(raw.clamp(T::MIN_I128, T::MAX_I128))?)?,
    };
    Sample::new(T::to_raw(storage))
}

pub(crate) fn finish_float<T: FloatSample, P: SamplePolicy<T>>(
    raw: T,
    store: Store,
) -> Result<Sample<T, P>, SampleError> {
    P::validate()?;
    match store {
        Store::Checked => {
            let storage = T::try_from_raw(raw).map_err(|_| SampleError::ArithmeticOverflow)?;
            P::check(storage)?;
            Sample::new(T::to_raw(storage))
        }
        Store::Saturating => {
            let storage = T::try_from_raw(raw.saturate_to_finite()?)?;
            Sample::new(T::to_raw(P::clip(storage)?))
        }
    }
}

pub(crate) fn float_gain<T: FloatSample>(gain: T) -> Result<T, PcmError> {
    T::try_from_raw(gain)
        .map(|_| gain)
        .map_err(|source| PcmError::Sample { index: 0, source })
}

pub(crate) fn float_channel_scale<T: FloatSample + num_traits::NumCast>(
    channels: usize,
) -> Result<T, PcmError> {
    if channels == 1 {
        return Ok(T::from_ratio(1, 1));
    }
    let denom: T = num_traits::cast(channels).ok_or(PcmError::BoundExceeded)?;
    T::from_ratio(1, 1)
        .raw_div(denom)
        .map_err(|source| PcmError::Sample { index: 0, source })
}

fn map_in_place<T, P, F>(
    samples: &mut [Sample<T, P>],
    write: bool,
    mut f: F,
) -> Result<usize, PcmError>
where
    T: SampleRepr,
    P: SamplePolicy<T>,
    F: FnMut(Sample<T, P>) -> Result<Sample<T, P>, SampleError>,
{
    for (index, slot) in samples.iter_mut().enumerate() {
        let next = f(*slot).map_err(|e| at(index, e))?;
        if write {
            *slot = next;
        }
    }
    Ok(samples.len())
}

fn zip_map<T, P, F>(
    input: &[Sample<T, P>],
    acc: &mut [Sample<T, P>],
    write: bool,
    mut f: F,
) -> Result<usize, PcmError>
where
    T: SampleRepr,
    P: SamplePolicy<T>,
    F: FnMut(Sample<T, P>, Sample<T, P>) -> Result<Sample<T, P>, SampleError>,
{
    for (index, (slot, sample)) in acc.iter_mut().zip(input.iter()).enumerate() {
        let next = f(*sample, *slot).map_err(|e| at(index, e))?;
        if write {
            *slot = next;
        }
    }
    Ok(acc.len())
}

pub(crate) fn int_scale_pass<T: IntSample, P: SamplePolicy<T>>(
    samples: &mut [Sample<T, P>],
    gain: BinaryGain,
    store: Store,
    write: bool,
) -> Result<usize, PcmError> {
    map_in_place(samples, write, |s| {
        let product = centered::<T, P>(s)?
            .checked_mul(i128::from(gain.mantissa()))
            .ok_or(SampleError::ArithmeticOverflow)?;
        finish_int::<T, P>(round_shift(product, gain.fractional_bits())?, store)
    })
}

pub(crate) fn int_add_pass<T: IntSample, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    acc: &mut [Sample<T, P>],
    store: Store,
    write: bool,
) -> Result<usize, PcmError> {
    zip_map(input, acc, write, |x, a| {
        finish_int::<T, P>(
            centered::<T, P>(a)?
                .checked_add(centered::<T, P>(x)?)
                .ok_or(SampleError::ArithmeticOverflow)?,
            store,
        )
    })
}

pub(crate) fn int_scale_add_pass<T: IntSample, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    gain: BinaryGain,
    acc: &mut [Sample<T, P>],
    store: Store,
    write: bool,
) -> Result<usize, PcmError> {
    zip_map(input, acc, write, |x, a| {
        let product = centered::<T, P>(x)?
            .checked_mul(i128::from(gain.mantissa()))
            .ok_or(SampleError::ArithmeticOverflow)?;
        let factor = 1_i128
            .checked_shl(gain.fractional_bits())
            .ok_or(SampleError::ArithmeticOverflow)?;
        let aligned = centered::<T, P>(a)?
            .checked_mul(factor)
            .ok_or(SampleError::ArithmeticOverflow)?;
        finish_int::<T, P>(
            round_shift(
                aligned
                    .checked_add(product)
                    .ok_or(SampleError::ArithmeticOverflow)?,
                gain.fractional_bits(),
            )?,
            store,
        )
    })
}

pub(crate) fn float_scale_pass<T: FloatSample, P: SamplePolicy<T>>(
    samples: &mut [Sample<T, P>],
    gain: T,
    store: Store,
    write: bool,
) -> Result<usize, PcmError> {
    map_in_place(samples, write, |s| {
        finish_float::<T, P>(s.get().mul_raw(gain), store)
    })
}

pub(crate) fn float_add_pass<T: FloatSample + Add<Output = T>, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    acc: &mut [Sample<T, P>],
    store: Store,
    write: bool,
) -> Result<usize, PcmError> {
    zip_map(input, acc, write, |x, a| {
        finish_float::<T, P>(a.get() + x.get(), store)
    })
}

pub(crate) fn float_scale_add_pass<T: FloatSample, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    gain: T,
    acc: &mut [Sample<T, P>],
    store: Store,
    write: bool,
) -> Result<usize, PcmError> {
    zip_map(input, acc, write, |x, a| {
        finish_float::<T, P>(x.get().mul_add_raw(gain, a.get()), store)
    })
}

fn frames(input_len: usize, channels: NonZeroUsize, output_len: usize) -> usize {
    input_len.wrapping_div(channels.get()).min(output_len)
}

pub(crate) fn int_downmix_pass<T: IntSample, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    channels: NonZeroUsize,
    output: &mut [Sample<T, P>],
    store: Store,
    write: bool,
) -> Result<usize, PcmError> {
    let n = frames(input.len(), channels, output.len());
    for (index, (slot, frame)) in output
        .iter_mut()
        .zip(input.chunks_exact(channels.get()))
        .enumerate()
        .take(n)
    {
        let next = frame
            .iter()
            .try_fold(0_i128, |sum, &sample| {
                sum.checked_add(centered(sample)?)
                    .ok_or(SampleError::ArithmeticOverflow)
            })
            .and_then(|sum| {
                let divisor =
                    i128::try_from(channels.get()).map_err(|_| SampleError::ArithmeticOverflow)?;
                finish_int(round_nearest(sum, divisor)?, store)
            })
            .map_err(|e| at(index, e))?;
        if write {
            *slot = next;
        }
    }
    Ok(n)
}

pub(crate) fn float_downmix_pass<
    T: FloatSample + Add<Output = T> + num_traits::NumCast,
    P: SamplePolicy<T>,
>(
    input: &[Sample<T, P>],
    channels: NonZeroUsize,
    output: &mut [Sample<T, P>],
    store: Store,
    write: bool,
) -> Result<usize, PcmError> {
    let n = frames(input.len(), channels, output.len());
    let scale = float_channel_scale::<T>(channels.get())?;
    for (index, (slot, frame)) in output
        .iter_mut()
        .zip(input.chunks_exact(channels.get()))
        .enumerate()
        .take(n)
    {
        let first = frame.first().map_or(T::from_ratio(0, 1), |s| s.get());
        let sum = frame.iter().skip(1).fold(first, |s, v| s + v.get());
        let next = finish_float::<T, P>(sum.mul_raw(scale), store).map_err(|e| at(index, e))?;
        if write {
            *slot = next;
        }
    }
    Ok(n)
}
