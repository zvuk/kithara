pub(super) mod api;
mod job;
#[cfg(test)]
pub(super) mod lanes;
pub(super) mod pair;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(super) mod platform;
pub(super) mod scalar;
pub(super) mod simd;
pub(super) mod strided;
#[cfg(test)]
mod tests;
pub(crate) mod typed;

pub(crate) use api::{downmix, interleave, major, split};
use job::Split;
pub(crate) use typed::{deinterleave_at, interleave as interleave_typed};
