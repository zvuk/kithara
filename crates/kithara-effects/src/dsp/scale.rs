use crate::consts::HISTORY_FRACTION_BITS;

/// Scale for level detectors. Integer histories contain 16 fractional bits.
pub(crate) fn full_scale<T: kithara_dsp::StatefulSample>() -> f64 {
    match T::DOMAIN {
        kithara_signal::SampleDomain::Float => 1.0,
        _ => f64::from(f64::RADIX).powi(i32::from(T::BIT_DEPTH) - 1 + HISTORY_FRACTION_BITS),
    }
}

/// Integer recurrences can retain a sub-code residual after rounding.
pub(crate) fn residual<T: kithara_dsp::StatefulSample>(level: f64, units: f64) -> f64 {
    match T::DOMAIN {
        kithara_signal::SampleDomain::Float => level,
        _ => (full_scale::<T>() * level).max(units),
    }
}
