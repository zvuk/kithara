//! Borrowed contiguous sample slices and atomic checked/saturating block math.

use core::{
    mem::{align_of, size_of},
    ops::{Deref, Range},
    slice,
};

use crate::{
    error::{SampleError, SliceError},
    float::FloatSample,
    policy::SamplePolicy,
    repr::{RawLayoutRepr, SampleRepr},
    sample::{Sample, SampleMath},
};

/// Disjoint pair of mutable sample views returned by [`SampleSliceMut::split_at_mut`].
pub type SplitMut<'a, T, P> = (SampleSliceMut<'a, T, P>, SampleSliceMut<'a, T, P>);

/// Immutable borrowed slice of validated [`Sample`] elements.
#[derive(Copy, Clone, Debug)]
pub struct SampleSlice<'a, T: SampleRepr, P = <T as SampleRepr>::DefaultPolicy>(&'a [Sample<T, P>]);

impl<T: SampleRepr, P> PartialEq for SampleSlice<'_, T, P>
where
    Sample<T, P>: PartialEq,
{
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T: SampleRepr, P> Eq for SampleSlice<'_, T, P> where Sample<T, P>: Eq {}

impl<T: SampleRepr, P> Deref for SampleSlice<'_, T, P> {
    type Target = [Sample<T, P>];

    #[inline]
    fn deref(&self) -> &[Sample<T, P>] {
        self.0
    }
}

impl<'a, T: SampleRepr, P: SamplePolicy<T>> SampleSlice<'a, T, P> {
    /// Wrap an already-validated slice of samples in O(1) without scanning elements.
    /// # Errors
    /// Returns [`SliceError::InvalidPolicy`] if `P` is invalid.
    #[inline]
    pub fn try_from_samples(samples: &'a [Sample<T, P>]) -> Result<Self, SliceError> {
        P::validate().map_err(|source| SliceError::InvalidPolicy { source })?;
        Ok(Self(samples))
    }

    /// Borrow a subslice without rescanning elements.
    #[must_use]
    #[inline]
    pub fn subslice(self, range: Range<usize>) -> Option<Self> {
        self.0.get(range).map(Self)
    }

    /// Split into two disjoint views at `mid` without rescanning.
    #[must_use]
    #[inline]
    pub fn split_at(self, mid: usize) -> Option<(Self, Self)> {
        (mid <= self.0.len()).then(|| {
            let (l, r) = self.0.split_at(mid);
            (Self(l), Self(r))
        })
    }
}

impl<'a, T: RawLayoutRepr, P: SamplePolicy<T>> SampleSlice<'a, T, P> {
    /// Admit a raw slice in O(1) when `T::ALL_RAW_VALID && P::IS_FULL_SCALE_COMPATIBLE`,
    /// otherwise scan once and report the first failing index.
    /// # Errors
    /// Returns [`SliceError::InvalidPolicy`] or [`SliceError::InvalidElement`].
    #[inline]
    pub fn try_from_raw(raw: &'a [T::Raw]) -> Result<Self, SliceError> {
        admit_raw_slice::<T, P>(raw)?;
        // SAFETY: `RawLayoutRepr` guarantees identical layout and bit validity between
        // `T::Raw` and `T::Storage`, `Sample<T, P>` is `#[repr(transparent)]`, and all
        // elements were validated (or are always valid under `FullScale`).
        let samples =
            unsafe { slice::from_raw_parts(raw.as_ptr().cast::<Sample<T, P>>(), raw.len()) };
        Ok(Self(samples))
    }

    /// Return a zero-copy read-only view of the underlying raw elements.
    #[must_use]
    #[inline]
    pub const fn as_raw(self) -> &'a [T::Raw] {
        // SAFETY: `Sample<T, P>` is `#[repr(transparent)]` over `T::Storage`, and
        // `RawLayoutRepr` guarantees identical layout and read validity for `T::Raw`.
        unsafe { slice::from_raw_parts(self.0.as_ptr().cast::<T::Raw>(), self.0.len()) }
    }
}

/// Mutable borrowed slice of validated [`Sample`] elements (no safe `&mut [T::Raw]` escape).
#[derive(Debug)]
pub struct SampleSliceMut<'a, T: SampleRepr, P = <T as SampleRepr>::DefaultPolicy>(
    &'a mut [Sample<T, P>],
);

impl<T: SampleRepr, P> Deref for SampleSliceMut<'_, T, P> {
    type Target = [Sample<T, P>];

    #[inline]
    fn deref(&self) -> &[Sample<T, P>] {
        self.0
    }
}

