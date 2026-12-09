mod memory;
#[cfg(not(target_arch = "wasm32"))]
mod native;
pub(crate) mod persistence;
#[cfg(target_arch = "wasm32")]
mod wasm;

pub(crate) use memory::{AnalysisTarget, TrackAnalysisCache, token_for};
#[cfg(not(target_arch = "wasm32"))]
use native::abort_task;
pub(crate) use persistence::{AnalysisPersistence, AnalysisPersistenceError};
#[cfg(target_arch = "wasm32")]
use wasm::abort_task;
