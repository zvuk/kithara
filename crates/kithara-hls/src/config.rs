#![forbid(unsafe_code)]

use bytes::Bytes;
use kithara_abr::AbrMode;
use kithara_assets::AssetStore;
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_config::Config;
use kithara_derive::Patch;
use kithara_download::Downloader;
use kithara_drm::KeyProcessorRegistry;
use kithara_events::EventBus;
use kithara_net::Headers;
use kithara_platform::CancelToken;
use url::Url;

/// Maximum bytes accepted for a pre-fetched entry playlist.
pub const MAX_INITIAL_PLAYLIST_BYTES: usize = 8 * 1024 * 1024;

/// Encryption key handling configuration.
///
/// DRM key processing is routed through [`KeyProcessorRegistry`]. Concrete
/// resolvers decide which URLs they handle and return prepared requests without
/// exposing provider policy to HLS.
#[derive(Clone, Debug, Default, Config)]
#[config(construction, builder(state_mod(vis = "pub")))]
#[non_exhaustive]
pub struct KeyOptions {
    /// Ordered processor resolver registry. A URL not handled by any resolver
    /// uses the raw key as plain AES-128.
    #[config(skip = "transferred to the HLS key resolver")]
    pub key_registry: Option<KeyProcessorRegistry>,
}

/// Method used for lazy exact-size probes when a file-like decoder path needs
/// byte-accurate segment offsets and `#EXT-X-BYTERANGE` is absent.
///
/// `Head` is the spec-correct default. Some WAFs (notably zvuk's stage
/// `/drm/` path) drop `HEAD` bursts with a TCP close while still
/// happily serving `GET`s, so callers can switch the probe to a
/// single-byte ranged `GET` whose `Content-Range` header carries the
/// resource total.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SizeProbeMethod {
    /// Issue `HEAD` requests (RFC-correct, what almost every CDN
    /// expects). The default.
    #[default]
    Head,
    /// Issue `GET` requests with `Range: bytes=0-0`; reads the
    /// resource total from the response's `Content-Range` header
    /// (or from `Content-Length` for non-206 responses). One byte
    /// of body per probe, but survives upstreams that reject `HEAD`.
    RangeGet,
}