impl<'a, T: SampleRepr, P: SamplePolicy<T>> SampleSliceMut<'a, T, P> {
    /// Wrap an already-validated mutable slice of samples in O(1).
    /// # Errors
    /// Returns [`SliceError::InvalidPolicy`] if `P` is invalid.
    #[inline]
    pub fn try_from_samples_mut(samples: &'a mut [Sample<T, P>]) -> Result<Self, SliceError> {
        P::validate().map_err(|source| SliceError::InvalidPolicy { source })?;
        Ok(Self(samples))
    }

    /// Reborrow as an immutable [`SampleSlice`].
    #[must_use]
    #[inline]
    pub const fn as_slice(&self) -> SampleSlice<'_, T, P> {
        SampleSlice(self.0)
    }

    /// Borrow a mutable subslice without rescanning elements.
    #[must_use]
    #[inline]
    pub fn subslice_mut(&mut self, range: Range<usize>) -> Option<SampleSliceMut<'_, T, P>> {
        self.0.get_mut(range).map(SampleSliceMut)
    }

    /// Split into two disjoint mutable views at `mid` without rescanning.
    #[must_use]
    #[inline]
    pub fn split_at_mut(&mut self, mid: usize) -> Option<SplitMut<'_, T, P>> {
        (mid <= self.0.len()).then(|| {
            let (l, r) = self.0.split_at_mut(mid);
            (SampleSliceMut(l), SampleSliceMut(r))
        })
    }

    /// Fill every element in this view with `value`.
    #[inline]
    pub fn fill(&mut self, value: Sample<T, P>) {
        for slot in &mut *self.0 {
            *slot = value;
        }
    }

    /// Fill every element in this view with validated `T::EQUILIBRIUM` physical silence.
    /// # Errors
    /// Returns [`SampleError`] if `P` is invalid or rejects `T::EQUILIBRIUM`.
    #[inline]
    pub fn fill_silence(&mut self) -> Result<(), SampleError> {
        self.fill(Sample::silence()?);
        Ok(())
    }

    /// Copy all elements from `src` into `self` without rescanning.
    /// # Errors
    /// Returns [`SliceError::LengthMismatch`] if `self.len() != src.len()`.
    #[inline]
    pub fn copy_from(&mut self, src: SampleSlice<'_, T, P>) -> Result<(), SliceError> {
        check_equal_len(self.0.len(), src.0.len())?;
        self.0.copy_from_slice(src.0);
        Ok(())
    }

    /// Sanitize `raw` elements into `self` through `T::sanitize_raw` and clip into `P`.
    /// # Errors
    /// Returns [`SliceError::LengthMismatch`] or [`SliceError::InvalidPolicy`].
    pub fn sanitize_from(&mut self, raw: &[T::Raw]) -> Result<(), SliceError> {
        check_equal_len(self.0.len(), raw.len())?;
        P::validate().map_err(|source| SliceError::InvalidPolicy { source })?;
        for (dst, &src) in self.0.iter_mut().zip(raw.iter()) {
            *dst = Sample::from_validated(
                P::clip(T::sanitize_raw(src))
                    .map_err(|source| SliceError::InvalidPolicy { source })?,
            );
        }
        Ok(())
    }
}

impl<'a, T: RawLayoutRepr, P: SamplePolicy<T>> SampleSliceMut<'a, T, P> {
    /// Admit a mutable raw slice in O(1) when `T::ALL_RAW_VALID && P::IS_FULL_SCALE_COMPATIBLE`,
    /// otherwise scan once and report the first failing index.
    /// # Errors
    /// Returns [`SliceError::InvalidPolicy`] or [`SliceError::InvalidElement`].
    #[inline]
    pub fn try_from_raw_mut(raw: &'a mut [T::Raw]) -> Result<Self, SliceError> {
        admit_raw_slice::<T, P>(raw)?;
        // SAFETY: `RawLayoutRepr` guarantees identical layout and bit validity between
        // `T::Raw` and `T::Storage`, `Sample<T, P>` is `#[repr(transparent)]`, and all
        // elements were validated (or are always valid under `FullScale`).
        let samples = unsafe {
            slice::from_raw_parts_mut(raw.as_mut_ptr().cast::<Sample<T, P>>(), raw.len())
        };
        Ok(Self(samples))
    }

    /// Return a zero-copy read-only view of the underlying raw elements.
    #[must_use]
    #[inline]
    pub const fn as_raw(&self) -> &[T::Raw] {
        self.as_slice().as_raw()
    }
}

