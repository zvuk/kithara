#![forbid(unsafe_code)]

use bytes::Bytes;
use dashmap::DashMap;
use kithara_assets::{AssetScope, ResourceKey};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_config::Config;
use kithara_download::PeerHandle;
use kithara_net::Headers;
use kithara_platform::{
    sync::{Arc, RwLock},
    tokio::sync::OnceCell,
};
use tracing::warn;
use url::Url;

use super::{
    location::PlaylistLocation,
    parse::{MediaPlaylist, ParsedMaster, VariantId, parse_master_playlist, parse_media_playlist},
};
use crate::{HlsError, HlsResult, handle::PlaylistPeer};

/// Playlist fetch + parse + disk cache.
///
/// Clone-friendly: all mutable state lives behind `Arc`, so clones see
/// the same master/media `OnceCell` buckets and configured headers/URLs.
#[derive_where::derive_where(Clone; S: HasPool<u8> + Send + Sync + 'static)]
pub struct PlaylistCache<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Cache-wide config (headers, master URL, base URL override). Held
    /// behind `Arc<RwLock<...>>` so clones see the same builder
    /// mutations.
    config: Arc<RwLock<PlaylistConfig>>,
    master: Arc<OnceCell<Bytes>>,
    /// Per-variant media-playlist `OnceCell` buckets. `DashMap`
    /// fine-grained locks keep parallel variants out of each other's
    /// critical sections.
    media: Arc<DashMap<VariantId, Arc<OnceCell<MediaPlaylist>>>>,
    /// Cache-first + downloader pipeline for `.m3u8` playlist bodies.
    fetch: PlaylistPeer<S>,
}

#[derive(Default, Clone, Config)]
#[config(fields(value))]
struct PlaylistConfig {
    base_url: Option<Url>,
    headers: Option<Headers>,
    source_url: Option<Url>,
}

