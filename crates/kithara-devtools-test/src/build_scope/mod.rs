mod features;
mod selection;

pub use selection::PlatformScan;
pub(super) use selection::{doc_cargo, doc_packages, load_metadata, narrow};
