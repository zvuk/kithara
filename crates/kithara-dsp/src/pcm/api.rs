use std::num::NonZeroUsize;

use kithara_sample::{Sample, SamplePolicy};

use super::{
    gain::{PcmError, Route, Store},
    run::{self, Kernel},
};

/// Scale `samples` in place by `gain` through `store`.
/// # Errors
/// Rejects invalid gains, accumulator bounds or output policy without writes.
pub fn scale_in_place<T: Kernel, P: SamplePolicy<T>>(
    samples: &mut [Sample<T, P>],
    gain: T::Gain,
    store: Store,
) -> Result<usize, PcmError> {
    run::scale_kernel(samples, gain, store, Route::Default).map(|(count, _)| count)
}

/// Add `input` into `acc` through `store`.
/// # Errors
/// Rejects unequal lengths, accumulator bounds or output policy without writes.
pub fn add<T: Kernel, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    acc: &mut [Sample<T, P>],
    store: Store,
) -> Result<usize, PcmError> {
    run::add_kernel(input, acc, store, Route::Default).map(|(count, _)| count)
}

/// Add `input * gain` into `acc` through `store`.
/// # Errors
/// Rejects unequal lengths, invalid gains, accumulator bounds or output policy without writes.
pub fn scale_add<T: Kernel, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    gain: T::Gain,
    acc: &mut [Sample<T, P>],
    store: Store,
) -> Result<usize, PcmError> {
    run::scale_add_kernel(input, gain, acc, store, Route::Default).map(|(count, _)| count)
}

/// Average complete interleaved frames into `output` through `store`.
/// Integer ties round away from zero. Floats sum in channel order, then multiply by `1 / channels`.
/// # Errors
/// Rejects accumulator bounds or output policy without writes.
pub fn downmix<T: Kernel, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    channels: NonZeroUsize,
    output: &mut [Sample<T, P>],
    store: Store,
) -> Result<usize, PcmError> {
    run::downmix_kernel(input, channels, output, store, Route::Default).map(|(count, _)| count)
}
