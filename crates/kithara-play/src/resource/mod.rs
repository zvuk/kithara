mod access;
mod artifact;
mod build;
mod config;
mod lane;
mod prepare;
mod reader;
mod resampler;
#[cfg(test)]
mod resolved_codec_tests;
mod source;

pub use artifact::{
    ArtifactDocument, ArtifactFetch, ArtifactLoadError, ArtifactRequest, ArtifactState,
    BeatGridSource, Cover, MAX_ARTIFACT_BYTES,
};
pub use config::ResourceConfig;
pub use lane::ResourceLane;
pub use prepare::{ResourcePrep, ResourcePrepPatch};
pub(crate) use reader::LaneGeometry;
#[cfg(feature = "mock")]
pub(crate) use reader::mock as source_mock;
pub use reader::{OpenedTrack, Resource, ResourceLoad, ResourceMetadata, ResourceOpenError};
pub use resampler::PlaybackResamplerBackend;
pub use source::{ResourceSrc, SourceProtocol, SourceType};
