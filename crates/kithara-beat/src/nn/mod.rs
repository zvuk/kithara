mod api;
mod backend;
mod config;
mod consts;
#[cfg(feature = "cuda")]
mod cuda;
mod inference;
mod mel;
#[cfg(feature = "embed-model")]
mod models;
mod postprocess;
mod runtime;

pub use api::{BeatError, BeatThis, PreparedMelLayout, PreparedMelWindow};
pub use backend::BeatBackend;
pub use config::{BeatConfig, BeatConfigPatch};
#[cfg(feature = "embed-model")]
pub use models::{BEAT_MODEL_BYTES, BEAT_MODEL_TAG, MEL_MODEL_BYTES};