impl<T: SampleMath, P: SamplePolicy<T>> SampleSliceMut<'_, T, P> {
    /// Checked element-wise addition; leaves `self` unchanged on error.
    /// # Errors
    /// Returns [`SliceError::LengthMismatch`] or [`SliceError::InvalidElement`].
    pub fn checked_add(&mut self, rhs: SampleSlice<'_, T, P>) -> Result<(), SliceError> {
        apply_zip::<true, _, _, _>(self.0, rhs.0, Sample::checked_add)
    }

    /// Checked element-wise subtraction; leaves `self` unchanged on error.
    /// # Errors
    /// Returns [`SliceError::LengthMismatch`] or [`SliceError::InvalidElement`].
    pub fn checked_sub(&mut self, rhs: SampleSlice<'_, T, P>) -> Result<(), SliceError> {
        apply_zip::<true, _, _, _>(self.0, rhs.0, Sample::checked_sub)
    }

    /// Saturating element-wise addition clamped to `P`.
    /// # Errors
    /// Returns [`SliceError::LengthMismatch`] or [`SliceError::InvalidElement`].
    pub fn saturating_add(&mut self, rhs: SampleSlice<'_, T, P>) -> Result<(), SliceError> {
        apply_zip::<false, _, _, _>(self.0, rhs.0, Sample::saturating_add)
    }

    /// Saturating element-wise subtraction clamped to `P`.
    /// # Errors
    /// Returns [`SliceError::LengthMismatch`] or [`SliceError::InvalidElement`].
    pub fn saturating_sub(&mut self, rhs: SampleSlice<'_, T, P>) -> Result<(), SliceError> {
        apply_zip::<false, _, _, _>(self.0, rhs.0, Sample::saturating_sub)
    }

    /// Checked domain negation; atomic on error.
    /// # Errors
    /// Returns [`SliceError::InvalidElement`] at the first failing element.
    pub fn checked_neg(&mut self) -> Result<(), SliceError> {
        apply_map::<true, _, _, _>(self.0, Sample::checked_neg)
    }

    /// Saturating domain negation clamped to `P` in a single pass.
    /// # Errors
    /// Returns [`SliceError::InvalidPolicy`] or [`SliceError::InvalidElement`].
    pub fn saturating_neg(&mut self) -> Result<(), SliceError> {
        P::validate().map_err(|source| SliceError::InvalidPolicy { source })?;
        apply_map::<false, _, _, _>(self.0, Sample::saturating_neg)
    }
}

impl<T: FloatSample, P: SamplePolicy<T>> SampleSliceMut<'_, T, P> {
    /// Checked element-wise scaling `self[i] *= gain`; atomic on error.
    /// # Errors
    /// Returns [`SliceError::InvalidElement`] at the first failing index.
    pub fn checked_scale(&mut self, gain: T) -> Result<(), SliceError> {
        apply_map::<true, _, _, _>(self.0, |s| s.checked_scale(gain))
    }

    /// Checked fused multiply-add; atomic on error.
    /// # Errors
    /// Returns [`SliceError::LengthMismatch`] or [`SliceError::InvalidElement`].
    pub fn checked_mul_add(
        &mut self,
        gain: T,
        add: SampleSlice<'_, T, P>,
    ) -> Result<(), SliceError> {
        apply_zip::<true, _, _, _>(self.0, add.0, |s, a| s.checked_mul_add(gain, a))
    }

    /// Saturating element-wise scaling clamped to `P` in a single pass.
    /// # Errors
    /// Returns [`SliceError::InvalidPolicy`] or [`SliceError::InvalidElement`].
    pub fn saturating_scale(&mut self, gain: T) -> Result<(), SliceError> {
        validate_saturating_gain::<T, P>(self.0.len(), gain)?;
        apply_map::<false, _, _, _>(self.0, |s| s.saturating_scale_validated(gain))
    }

    /// Saturating fused multiply-add clamped to `P` in a single pass.
    /// # Errors
    /// Returns [`SliceError::LengthMismatch`], [`SliceError::InvalidPolicy`], or [`SliceError::InvalidElement`].
    pub fn saturating_mul_add(
        &mut self,
        gain: T,
        add: SampleSlice<'_, T, P>,
    ) -> Result<(), SliceError> {
        check_equal_len(self.0.len(), add.0.len())?;
        validate_saturating_gain::<T, P>(self.0.len(), gain)?;
        apply_zip::<false, _, _, _>(self.0, add.0, |s, a| {
            s.saturating_mul_add_validated(gain, a)
        })
    }
}

