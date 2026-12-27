mod allpass;
mod biquad;
mod crossover;
mod error;
mod one_pole;
mod svf;
#[cfg(test)]
mod tests;
mod typed;

/// Cookbook designs owned by the `biquad` crate, re-exported as the one
/// import path the workspace uses.
pub use ::biquad::{Coefficients, Errors, Hertz, Type};
pub use allpass::AllPassCascade;
pub use crossover::Crossover;
pub use error::FilterError;
pub use one_pole::OnePoleLowPass;
pub(crate) use svf::coefficients;
pub use typed::TypedFilter;

#[cfg(any(test, feature = "routes"))]
pub(crate) use self::biquad::in_f32;
pub use self::{
    biquad::Biquad,
    svf::{
        BandShape, Response, SVF_CHUNK_FRAMES, StateVariableFilter, SvfBand, SvfDesign,
        decay_frames,
    },
};
pub use crate::{
    backend::Fir,
    stateful::{StatefulError, StatefulSample},
};
