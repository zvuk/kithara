//! Reusable signal-processing building blocks. Nothing here names an effect.

pub(crate) mod filter;
pub(crate) mod gain;
pub(crate) mod phase;
mod ring;
mod scale;

pub(crate) use phase::{phase_increment, wrap_phase};
pub(crate) use ring::Ring;
pub(crate) use scale::{
    F64Buf, from_unit_f64, full_scale, residual, sanitize_working, scale_progress, to_unit_f64,
};
