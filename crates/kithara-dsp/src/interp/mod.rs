mod error;
#[cfg(test)]
mod frame_tests;
mod frames;
mod interpolation;
mod ramp;
#[cfg(test)]
mod tests;

pub use error::InterpError;
pub use frames::{
    interpolate_frame, interpolate_typed_frame, interpolate_working, weighted_frames, weighted_run,
    weighted_typed_frames,
};
pub use interpolation::{Interpolation, interpolate, quadratic, sinc_hann_weights};
pub use ramp::RateRamp;
