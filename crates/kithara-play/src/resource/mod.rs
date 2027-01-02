#[cfg(feature = "sources")]
mod access;
#[cfg(feature = "sources")]
mod artifact;
#[cfg(feature = "sources")]
mod build;
#[cfg(feature = "sources")]
mod config;
mod lane;
mod prepare;
mod reader;
mod resampler;
#[cfg(test)]
mod resolved_codec_tests;
#[cfg(feature = "sources")]
mod source;

#[cfg(feature = "sources")]
pub use artifact::{
    AnalysisFormat, AnalysisSource, ArtifactDocument, ArtifactFetch, ArtifactLoadError,
    ArtifactRequest, ArtifactState, BeatGridSource, Cover, MAX_ARTIFACT_BYTES,
};
#[cfg(feature = "sources")]
pub use config::ResourceConfig;
pub use lane::ResourceLane;
pub use prepare::{OpenRequest, ResourcePrep, ResourcePrepPatch};
pub(crate) use reader::LaneGeometry;
#[cfg(feature = "mock")]
pub(crate) use reader::mock as source_mock;
pub use reader::{
    OpenedTrack, Resource, ResourceLoad, ResourceMetadata, ResourceOpen, ResourceOpenError,
};
pub use resampler::PlaybackResamplerBackend;
#[cfg(feature = "sources")]
pub use source::{ResourceSrc, SourceProtocol, SourceType};
