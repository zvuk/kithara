pub(super) mod api;
mod job;
pub(super) mod pair;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(super) mod platform;
pub(super) mod scalar;
pub(super) mod simd;
pub(super) mod strided;
#[cfg(test)]
mod tests;

pub(crate) use api::{downmix, interleave, major, split};
pub(crate) use job::Split;
