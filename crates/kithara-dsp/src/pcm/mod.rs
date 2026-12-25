//! Typed PCM gain, add, scale-add and downmix without float staging.
//! Integer stores round ties away from zero once. Float scale-add uses fused arithmetic.

mod api;
mod gain;
pub(crate) mod math;
mod run;
mod simd;
#[cfg(test)]
mod tests;

pub use api::{add, downmix, scale_add, scale_in_place};
pub use gain::{BinaryGain, PcmError, Route, RouteMeta, Store, TypedPcm, Working};
#[doc(hidden)]
pub use run::Kernel;

/// Candidate controls for the existing route promotion gate.
#[cfg(any(test, feature = "routes"))]
pub mod routes {
    pub use super::run::{
        add_kernel as add, downmix_kernel as downmix, scale_add_kernel as scale_add,
        scale_kernel as scale_in_place,
    };
}