/// Configuration for HLS streaming.
///
/// Used with `Stream::<Hls<S>>::new(config)`.
#[derive(Config, Patch)]
#[config(builder(start_fn = for_url))]
#[non_exhaustive]
#[derive_where::derive_where(Clone; S: HasPool<u8> + Send + Sync + 'static)]
#[derive(derive_more::Debug)]
pub struct HlsConfig<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Master playlist URL.
    #[config(skip = "transferred to the HLS stream", builder(start_fn), patch(skip))]
    pub(crate) url: Url,
    /// Entry playlist bytes fetched during source protocol detection.
    #[config(skip = "transferred to the playlist cache", patch(skip))]
    pub(crate) initial_playlist: Option<Bytes>,
    /// Initial ABR mode.
    #[config(value, builder(default), patch(skip))]
    pub(crate) initial_abr_mode: AbrMode,
    /// Shared asset store.
    #[config(skip = "transferred to the asset scope", patch(skip))]
    pub(crate) store: AssetStore<S>,
    /// Encryption key handling configuration.
    #[config(
        skip = "transferred to the key resolver",
        builder(default),
        patch(skip)
    )]
    pub(crate) keys: KeyOptions,
    /// Base URL for resolving relative playlist/segment URLs.
    #[config(skip = "transferred to the playlist cache", patch(skip))]
    pub(crate) base_url: Option<Url>,
    /// Event bus (optional - if not provided, one is created internally).
    #[config(skip = "transferred to the stream event bus", builder(name = events), patch(skip))]
    pub(crate) bus: Option<EventBus>,
    /// Cancellation token for graceful shutdown. The master `CancelToken` whose
    /// shared atomic mirror reaches [`HlsCoord`](crate::stream::HlsCoord)'s
    /// lock-free `is_cancelled()` read on the produce-core; the async-only
    /// downloader / net / asset paths derive children from its inner
    /// [`CancelToken`](kithara_platform::CancelToken).
    #[config(skip = "composed into the HLS cancel scope", patch(skip))]
    pub(crate) cancel: Option<CancelToken>,
    /// Optional cache discriminator.
    #[config(skip = "transferred to the asset scope", patch(skip))]
    pub(crate) discriminator: Option<String>,
    /// Shared downloader used for every request of this stream.
    #[config(skip = "transferred to the HLS stream", patch(skip))]
    #[debug(skip)]
    pub(crate) downloader: Downloader,
    /// Additional HTTP headers to include in all requests.
    #[config(skip = "transferred to network requests", patch(skip))]
    pub(crate) headers: Option<Headers>,
    /// Max bytes the downloader may be ahead of the reader before it pauses.
    /// `None` falls back to a ~2 `MiB` cap at the consumer site —
    /// production HLS streams need a downloader
    /// backpressure cap. Pass `Some(0)` to disable the cap explicitly.
    #[config(value)]
    pub(crate) look_ahead_bytes: Option<u64>,
    /// Buffer-pool facade shared across all components.
    #[config(skip = "transferred to HLS runtime owners", patch(skip))]
    pub(crate) pools: PoolRegion<S>,
    /// Method used by on-demand exact-size probes. Segment-aware fMP4 decode
    /// never issues these probes; file-like paths use them after a seek needs
    /// exact prefix offsets.
    #[config(value, builder(default))]
    pub(crate) size_probe_method: SizeProbeMethod,
    /// Acquire attempts a planned segment slot gets before the dispatch
    /// settles it terminally. A requeue is re-dispatched on the peer's next
    /// poll, so this counts dispatch rounds, not wall-clock time. A tmp held
    /// by a live sibling writer is exempt — that holder always settles and
    /// releases, so its retry resolves on its own.
    #[config(value, builder(default = crate::consts::DEFAULT_ACQUIRE_ATTEMPT_BUDGET))]
    pub(crate) acquire_attempt_budget: u8,
    /// Max segments to download per step. Three keep the fetcher busy across
    /// one round-trip without planning further ahead than a look-ahead cap
    /// would allow anyway.
    #[config(value, builder(default = crate::consts::DEFAULT_DOWNLOAD_BATCH_SIZE))]
    pub(crate) download_batch_size: usize,
    /// Maximum media-segment prefetch window for ephemeral HLS stores.
    /// The effective maximum is never lower than
    /// [`Self::ephemeral_cache_min_media_window`]. Sized for a shared
    /// 128-entry cache: two concurrent streams each retain 60 media and four
    /// non-media entries.
    #[config(value, builder(default = crate::consts::DEFAULT_EPHEMERAL_CACHE_MAX_MEDIA_WINDOW))]
    #[debug(skip)]
    pub(crate) ephemeral_cache_max_media_window: usize,
    /// Minimum media-segment prefetch window for ephemeral HLS stores after
    /// applying [`Self::ephemeral_cache_non_media_reserve`].
    #[config(value, builder(default = crate::consts::DEFAULT_EPHEMERAL_CACHE_MIN_MEDIA_WINDOW))]
    #[debug(skip)]
    pub(crate) ephemeral_cache_min_media_window: usize,
    /// Number of non-media HLS cache entries reserved when deriving the
    /// ephemeral media prefetch window from the store cache capacity.
    #[config(value, builder(default = crate::consts::DEFAULT_EPHEMERAL_CACHE_NON_MEDIA_RESERVE))]
    #[debug(skip)]
    pub(crate) ephemeral_cache_non_media_reserve: usize,
    /// Capacity of the event bus channel (used when `bus` is not provided).
    #[config(value, builder(default = kithara_events::DEFAULT_EVENT_BUS_CAPACITY))]
    pub(crate) event_channel_capacity: usize,
}

