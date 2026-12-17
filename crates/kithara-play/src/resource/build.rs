use kithara_assets::{ResourceKey, ResourceLease};
use kithara_audio::{AudioConfig, AudioObserver, ResamplerBackend};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_decode::DecodeError;
use kithara_file::{File, FileConfig, FileSrc};
use kithara_hls::HlsConfig;
use kithara_platform::{CancelScope, CancelToken};
use url::Url;

use super::{
    ResourceConfig, ResourceSrc, SourceType,
    source::{ResolvedSource, resolve_source},
};

fn derive_remote_file_hint(url: &Url) -> Option<String> {
    url.path_segments()
        .and_then(|mut segments| segments.next_back())
        .and_then(derive_extension_hint)
}

fn derive_extension_hint(segment: &str) -> Option<String> {
    let (_, extension) = segment.rsplit_once('.')?;
    if extension.is_empty() || !extension.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        return None;
    }
    Some(extension.to_lowercase())
}

impl<S, B: Default> ResourceConfig<S, B>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn build_file_stream_config(
        &self,
        initial_response: Option<kithara_download::InitialResponseSlot>,
    ) -> (FileConfig<S>, Option<String>) {
        let (file_src, derived_hint) = match self.src {
            ResourceSrc::Url(ref url) => {
                (FileSrc::Remote(url.clone()), derive_remote_file_hint(url))
            }
            ResourceSrc::Path(ref path) => (
                FileSrc::Local(path.clone()),
                path.extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_lowercase),
            ),
        };
        let named_extension = self.hint.clone().or(derived_hint);
        let mut file_patch = self.file.clone();
        let configured_extension = file_patch.extension.take();
        let extension = named_extension.or(configured_extension);
        let mut file_config = FileConfig::for_src(file_src)
            .maybe_initial_response(initial_response)
            .maybe_reservation(self.file_reservation.clone())
            .store(self.store.clone())
            .maybe_downloader(self.downloader.clone())
            .maybe_headers(self.headers.clone())
            .maybe_discriminator(self.discriminator.clone())
            .maybe_extension(extension.clone())
            .maybe_events(self.bus.clone())
            .maybe_cancel(self.cancel.clone())
            .build();
        file_config.apply(file_patch);
        (file_config, extension)
    }
}

impl<S, B: Default + Send + Sync> ResourceConfig<S, B>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Storage identity of the file session a [`prefetch`](Self::prefetch) of
    /// this source claims, or `None` when the source is local, known to be
    /// HLS, or has no valid storage identity.
    ///
    /// An HTTP candidate's session is claimed before its protocol is resolved,
    /// so this is the identity playback takes over when it starts the track.
    #[must_use]
    pub fn prefetch_key(&self) -> Option<ResourceKey> {
        if !matches!(SourceType::detect(&self.src), Ok(SourceType::RemoteFile(_))) {
            return None;
        }
        self.build_file_stream_config(None).0.resource_key().ok()
    }

    /// Cache a remote file without opening a decoder, for a queue that plays
    /// it next. An HTTP candidate is resolved from its initial response the
    /// way playback resolves it: a file session is kept only when the response
    /// classifies as a file, and that response is handed to the session instead
    /// of being fetched again; an HLS delivery is left to its own preparation
    /// path. Cancelling `parent` interrupts a probe that has not answered, so a
    /// stalled origin never holds the caller's worker. A returned lease keeps a
    /// cancelled prefix alive until playback attaches; its owner must hold it
    /// through the handoff.
    ///
    /// # Errors
    /// Returns resolution, storage, or transfer failures; cancellation returns `None`.
    pub async fn prefetch(
        mut self,
        parent: CancelToken,
    ) -> Result<Option<ResourceLease<S>>, DecodeError> {
        let cancel = CancelScope::new(self.cancel.clone()).token();
        let _parent_cancel = parent.on_cancel({
            let cancel = cancel.clone();
            move || cancel.cancel()
        });
        self.cancel = Some(cancel.clone());
        let resolved = match resolve_source(&mut self).await {
            Ok(resolved) => resolved,
            Err(_) if cancel.is_cancelled() => return Ok(None),
            Err(error) => return Err(error),
        };
        match resolved {
            ResolvedSource::Hls { .. } => Ok(None),
            ResolvedSource::File { src, response } => {
                self.src = src;
                let (config, _) = self.build_file_stream_config(response);
                File::prefetch(config, parent)
                    .await
                    .map_err(DecodeError::backend)
            }
        }
    }
}

