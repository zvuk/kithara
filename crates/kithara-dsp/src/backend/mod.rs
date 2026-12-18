#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) mod accelerate;
pub(crate) mod allpass;
#[cfg(feature = "spectrum")]
pub(in crate::backend) mod bins;
#[cfg(any(
    test,
    feature = "routes",
    not(any(target_os = "macos", target_os = "ios"))
))]
pub(crate) mod cascade;
pub(crate) mod centred;
pub(crate) mod conversion;
pub(crate) mod crossover;
pub(crate) mod curve;
pub(crate) mod delay;
pub(in crate::backend) mod envelope;
pub(crate) mod fir;
pub(crate) mod interpolate;
pub(crate) mod layout;
pub(crate) mod one_pole;
pub(crate) mod portable;
pub(crate) mod route;
pub(in crate::backend) mod simd;
#[cfg(feature = "spectrum")]
pub(crate) mod spectrum;
pub(crate) mod svf;
#[cfg(test)]
mod tests;
pub(in crate::backend) mod window;

#[cfg(feature = "spectrum")]
pub(crate) use bins::prediction_difference;
pub(crate) use curve::{fade::gains, ramp::positions as rate_ramp_positions, ratio::ratio_ramp};
pub(crate) use delay::{read as delay_read, read_modulated as delay_read_modulated};
pub(crate) use envelope::attack_release;
pub use fir::Fir;
pub(crate) use interpolate::quadratic;
pub(crate) use one_pole::low_pass as one_pole_low_pass;
pub use simd::sanitize;
pub(crate) use simd::{
    crossfade_linear, div, first_quiet, last_loud, mul_add, multiply_squared_in_place, ramp,
    scale_in_place,
};
pub(crate) use svf::svf_gains;
pub(crate) use window::{all_finite, biquad_window};