impl<S> HlsConfig<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Returns request headers safe to send to `target`, stripping sensitive
    /// credential headers when `target` is on a different origin than `self.url`.
    pub(crate) fn headers_for(&self, target: &Url) -> Option<Headers> {
        self.headers
            .as_ref()
            .and_then(|headers| headers.for_target(&self.url, target))
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod document_tests {
    use kithara_assets::{AssetStore, StorageBackend};
    use kithara_test_utils::kithara;

    use super::{HlsConfig, HlsConfigPatch, SizeProbeMethod};
    use crate::test_pools::{TestPools, pools};

    fn config() -> HlsConfig<TestPools> {
        HlsConfig::<TestPools>::for_url(
            "https://example.com/master.m3u8"
                .parse()
                .expect("a literal URL parses"),
        )
        .downloader(kithara_download::Downloader::new(
            kithara_download::DownloaderConfig::for_client(kithara_net::HttpClient::new(
                kithara_net::NetOptions::default(),
                pools(),
                kithara_platform::CancelToken::never(),
            ))
            .runtime(kithara_platform::tokio::runtime::Handle::current())
            .build(),
        ))
        .store(
            AssetStore::builder(pools())
                .backend(StorageBackend::Memory)
                .build(),
        )
        .pools(pools())
        .build()
    }

    /// A document that does not name this knob resolves through
    /// `SizeProbeMethod::default()` — including a runtime overlay that blanks
    /// the baked value with `~`, which types to `None` the same way an absent
    /// key does. The default is part of that contract rather than an
    /// implementation detail.
    #[kithara::test(tokio, native)]
    async fn a_silent_document_probes_with_head() {
        assert_eq!(config().size_probe_method, SizeProbeMethod::Head);
    }

    #[kithara::test(tokio, native, timeout(Long))]
    async fn a_document_sets_the_batch_size_and_leaves_the_window() {
        let patch: HlsConfigPatch =
            serde_yaml_ng::from_str("download_batch_size: 6\n").expect("the document types");
        // Seeded off the crate default so a merge that reset every unnamed
        // field could not pass this by coincidence.
        let mut config = config();
        config.ephemeral_cache_max_media_window = 41;

        config.apply(patch);

        assert_eq!(config.download_batch_size, 6);
        assert_eq!(
            config.ephemeral_cache_max_media_window, 41,
            "a key the document does not name must keep its seeded value"
        );
    }

    #[kithara::test(tokio, native)]
    async fn an_already_optional_knob_takes_a_bare_number_from_the_document() {
        let patch: HlsConfigPatch =
            serde_yaml_ng::from_str("look_ahead_bytes: 5000000\n").expect("the document types");
        let mut config = config();
        config.event_channel_capacity = 4_096;

        config.apply(patch);

        assert_eq!(
            config.look_ahead_bytes,
            Some(5_000_000),
            "an `Option<u64>` field takes the number bare, not wrapped a second time"
        );
        assert_eq!(
            config.event_channel_capacity, 4_096,
            "a silent field must keep its value"
        );
    }

    /// The per-call wiring is not reachable from a document either.
    #[kithara::test(native)]
    fn the_per_stream_input_is_not_a_document_key() {
        let error = serde_yaml_ng::from_str::<HlsConfigPatch>("discriminator: deck-0\n")
            .expect_err("per-stream input is handed over in code, not named in a document");

        assert!(error.to_string().contains("discriminator"), "{error}");
    }

    #[kithara::test(native)]
    fn an_unknown_field_is_rejected_and_named() {
        let error = serde_yaml_ng::from_str::<HlsConfigPatch>("download_batch_sizes: 6\n")
            .expect_err("a typo must not be silently ignored");

        assert!(
            error.to_string().contains("download_batch_sizes"),
            "{error}"
        );
    }
}
