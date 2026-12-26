//! Typed PCM gain, add, scale-add and downmix without float staging.
//! Integer stores round ties away from zero once. Float scale-add uses fused arithmetic.

mod api;
mod gain;
pub(crate) mod math;
mod run;
mod simd;
#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "routes"))]
pub use api::routes;
pub use api::{add, downmix, scale_add, scale_in_place};
pub use gain::{BinaryGain, PcmError, Route, RouteMeta, Store, TypedPcm, Working};
#[doc(hidden)]
pub use run::Kernel;