impl<S> PlaylistCache<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    #[must_use]
    pub fn new(scope: AssetScope<S>, downloader: PeerHandle, pools: PoolRegion<S>) -> Self {
        Self {
            fetch: PlaylistPeer::new(downloader, scope, pools),
            config: Arc::new(RwLock::new(PlaylistConfig::builder().build())),
            master: Arc::new(OnceCell::default()),
            media: Arc::new(DashMap::new()),
        }
    }

    /// Seed the entry response without fetching the same URL again.
    ///
    /// # Errors
    /// Returns playlist validation errors before publishing any cache state.
    pub async fn seed_master(&self, url: &Url, bytes: Bytes) -> HlsResult<()> {
        if bytes.len() > crate::config::MAX_INITIAL_PLAYLIST_BYTES {
            return Err(HlsError::Net(kithara_net::NetError::TooLarge {
                bytes: bytes.len() as u64,
                limit: crate::config::MAX_INITIAL_PLAYLIST_BYTES as u64,
            }));
        }
        let (_, media) = Self::parse_entry(url, &bytes)?;
        if let Some(media) = media {
            let cell = self
                .media
                .entry(VariantId(0))
                .or_insert_with(|| Arc::new(OnceCell::default()))
                .clone();
            cell.get_or_init(|| async { media }).await;
        }
        self.master.get_or_init(|| async { bytes }).await;
        Ok(())
    }

    async fn cached_media_complete(
        &self,
        master: &ParsedMaster,
        master_key: &ResourceKey,
        master_url: &Url,
    ) -> HlsResult<bool> {
        if master.variants.is_empty() {
            return Ok(false);
        }
        for variant in &master.variants {
            let Ok(url) = self.resolve_url(master_url, &variant.uri) else {
                return Ok(false);
            };
            let location =
                PlaylistLocation::for_variant(self.fetch.scope(), master_url, master_key, url)?;
            let Some(bytes) = self.fetch.try_cached(&location.key, &location.url).await? else {
                return Ok(false);
            };
            if !parse_media_playlist(location.url, &bytes).is_ok_and(|media| media.has_end_list) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn entry_complete(
        &self,
        (master, media): &(ParsedMaster, Option<MediaPlaylist>),
        key: &ResourceKey,
        url: &Url,
    ) -> HlsResult<bool> {
        match media {
            Some(media) => Ok(media.has_end_list),
            None => self.cached_media_complete(master, key, url).await,
        }
    }

    async fn fetch_and_parse<T, F, C>(
        &self,
        key: &ResourceKey,
        url: &Url,
        parse: F,
        cacheable: C,
    ) -> HlsResult<T>
    where
        F: Fn(&[u8]) -> HlsResult<T>,
        C: Fn(&T) -> bool,
    {
        self.fetch
            .fetch_validated(key, url, self.headers_for(url), parse, cacheable)
            .await
    }

    async fn fetch_master(&self, key: &ResourceKey, url: &Url) -> HlsResult<Bytes> {
        let store = self.fetch.scope().store().clone();
        let fetched: HlsResult<_> = store
            .with_resource_transaction(key, || async {
                if let Some(bytes) = self.fetch.try_cached(key, url).await? {
                    if let Ok(entry) = Self::parse_entry(url, &bytes)
                        && self.entry_complete(&entry, key, url).await?
                    {
                        return Ok((bytes, entry.1));
                    }
                    self.fetch.invalidate(key).await?;
                }
                let (bytes, media) = self
                    .fetch
                    .fetch_validated_in_transaction(
                        key,
                        url,
                        self.headers_for(url),
                        |bytes| {
                            let (_, media) = Self::parse_entry(url, bytes)?;
                            Ok((Bytes::copy_from_slice(bytes), media))
                        },
                        |_| false,
                    )
                    .await?;
                self.persist_complete_master(key, url, &bytes).await?;
                Ok((bytes, media))
            })
            .await;
        let (bytes, media) = fetched?;
        if let Some(media) = media {
            let cell = self
                .media
                .entry(VariantId(0))
                .or_insert_with(|| Arc::new(OnceCell::default()))
                .clone();
            cell.get_or_init(|| async { media }).await;
        }
        Ok(bytes)
    }

    #[must_use]
    pub fn headers(&self) -> Option<Headers> {
        self.config.read().headers.clone()
    }

    #[must_use]
    pub fn headers_for(&self, target: &Url) -> Option<Headers> {
        let config = self.config.read();
        let headers = config.headers.as_ref()?;
        config.source_url.as_ref().map_or_else(
            || Some(headers.clone()),
            |origin| headers.for_target(origin, target),
        )
    }

    /// Reuse a parsed master within this source. Persistent reuse requires
    /// complete cached media playlists for every advertised variant.
    ///
    /// # Errors
    /// Returns an error when fetching or parsing fails.
    pub async fn master_playlist(&self, key: &ResourceKey, url: &Url) -> HlsResult<ParsedMaster> {
        let master = self
            .master
            .get_or_try_init(|| self.fetch_master(key, url))
            .await?;
        let (parsed, _) = Self::parse_entry(url, master)?;
        Ok(parsed)
    }

    /// Load and parse the media playlist for `variant_id`. Deduplicated
    /// through a per-variant `OnceCell`.
    ///
    /// # Errors
    /// Returns an error when fetching or parsing fails.
    pub async fn media_playlist(
        &self,
        key: &ResourceKey,
        url: &Url,
        variant_id: VariantId,
    ) -> HlsResult<MediaPlaylist> {
        let cell: Arc<OnceCell<MediaPlaylist>> = self
            .media
            .entry(variant_id)
            .or_insert_with(|| Arc::new(OnceCell::default()))
            .clone();

        let playlist = cell
            .get_or_try_init(|| async {
                self.fetch_and_parse(
                    key,
                    url,
                    |bytes| parse_media_playlist(url.clone(), bytes),
                    |playlist| playlist.has_end_list,
                )
                .await
            })
            .await?;
        let playlist = playlist.clone();
        if !playlist.has_end_list {
            self.media
                .remove_if(&variant_id, |_, current| Arc::ptr_eq(current, &cell));
        }
        Ok(playlist)
    }

    fn parse_entry(url: &Url, bytes: &[u8]) -> HlsResult<(ParsedMaster, Option<MediaPlaylist>)> {
        let text = std::str::from_utf8(bytes)
            .map_err(|error| HlsError::PlaylistParse(error.to_string()))?;
        if text
            .lines()
            .any(|line| line.starts_with("#EXT-X-TARGETDURATION:"))
        {
            let media = parse_media_playlist(url.clone(), bytes)?;
            let variant = super::VariantStream {
                bandwidth: None,
                codec: None,
                name: None,
                uri: url.to_string(),
                id: VariantId(0),
            };
            Ok((
                ParsedMaster {
                    variants: vec![variant],
                },
                Some(media),
            ))
        } else {
            Ok((parse_master_playlist(bytes)?, None))
        }
    }

    async fn persist_complete_master(
        &self,
        key: &ResourceKey,
        url: &Url,
        bytes: &Bytes,
    ) -> HlsResult<()> {
        let entry = Self::parse_entry(url, bytes)?;
        if self.entry_complete(&entry, key, url).await?
            && let Err(error) = self.fetch.write_back(key, url, bytes).await
        {
            warn!(%error, "kithara-hls: complete master could not be persisted");
        }
        Ok(())
    }

    pub(crate) async fn persist_master(&self, key: &ResourceKey, url: &Url) -> HlsResult<()> {
        let bytes = self
            .master
            .get_or_try_init(|| self.fetch_master(key, url))
            .await?;
        let store = self.fetch.scope().store().clone();
        store
            .with_resource_transaction(key, || self.persist_complete_master(key, url, bytes))
            .await
    }

    pub(crate) async fn reload_media_playlist(
        &self,
        key: &ResourceKey,
        url: &Url,
    ) -> HlsResult<MediaPlaylist> {
        let bytes = self.fetch.download(key, url, self.headers_for(url)).await?;
        parse_media_playlist(url.clone(), &bytes)
    }

    /// Resolve a possibly-relative target URL against `base`, honoring
    /// any override base URL configured on the cache.
    ///
    /// # Errors
    /// Returns an error when URL joining fails.
    pub fn resolve_url(&self, base: &Url, target: &str) -> HlsResult<Url> {
        let base_override = self.config.read().base_url.clone();
        let resolved = if let Some(base_url) = base_override {
            base_url.join(target).map_err(|e| {
                HlsError::InvalidUrl(format!("Failed to resolve URL with base override: {e}"))
            })?
        } else {
            base.join(target)
                .map_err(|e| HlsError::InvalidUrl(format!("Failed to resolve URL: {e}")))?
        };
        Ok(resolved)
    }

    pub fn set_base_url(&self, url: Option<Url>) {
        self.config.write().base_url = url;
    }

    pub fn set_headers(&self, headers: Option<Headers>) {
        self.config.write().headers = headers;
    }

    pub fn set_source_url(&self, source_url: Option<Url>) {
        self.config.write().source_url = source_url;
    }
}
