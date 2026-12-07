#![forbid(unsafe_code)]

use std::marker::PhantomData;

use kithara_abr::VariantInfo;
use kithara_assets::{AssetSource, AssetStore, ResourceKey, StorageBackend};
use kithara_bufpool::HasPool;
use kithara_config::ConfigOwner;
use kithara_download::Peer;
use kithara_events::EventBus;
use kithara_platform::{
    CancelScope, CancelToken,
    sync::{Arc, OnceLock},
    time::Duration,
    tokio::sync::mpsc,
    traits::FromWithParams,
};
use kithara_stream::{
    Activity, ActivityWriter, PlayheadState, PlayheadWrite, SourceError, StreamType,
};

use super::{
    coord::{HlsCoord, HlsCoordEnv},
    source::HlsSource,
};
use crate::{
    HlsEvent, HlsFailure,
    config::HlsConfig,
    event::HlsEvents,
    handle::StreamPeer,
    peer::{HlsPeer, LiveRefresh},
    playlist::{
        KeyStore, MasterPlaylist, MediaPlaylist, ParsedMaster, PlaylistCache, PlaylistState,
        load_variant_playlists, resolve_init_decrypt_ctx, resolve_variant_decrypt_contexts,
    },
    signal::SizeSignal,
    variant::{HlsVariant, PlanCtx},
};

/// Marker type for HLS streaming.
pub struct Hls<S>(PhantomData<fn() -> S>);

/// Playlist-level metadata resolved without downloading keys or segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HlsMetadata {
    pub duration: Option<Duration>,
    pub has_protected_content: bool,
    /// The producer advertises an open media timeline.
    pub is_live: bool,
}

impl<S> Hls<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Fetch and parse the master and variant playlists to resolve duration
    /// and encryption status without prefetching keys or media segments.
    ///
    /// # Errors
    /// Returns a source error when playlist loading or parsing fails.
    pub async fn probe_metadata(config: HlsConfig<S>) -> Result<HlsMetadata, SourceError> {
        let stream_scope = CancelScope::new(config.cancel.clone());
        let cancel = stream_scope.token();
        let activity_writer = ActivityWriter::new();
        let result = kithara_platform::tokio::select! {
            biased;
            () = cancel.cancelled() => Err(SourceError::Cancelled),
            res = async {
                let peer = register_stream_peer(&config, activity_writer.reader(), &cancel)?;
                let (master, media_playlists, _) =
                    load_playlists(&peer.stream_peer, &peer.bus, &config).await?;
                let playlist_state =
                    PlaylistState::build(&master.variants[..], &media_playlists[..]);
                let metadata = HlsMetadata {
                    duration: playlist_state.track_duration(),
                    has_protected_content: has_protected_content(&media_playlists),
                    is_live: media_playlists.iter().any(|playlist| !playlist.has_end_list),
                };
                peer.bus.publish(HlsEvent::PlaylistsLoaded {
                    duration: metadata.duration,
                    has_protected_content: metadata.has_protected_content,
                    is_live: metadata.is_live,
                });
                Ok(metadata)
            } => res,
        };
        stream_scope.cancel();
        result
    }
}

fn has_protected_content(media_playlists: &[MediaPlaylist]) -> bool {
    media_playlists.iter().any(|playlist| {
        playlist
            .init_segment
            .as_ref()
            .is_some_and(|init| init.key.is_some())
            || playlist
                .segments
                .iter()
                .any(|segment| segment.key.is_some())
    })
}

struct RegisteredPeer<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    bus: EventBus,
    hls_peer: Arc<HlsPeer<S>>,
    source: AssetSource,
    stream_peer: StreamPeer<S>,
}

fn register_stream_peer<S>(
    config: &HlsConfig<S>,
    activity: Activity,
    cancel: &CancelToken,
) -> Result<RegisteredPeer<S>, SourceError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let bus = config
        .bus
        .clone()
        .unwrap_or_else(|| EventBus::new(config.event_channel_capacity));
    let source = AssetSource::Remote {
        url: config.url.clone(),
        discriminator: config.discriminator.clone(),
    };
    let scope = config
        .store
        .scope::<Hls<S>>(&source)
        .map_err(crate::HlsError::from)?;
    let hls_peer = Arc::new(HlsPeer::new(
        activity,
        config.initial_abr_mode,
        cancel.clone(),
    ));
    let stream_peer = StreamPeer::register(
        &config.downloader,
        Arc::clone(&hls_peer) as Arc<dyn Peer>,
        bus.clone(),
        scope,
    );
    Ok(RegisteredPeer {
        bus,
        hls_peer,
        source,
        stream_peer,
    })
}

