mod core;
#[cfg(feature = "sources")]
mod sources;

#[cfg(feature = "mock")]
pub(crate) mod mock;

pub(crate) use core::LaneGeometry;
pub use core::{
    OpenedTrack, Resource, ResourceLoad, ResourceMetadata, ResourceOpen, ResourceOpenError,
};
