use std::num::NonZeroU32;

use kithara_assets::{AssetResource, AssetSource, AssetStore, ResourceKey};
use kithara_bufpool::HasPool;
use kithara_decode::{DecodeError, TrackMetadata};
use kithara_events::EventBus;
use kithara_file::File;
use kithara_hls::Hls;
use kithara_platform::CancelToken;

use super::{
    AnalysisSource, ArtifactFetch, BeatGridSource, ResourceConfig, ResourceSrc, SourceType,
    source::decode_error,
};

impl<S, B: Default> ResourceConfig<S, B>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Prepared analysis input for this track, when configured.
    #[must_use]
    pub const fn analysis(&self) -> Option<&AnalysisSource> {
        match &self.analysis {
            Some(configured) => Some(&configured.source),
            None => None,
        }
    }

    /// The I/O used to read a track's artifact document. Shares the audio's
    /// downloader, asset store scope, and headers policy.
    #[must_use]
    pub const fn artifact_fetch(&self) -> ArtifactFetch<'_, S, B> {
        ArtifactFetch::new(self)
    }

    #[must_use]
    pub const fn artwork(&self) -> Option<&ResourceSrc> {
        self.artwork.as_ref()
    }

    /// Mint a layout-owned key for a playback or derived resource.
    /// # Errors
    /// Returns an error when source detection or layout validation fails.
    pub fn asset_key(&self, resource: &AssetResource) -> Result<ResourceKey, DecodeError> {
        self.asset_key_for_source(
            resource,
            &SourceType::detect(&self.src).map_err(decode_error)?,
        )
    }

    /// Mint a key using a protocol already resolved by the active source owner.
    /// # Errors
    /// Returns an error when the selected layout rejects the resource.
    pub fn asset_key_for_source(
        &self,
        resource: &AssetResource,
        source_type: &SourceType,
    ) -> Result<ResourceKey, DecodeError> {
        let discriminator = self.discriminator.clone();
        let source = match source_type {
            SourceType::RemoteFile(url) | SourceType::HlsStream(url) => AssetSource::Remote {
                discriminator,
                url: url.clone(),
            },
            SourceType::LocalFile(path) => AssetSource::Local { path: path.clone() },
        };
        let scope = match source_type {
            SourceType::RemoteFile(_) | SourceType::LocalFile(_) => {
                self.store.scope::<File<S>>(&source)
            }
            SourceType::HlsStream(_) => self.store.scope::<Hls<S>>(&source),
        }
        .map_err(DecodeError::backend)?;
        scope.key(resource).map_err(DecodeError::backend)
    }

    /// Prepared synchronization input belonging to this source.
    #[must_use]
    pub const fn beat_grid(&self) -> Option<&BeatGridSource> {
        self.beat_grid.as_ref()
    }

    #[must_use]
    pub const fn bus(&self) -> Option<&EventBus> {
        self.bus.as_ref()
    }

    #[must_use]
    pub const fn cancel(&self) -> Option<&CancelToken> {
        self.cancel.as_ref()
    }

    #[must_use]
    pub fn discriminator(&self) -> Option<&str> {
        self.discriminator.as_deref()
    }

    /// Caller-known metadata supplied before this resource opens.
    #[must_use]
    pub const fn metadata(&self) -> Option<&TrackMetadata> {
        self.metadata.as_ref()
    }

    pub fn set_artwork(&mut self, artwork: ResourceSrc) {
        self.artwork = Some(artwork);
    }

    pub fn set_bus(&mut self, bus: EventBus) {
        self.bus = Some(bus);
    }

    pub fn set_cancel(&mut self, cancel: CancelToken) {
        self.cancel = Some(cancel);
    }

    /// Replace the rate this resource's decoder resamples onto.
    pub const fn set_host_sample_rate(&mut self, sample_rate: NonZeroU32) {
        self.host_sample_rate = Some(sample_rate);
    }

    pub fn set_metadata(&mut self, metadata: TrackMetadata) {
        self.metadata = Some(metadata);
    }

    #[must_use]
    pub const fn source(&self) -> &ResourceSrc {
        &self.src
    }

    #[must_use]
    pub const fn store(&self) -> &AssetStore<S> {
        &self.store
    }
}
