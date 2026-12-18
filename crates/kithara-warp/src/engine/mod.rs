mod factory;
pub use factory::{backend_capabilities, build_engine, build_varispeed_engine};

#[cfg(any(
    feature = "stretch-signalsmith",
    feature = "stretch-bungee",
    feature = "stretch-glide"
))]
mod varispeed;
#[cfg(any(
    feature = "stretch-signalsmith",
    feature = "stretch-bungee",
    feature = "stretch-glide"
))]
use varispeed::VarispeedElastic;
