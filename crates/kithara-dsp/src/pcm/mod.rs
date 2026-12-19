//! Typed PCM gain, add, scale-add and downmix without float staging.

mod api;
mod gain;
mod math;
mod run;
mod simd;
#[cfg(test)]
mod tests;

pub use api::{add, downmix, scale_add, scale_in_place};
pub use gain::{BinaryGain, PcmError, Route, RouteMeta, Store, TypedPcm, Working};
#[doc(hidden)]
pub use run::{Kernel, Prep, ScalarLanes, SimdLanes};