#[inline]
fn validate_saturating_gain<T: FloatSample, P: SamplePolicy<T>>(
    len: usize,
    gain: T,
) -> Result<(), SliceError> {
    P::validate().map_err(|source| SliceError::InvalidPolicy { source })?;
    if len > 0 {
        T::try_from_raw(gain).map_err(|source| SliceError::InvalidElement { source, index: 0 })?;
    }
    Ok(())
}

fn apply_map<const ATOMIC: bool, T: SampleRepr, P: Copy, F>(
    dst: &mut [Sample<T, P>],
    mut op: F,
) -> Result<(), SliceError>
where
    F: FnMut(Sample<T, P>) -> Result<Sample<T, P>, SampleError>,
{
    if ATOMIC {
        for (index, &s) in dst.iter().enumerate() {
            op(s).map_err(|source| SliceError::InvalidElement { index, source })?;
        }
    }
    for (index, s) in dst.iter_mut().enumerate() {
        *s = op(*s).map_err(|source| SliceError::InvalidElement { index, source })?;
    }
    Ok(())
}

fn apply_zip<const ATOMIC: bool, T: SampleRepr, P: Copy, F>(
    dst: &mut [Sample<T, P>],
    rhs: &[Sample<T, P>],
    mut op: F,
) -> Result<(), SliceError>
where
    F: FnMut(Sample<T, P>, Sample<T, P>) -> Result<Sample<T, P>, SampleError>,
{
    check_equal_len(dst.len(), rhs.len())?;
    if ATOMIC {
        for (index, (&a, &b)) in dst.iter().zip(rhs.iter()).enumerate() {
            op(a, b).map_err(|source| SliceError::InvalidElement { index, source })?;
        }
    }
    for (index, (a, &b)) in dst.iter_mut().zip(rhs.iter()).enumerate() {
        *a = op(*a, b).map_err(|source| SliceError::InvalidElement { index, source })?;
    }
    Ok(())
}

#[inline]
fn admit_raw_slice<T: RawLayoutRepr, P: SamplePolicy<T>>(raw: &[T::Raw]) -> Result<(), SliceError> {
    P::validate().map_err(|source| SliceError::InvalidPolicy { source })?;
    if !(T::ALL_RAW_VALID && P::IS_FULL_SCALE_COMPATIBLE) {
        for (index, &value) in raw.iter().enumerate() {
            let storage = T::try_from_raw(value)
                .map_err(|source| SliceError::InvalidElement { index, source })?;
            P::check(storage).map_err(|source| SliceError::InvalidElement { index, source })?;
        }
    }
    const {
        assert!(size_of::<Sample<T, P>>() == size_of::<T::Raw>());
        assert!(align_of::<Sample<T, P>>() == align_of::<T::Raw>());
    }
    Ok(())
}

#[inline]
const fn check_equal_len(dst: usize, src: usize) -> Result<(), SliceError> {
    if dst != src {
        return Err(SliceError::LengthMismatch { dst, src });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{Finite, I24, U24};

    fn miri_cast<T: RawLayoutRepr>(raw: &mut [T::Raw])
    where
        T::Raw: PartialEq,
    {
        let r = SampleSlice::<T>::try_from_raw(raw).expect("ro");
        assert_eq!(r.subslice(0..1).expect("s").as_raw()[0], raw[0]);
        let mut m = SampleSliceMut::<T>::try_from_raw_mut(raw).expect("rw");
        let (mut l, r2) = m.split_at_mut(1).expect("split");
        l.fill_silence().expect("silence");
        assert_eq!(r2.as_raw().len(), raw.len() - 1);
    }

    #[kithara::test(miri, native)]
    fn miri_internal_raw_slice_casts_across_widths() {
        let mut f32_r = [-0.0_f32, 0.25, -0.5];
        let mut fv = SampleSliceMut::<f32, Finite>::try_from_raw_mut(&mut f32_r).expect("f32");
        fv.checked_scale(1.0).expect("scale");
        assert_eq!(fv.as_raw()[0].to_bits(), (-0.0_f32).to_bits());
        miri_cast::<f32>(&mut f32_r);
        miri_cast::<f64>(&mut [0.5_f64, -0.25]);
        miri_cast::<i8>(&mut [-1_i8, 1]);
        miri_cast::<u8>(&mut [0_u8, 255]);
        miri_cast::<i16>(&mut [10_i16, -20]);
        miri_cast::<I24>(&mut [I24::MIN, I24::MAX]);
        miri_cast::<U24>(&mut [U24::MIN, U24::MAX]);
    }
}
