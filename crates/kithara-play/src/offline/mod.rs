//! Durable offline download orchestration over the shared asset store.

mod fetch;
mod file;
mod hls;
mod manager;

use manager::{Inner, offline};
pub use manager::{
    OfflineDownloadManager, OfflineDownloadStatus, OfflinePinEntry, OfflinePinRequest,
};
