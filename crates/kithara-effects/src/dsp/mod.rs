//! Reusable signal-processing building blocks. Nothing here names an effect.

pub(crate) mod filter;
pub(crate) mod gain;
pub(crate) mod phase;
mod ring;

pub(crate) use phase::{phase_increment, wrap_phase};
pub(crate) use ring::Ring;

/// Scale for level detectors. Integer histories contain 16 fractional bits.
pub(crate) fn full_scale<T: kithara_dsp::StatefulSample>() -> f64 {
    match T::DOMAIN {
        kithara_signal::SampleDomain::Float => 1.0,
        _ => 2.0_f64.powi(i32::from(T::BIT_DEPTH) - 1 + 16),
    }
}