impl<S, B> ResourceConfig<S, B>
where
    B: Default + ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    /// Build an `AudioConfig<File<S>>` from this resource configuration.
    pub(crate) fn build_file_config(
        self,
        observer: Option<Box<dyn AudioObserver>>,
        initial_response: Option<kithara_download::InitialResponseSlot>,
    ) -> AudioConfig<File<S>, B> {
        let (file_config, extension) = self.build_file_stream_config(initial_response);

        let mut audio_config = AudioConfig::<File<S>, B>::for_stream(file_config)
            .maybe_cancel(self.cancel.clone())
            .maybe_hint(extension)
            .maybe_observer(observer)
            .maybe_host_sample_rate(self.host_sample_rate)
            .decoder(self.decoder)
            .build();
        audio_config.apply(self.audio.clone());
        audio_config
    }

    /// Build an `AudioConfig<Hls<S>>` from this resource configuration.
    pub(crate) fn build_hls_config(
        self,
        pools: PoolRegion<S>,
        observer: Option<Box<dyn AudioObserver>>,
        initial_playlist: Option<bytes::Bytes>,
    ) -> Result<AudioConfig<kithara_hls::Hls<S>, B>, DecodeError> {
        let hls_config = self.build_hls_stream_config(pools, initial_playlist)?;
        let mut audio_config = AudioConfig::<kithara_hls::Hls<S>, B>::for_stream(hls_config)
            .maybe_cancel(self.cancel)
            .maybe_hint(self.hint)
            .maybe_observer(observer)
            .maybe_host_sample_rate(self.host_sample_rate)
            .decoder(self.decoder)
            .build();
        audio_config.apply(self.audio);
        Ok(audio_config)
    }

    /// Build an `HlsConfig<S>` from this resource configuration without
    /// consuming decoder or audio settings.
    pub(crate) fn build_hls_stream_config(
        &self,
        pools: PoolRegion<S>,
        initial_playlist: Option<bytes::Bytes>,
    ) -> Result<HlsConfig<S>, DecodeError> {
        let url = match self.src {
            ResourceSrc::Url(ref url) => url.clone(),
            ResourceSrc::Path(_) => {
                return Err(DecodeError::InvalidData {
                    detail: "HLS requires a URL, got a local path",
                });
            }
        };
        let downloader = self.downloader.clone().ok_or(DecodeError::InvalidData {
            detail: "a remote ResourceConfig requires a Downloader",
        })?;
        let mut hls_config = HlsConfig::for_url(url)
            .maybe_initial_playlist(initial_playlist)
            .store(self.store.clone())
            .keys(self.keys.clone())
            .downloader(downloader)
            .initial_abr_mode(self.initial_abr_mode)
            .maybe_headers(self.headers.clone())
            .maybe_discriminator(self.discriminator.clone())
            .maybe_base_url(self.hls_base_url.clone())
            .pools(pools)
            .maybe_events(self.bus.clone())
            .maybe_cancel(self.cancel.clone())
            .build();
        hls_config.apply(self.hls.clone());
        Ok(hls_config)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use kithara_assets::{AcquisitionResult, AssetResource, AssetStore, StorageBackend, WriteSide};
    use kithara_config::Config as _;
    use kithara_test_utils::kithara;

    use crate::{
        resource::{ResourceConfig, ResourceSrc},
        test_pools::{TestPools, pools},
    };

    fn config(source: &str) -> ResourceConfig<TestPools> {
        ResourceConfig::for_src(ResourceSrc::parse(source).expect("valid test source"))
            .downloader(kithara_download::Downloader::new({
                let config =
                    kithara_download::DownloaderConfig::for_client(kithara_net::HttpClient::new(
                        kithara_net::NetOptions::default(),
                        pools(),
                        kithara_platform::CancelToken::never(),
                    ));
                #[cfg(not(target_arch = "wasm32"))]
                let config = config.runtime(kithara_platform::tokio::runtime::Handle::current());
                config.build()
            }))
            .store(AssetStore::builder(pools()).build())
            .build()
    }

    /// `download_batch_size` reached the built stream through no path while
    /// `ResourceConfig` re-declared HLS knobs one by one: it never mirrored
    /// this one, so a caller going through `PlayerConfig` could not set it at
    /// all. Carrying the HLS patch whole closes that gap for every knob the
    /// crate declares, now and later.
    #[kithara::test(tokio)]
    async fn an_hls_knob_the_resource_never_declared_reaches_the_built_config() {
        let mut config = config("https://example.com/live.m3u8");
        config.hls.download_batch_size = Some(6);

        let built = config
            .build_hls_config(pools(), None, None)
            .expect("valid HLS config");

        assert_eq!(built.stream().values().download_batch_size, 6);
    }

    /// The same for the file branch: `reader_event_capacity` is a
    /// `kithara-file` knob `ResourceConfig` never mirrored.
    #[kithara::test(tokio)]
    async fn a_file_knob_the_resource_never_declared_reaches_the_built_config() {
        let mut config = config("https://example.com/song.mp3");
        config.file.reader_event_capacity = Some(512);

        let built = config.build_file_config(None, None);

        assert_eq!(built.stream().values().reader_event_capacity, 512);
    }

    /// The per-call `hint` still lands as the file source's extension: it is
    /// per-call input, read by the decoder as well, so it stays on
    /// `ResourceConfig` and is mapped into `FileConfig::extension` once here.
    #[kithara::test(tokio)]
    async fn the_per_call_hint_becomes_the_file_extension() {
        let mut config = config("https://example.com/track/stream");
        config.hint = Some("flac".to_owned());

        let built = config.build_file_config(None, None);

        assert_eq!(built.hint(), Some("flac"));
    }

    /// A document-named `extension` backs the per-call hint rather than being
    /// dropped: nothing more specific names one for a URL that carries no
    /// extension and no caller hint.
    #[kithara::test(tokio)]
    async fn a_document_extension_stands_when_nothing_more_specific_names_one() {
        let mut config = config("https://example.com/track/stream");
        config.file.extension = Some("wav".to_owned());

        let built = config.build_file_config(None, None);

        assert_eq!(built.hint(), Some("wav"));
    }

    /// The per-call hint describes this very track, so it outranks a
    /// document's blanket `file.extension` rather than losing to whichever
    /// merge ran last.
    #[kithara::test(tokio)]
    async fn the_per_call_hint_outranks_a_document_extension() {
        let mut config = config("https://example.com/track/stream");
        config.hint = Some("flac".to_owned());
        config.file.extension = Some("wav".to_owned());

        let built = config.build_file_config(None, None);

        assert_eq!(built.hint(), Some("flac"));
    }

    #[kithara::test(tokio)]
    async fn the_source_extension_outranks_a_document_extension() {
        let mut config = config("https://example.com/song.mp3");
        config.file.extension = Some("wav".to_owned());

        let built = config.build_file_config(None, None);

        assert_eq!(built.hint(), Some("mp3"));
    }

    #[kithara::test(tokio)]
    #[case("https://example.invalid/stream", Some("flac"), None, "flac")]
    #[case("https://example.invalid/stream", None, Some("wav"), "wav")]
    #[case("https://example.invalid/stream", Some("flac"), Some("wav"), "flac")]
    #[case("https://example.invalid/song.mp3", None, Some("wav"), "mp3")]
    async fn effective_extension_selects_the_cached_file_resource(
        #[case] source: &str,
        #[case] hint: Option<&str>,
        #[case] document: Option<&str>,
        #[case] extension: &str,
    ) {
        let mut config = ResourceConfig::<TestPools>::for_src(
            ResourceSrc::parse(source).expect("valid test source"),
        )
        .downloader(kithara_download::Downloader::new({
            let config =
                kithara_download::DownloaderConfig::for_client(kithara_net::HttpClient::new(
                    kithara_net::NetOptions::default(),
                    pools(),
                    kithara_platform::CancelToken::never(),
                ));
            #[cfg(not(target_arch = "wasm32"))]
            let config = config.runtime(kithara_platform::tokio::runtime::Handle::current());
            config.build()
        }))
        .store(
            AssetStore::builder(pools())
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build();
        config.hint = hint.map(str::to_owned);
        config.file.extension = document.map(str::to_owned);
        let key = config
            .asset_key(&AssetResource::Source {
                extension: extension.to_owned(),
            })
            .expect("file layout key");
        let AcquisitionResult::Pending(writer) = config
            .store()
            .acquire_resource(&key, None)
            .expect("cache acquisition")
        else {
            panic!("new cache must yield a writer");
        };
        let bytes = [1, 2, 3, 4];
        writer.write_at(0, &bytes).expect("seed cached file bytes");
        writer.commit(Some(4)).expect("commit cached file bytes");

        let built = config.build_file_config(None, None);
        let mut stream =
            kithara_stream::Stream::<kithara_file::File<TestPools>>::new(built.stream().clone())
                .await
                .expect("open the cached source");

        assert_eq!(stream.len(), Some(4));
        let mut read = [0; 4];
        stream
            .read_exact(&mut read)
            .expect("read cached source bytes");
        assert_eq!(read, bytes);
    }
}
