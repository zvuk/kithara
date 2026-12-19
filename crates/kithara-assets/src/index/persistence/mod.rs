mod cell;
#[cfg(not(target_arch = "wasm32"))]
mod file;
mod flush;
pub mod schema;
#[cfg(target_arch = "wasm32")]
mod stub;
#[cfg(not(target_arch = "wasm32"))]
mod worker;
pub(crate) use cell::{IndexCell, IndexState};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use file::{IndexFile, IndexTarget, hydrate_index_cell, read_archived, write_record};
pub use flush::{FlushHub, FlushPolicy, FlushPolicyPatch};
pub(crate) use flush::{Flushable, flush_source, flush_sync, flush_sync_locked};
#[cfg(target_arch = "wasm32")]
use stub::{IndexTarget, WorkerSlot};
#[cfg(not(target_arch = "wasm32"))]
use worker::WorkerSlot;