fn effective_look_ahead_segments<S>(config: &HlsConfig<S>) -> Option<usize>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let capacity = config.store.ephemeral_cache_capacity()?;
    let maximum = config
        .ephemeral_cache_max_media_window
        .max(config.ephemeral_cache_min_media_window);
    let bounded = capacity
        .get()
        .saturating_sub(config.ephemeral_cache_non_media_reserve)
        .max(config.ephemeral_cache_min_media_window)
        .min(maximum);
    Some(capacity.get().min(bounded))
}

impl<S> StreamType for Hls<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    type Config = HlsConfig<S>;
    type Events = EventBus;
    type Source = HlsSource<S>;

    /// Builds a single readiness-gate handle shared by the off-RT `wait_range(_, None)` park and
    /// the late-bound audio-worker wake.
    async fn create(mut config: Self::Config) -> Result<Self::Source, SourceError> {
        let stream_scope = CancelScope::new(config.cancel.clone());
        let cancel = stream_scope.token();
        let playhead = Arc::new(PlayheadState::new());
        let activity_writer = ActivityWriter::new();
        let RegisteredPeer {
            bus,
            hls_peer,
            source,
            stream_peer,
        } = register_stream_peer(&config, activity_writer.reader(), &cancel)?;
        let (evict_tx, evict_rx) = mpsc::unbounded_channel::<ResourceKey>();

        let (master, media_playlists, loaders) =
            load_playlists(&stream_peer, &bus, &config).await?;

        let is_live = media_playlists
            .iter()
            .any(|playlist| !playlist.has_end_list);
        if is_live {
            config.store = live_memory_store(&config, cancel.clone(), bus.clone());
        }
        let scope = config
            .store
            .scope::<Self>(&source)
            .map_err(crate::HlsError::from)?;
        let invalidation_guard = config
            .store
            .subscribe_eviction(Arc::from(scope.asset_root()), evict_tx);
        let config = Arc::new(config);

        let key_store = KeyStore::with_options(
            stream_peer.peer_handle(),
            scope.clone(),
            bus.clone(),
            config.headers.clone(),
            config.keys.clone(),
            config.pools.clone(),
        );

        let playlist_state = Arc::new(PlaylistState::build(
            &master.variants[..],
            &media_playlists[..],
        ));
        let duration = playlist_state.track_duration();
        let protected = has_protected_content(&media_playlists);
        playhead.set_duration(duration);
        bus.publish(HlsEvent::PlaylistsLoaded {
            duration,
            has_protected_content: protected,
            is_live,
        });

        let abr_variants: Vec<VariantInfo> = FromWithParams::build(&master, &media_playlists[..]);
        hls_peer.set_abr_variants(abr_variants);

        key_store
            .prefetch_aes128_keys(&media_playlists)
            .await
            .map_err(SourceError::from)?;
        let look_ahead_segments = effective_look_ahead_segments(&config);

        let signal = SizeSignal::new(
            Arc::new(kithara_platform::sync::CondvarGate::default()),
            Arc::new(OnceLock::new()),
        );
        let emit = Arc::new(HlsEvents::new(bus.clone(), 256));

        let lane = kithara_platform::SerialLane::default();
        let plan_ctx = PlanCtx {
            lane: lane.clone(),
            config: Arc::clone(&config),
            look_ahead_segments,
            bus: bus.clone(),
            scope: scope.clone(),
            signal: signal.clone(),
        };

        let variants: Vec<Arc<HlsVariant<S>>> = media_playlists
            .iter()
            .enumerate()
            .map(|(idx, mp)| {
                let init_decrypt_ctx = resolve_init_decrypt_ctx(&key_store, mp);
                let decrypt_contexts = resolve_variant_decrypt_contexts(&key_store, mp);
                HlsVariant::try_build(&playlist_state)
                    .playlist(mp)
                    .ctx(&plan_ctx)
                    .decrypt_contexts(&decrypt_contexts)
                    .init_decrypt_ctx(init_decrypt_ctx)
                    .variant_idx(idx)
                    .call()
            })
            .collect::<crate::HlsResult<Vec<_>>>()?;
        let variants: Arc<[Arc<HlsVariant<S>>]> = variants.into();

        let coord = Arc::new(HlsCoord::new(
            HlsCoordEnv {
                lane,
                signal,
                cancel: cancel.clone(),
                scope,
                config,
                look_ahead_segments,
                emit: Arc::clone(&emit),
            },
            playhead,
            activity_writer,
            stream_peer.peer_handle().abr().clone(),
            hls_peer.abr_state(),
            Arc::clone(&variants),
        ));

        let mut source = HlsSource::new(Arc::clone(&coord), emit, stream_scope);

        let refresh = LiveRefresh::new(loaders, master, key_store, &media_playlists);
        hls_peer.activate(coord, evict_rx, refresh);

        source.set_peer_handle(stream_peer.peer_handle());
        source.set_hls_peer(hls_peer);
        source.set_invalidation_guard(invalidation_guard);

        Ok(source)
    }

    fn event_bus(config: &Self::Config) -> Option<Self::Events> {
        config.bus.clone()
    }
}

