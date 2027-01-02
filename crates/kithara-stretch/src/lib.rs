#[cfg(not(any(
    all(feature = "stretch-signalsmith", not(target_arch = "wasm32")),
    all(feature = "stretch-bungee", not(target_arch = "wasm32")),
    feature = "stretch-glide",
    feature = "stretch-identity"
)))]
compile_error!(
    "kithara-stretch requires at least one backend feature: \
     enable stretch-signalsmith (default), stretch-bungee, stretch-glide, or stretch-identity. \
     A build with no stretch backend should not depend on this crate."
);

mod kind;
pub use kind::{BackendCapabilities, StretchKind};

pub mod backends;

mod factory;
pub use factory::{
    backend_capabilities_for, backend_capabilities_with, build_engine_for, build_engine_with,
};

mod elastic;
pub use elastic::{
    BungeeConfig, BungeeConfigPatch, ElasticBackendConfig, ElasticBackendConfigPatch,
    ElasticBackendConfigPatchError, ElasticBoundary, ElasticCapabilities, ElasticConfig,
    ElasticConversion, ElasticCursor, ElasticDrain, ElasticEngine, ElasticError, ElasticLatency,
    ElasticLatencyTag, ElasticPrecisionPolicy, ElasticRateEnvelope, ElasticRequest, ElasticSample,
    ElasticSpan, ElasticSpanConfig, ElasticSpanPlan, ElasticSpanRequest, SampleFormat,
    SignalsmithConfig, SignalsmithConfigPatch, SignalsmithConfigPatchError,
};
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
