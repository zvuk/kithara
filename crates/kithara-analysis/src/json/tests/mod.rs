#[cfg(all(
    not(target_arch = "wasm32"),
    feature = "beat-backend",
    feature = "analysis-energy",
    feature = "analysis-loudness"
))]
mod corpus;
#[cfg(not(target_arch = "wasm32"))]
mod parity;
mod schema;