/// Build the playlist cache and load the master plus every variant media
/// playlist (master order).
async fn load_playlists<S>(
    stream_peer: &StreamPeer<S>,
    bus: &EventBus,
    config: &HlsConfig<S>,
) -> Result<
    (
        ParsedMaster,
        Vec<MediaPlaylist>,
        Vec<crate::playlist::variant_playlist::VariantPlaylist<S>>,
    ),
    SourceError,
>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let playlist_cache = PlaylistCache::new(
        stream_peer.scope(),
        stream_peer.peer_handle(),
        config.pools.clone(),
    );
    playlist_cache.set_base_url(config.base_url.clone());
    playlist_cache.set_headers(config.headers.clone());

    let master_playlist = MasterPlaylist::new(
        playlist_cache.clone(),
        &stream_peer.scope(),
        config.url.clone(),
    )
    .map_err(SourceError::from)?;
    let master_key = master_playlist.key().clone();
    let master = master_playlist.load().await.map_err(|err| {
        publish_playlist_error(bus, &err);
        SourceError::from(err)
    })?;

    let (media_playlists, loaders) = load_variant_playlists(
        &playlist_cache,
        &stream_peer.scope(),
        &config.url,
        &master_key,
        &master.variants,
    )
    .await
    .map_err(|err| {
        publish_playlist_error(bus, &err);
        SourceError::from(err)
    })?;

    playlist_cache
        .persist_master(&master_key, &config.url)
        .await
        .map_err(SourceError::from)?;
    Ok((master, media_playlists, loaders))
}

fn live_memory_store<S>(config: &HlsConfig<S>, cancel: CancelToken, bus: EventBus) -> AssetStore<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let options = config.store.config();
    AssetStore::builder(config.pools.clone())
        .backend(StorageBackend::Memory)
        .cancel(cancel)
        .event_bus(bus)
        .maybe_layouts(options.layouts.clone())
        .maybe_cache_capacity(options.cache_capacity)
        .maybe_max_bytes(options.max_bytes)
        .maybe_mem_resource_capacity(options.mem_resource_capacity)
        .maybe_processing_chunk_size(options.processing_chunk_size)
        .maybe_processing_gate_poll_interval(options.processing_gate_poll_interval)
        .build()
}

