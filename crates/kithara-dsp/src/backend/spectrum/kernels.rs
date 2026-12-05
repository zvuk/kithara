use fearless_simd::prelude::*;

use crate::backend::portable::dot;

#[inline(always)]
pub(in crate::backend) fn correlate_kernel<S: Simd>(
    simd: S,
    signal: &[f32],
    kernel: &[f32],
    output: &mut [f32],
) -> usize {
    let taps = kernel.len();
    if taps == 0 {
        return 0;
    }
    let lags = signal
        .len()
        .saturating_add(1)
        .saturating_sub(taps)
        .min(output.len());
    for (slot, window) in output.iter_mut().zip(signal.windows(taps)) {
        *slot = dot(simd, window, kernel);
    }
    lags
}