fn publish_playlist_error(bus: &EventBus, err: &crate::HlsError) {
    if let crate::HlsError::PlaylistParse(detail) = err {
        bus.publish(HlsEvent::Error {
            error: HlsFailure::Playlist(detail.clone()),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use kithara_assets::{
        AcquisitionResult, AssetResource, AssetSource, AssetStore, ReadSide, ResourceKey,
        StorageBackend, WriteSide,
    };
    use kithara_platform::time::Duration;
    use kithara_test_utils::kithara;
    use url::Url;

    use super::*;

    fn config_with_store(
        store: AssetStore<crate::test_pools::TestPools>,
    ) -> HlsConfig<crate::test_pools::TestPools> {
        let url = Url::parse("https://example.com/master.m3u8").expect("valid test URL");
        HlsConfig::for_url(url)
            .downloader(kithara_download::Downloader::new({
                let config =
                    kithara_download::DownloaderConfig::for_client(kithara_net::HttpClient::new(
                        kithara_net::NetOptions::default(),
                        crate::test_pools::pools(),
                        CancelToken::never(),
                    ));
                #[cfg(not(target_arch = "wasm32"))]
                let config = config.runtime(kithara_platform::tokio::runtime::Handle::current());
                config.build()
            }))
            .store(store)
            .pools(crate::test_pools::pools())
            .build()
    }

    fn config_with_capacity(capacity: usize) -> HlsConfig<crate::test_pools::TestPools> {
        let capacity = NonZeroUsize::new(capacity).expect("test capacity must be non-zero");
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cache_capacity(capacity)
            .build();
        config_with_store(store)
    }

    fn assert_live_memory_store_preserves_max_bytes(
        source_store: AssetStore<crate::test_pools::TestPools>,
    ) {
        let config = config_with_store(source_store);
        let capacity = NonZeroUsize::new(128).expect("test capacity must be non-zero");
        let live_store = live_memory_store(&config, CancelToken::never(), EventBus::new(16));
        let options = live_store.config();

        assert_eq!(options.cache_capacity, Some(capacity));
        assert_eq!(options.max_bytes, Some(8));
        assert_eq!(options.mem_resource_capacity, Some(16));
        assert_eq!(options.processing_chunk_size, Some(4096));
        assert_eq!(
            options.processing_gate_poll_interval,
            Some(Duration::from_millis(25)),
        );

        let source = AssetSource::Remote {
            url: Url::parse("https://example.com/live-max-bytes.m3u8").expect("valid test URL"),
            discriminator: None,
        };
        let scope = live_store
            .scope::<Hls<crate::test_pools::TestPools>>(&source)
            .expect("live scope");
        let keys: Vec<ResourceKey> = (0..3)
            .map(|idx| {
                let url = Url::parse(&format!("https://example.com/track_{idx}.mp3"))
                    .expect("valid track URL");
                scope
                    .key(&AssetResource::Url(url))
                    .expect("valid resource key")
            })
            .collect();
        for key in &keys {
            let AcquisitionResult::Pending(writer) = live_store
                .acquire_resource(key, None)
                .expect("acquire memory resource")
            else {
                panic!("expected Pending writer");
            };
            writer.write_at(0, b"12345678").expect("write resource");
            writer.commit(Some(8)).expect("commit resource");
        }

        assert!(live_store.open_resource(&keys[0], None).is_err());
        assert!(live_store.open_resource(&keys[1], None).is_err());
        assert_eq!(
            live_store
                .open_resource(&keys[2], None)
                .expect("latest resource retained")
                .len(),
            Some(8),
        );
    }

    #[kithara::test(tokio)]
    async fn live_memory_store_preserves_and_enforces_max_bytes_from_memory() {
        let capacity = NonZeroUsize::new(128).expect("test capacity must be non-zero");
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cache_capacity(capacity)
            .max_bytes(8)
            .mem_resource_capacity(16)
            .processing_chunk_size(4096)
            .processing_gate_poll_interval(Duration::from_millis(25))
            .build();
        assert_live_memory_store_preserves_max_bytes(store);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[kithara::test(tokio)]
    async fn live_memory_store_preserves_and_enforces_max_bytes_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let capacity = NonZeroUsize::new(128).expect("test capacity must be non-zero");
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .cache_capacity(capacity)
            .max_bytes(8)
            .mem_resource_capacity(16)
            .processing_chunk_size(4096)
            .processing_gate_poll_interval(Duration::from_millis(25))
            .build();
        assert_live_memory_store_preserves_max_bytes(store);
    }

    #[kithara::test(tokio)]
    async fn default_window_keeps_two_streams_within_shared_capacity() {
        let config = config_with_capacity(128);

        assert_eq!(effective_look_ahead_segments(&config), Some(60));
    }

    #[kithara::test(tokio)]
    async fn window_preserves_reserve_below_default_maximum() {
        let config = config_with_capacity(63);

        assert_eq!(effective_look_ahead_segments(&config), Some(59));
    }

    #[kithara::test(tokio)]
    async fn window_preserves_minimum_until_capacity_is_exhausted() {
        let at_minimum = config_with_capacity(3);
        let below_minimum = config_with_capacity(2);

        assert_eq!(effective_look_ahead_segments(&at_minimum), Some(3));
        assert_eq!(effective_look_ahead_segments(&below_minimum), Some(2));
    }

    #[kithara::test(tokio)]
    async fn configured_maximum_bounds_the_window() {
        let mut config = config_with_capacity(128);
        config.ephemeral_cache_max_media_window = 10;

        assert_eq!(effective_look_ahead_segments(&config), Some(10));
    }

    #[kithara::test(tokio)]
    async fn configured_minimum_takes_precedence_over_smaller_maximum() {
        let mut config = config_with_capacity(128);
        config.ephemeral_cache_min_media_window = 8;
        config.ephemeral_cache_max_media_window = 2;

        assert_eq!(effective_look_ahead_segments(&config), Some(8));
    }
}
