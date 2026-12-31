#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use dashmap::DashMap;
use futures::future::try_join_all;
use kithara_assets::{AssetResource, AssetScope, ReadSide, ResourceKey};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_download::{FetchCmd, PeerHandle};
use kithara_drm::{DecryptContext, KeyProcessor, KeyProcessorRegistry, PreparedKeyRequest};
use kithara_events::EventBus;
use kithara_net::{Headers, NetError};
use kithara_platform::{sync::Arc, time::Instant};
use url::Url;

use crate::{
    DrmEvent, HlsError, HlsEvent, HlsFailure, HlsResult, KeyFailureStage, KeySource,
    RegisteredKeyAuth, consts,
    handle::KeyPeer,
    logging::{RedactedNetError, RedactedUrl},
};

/// Provider and header-presence facts captured at the registered request.
struct RegisteredKeyRequestFacts {
    auth_token: bool,
    provider: String,
    sp_zv: bool,
}

/// DRM key fetch + processor pipeline.
///
/// Resolves optional provider processing through a [`KeyProcessorRegistry`].
/// The registry supplies a fully prepared wire request; this type owns only
/// cache coordination, fetching, validation, and processor execution.
#[derive_where::derive_where(Clone; S: HasPool<u8> + Send + Sync + 'static)]
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
pub struct KeyStore<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    keys: Arc<DashMap<Url, Bytes>>,
    scope: AssetScope<S>,
    bus: EventBus,
    key_peer: KeyPeer<S>,
    base_headers: Option<Headers>,
    #[field(with = with_origin, option_set_some, vis = "pub")]
    source_url: Option<Url>,
    key_registry: Option<KeyProcessorRegistry>,
    pools: PoolRegion<S>,
}

impl<S> KeyStore<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    #[must_use]
    pub fn new(
        downloader: PeerHandle,
        scope: AssetScope<S>,
        bus: EventBus,
        base_headers: Option<Headers>,
        key_registry: Option<KeyProcessorRegistry>,
        pools: PoolRegion<S>,
    ) -> Self {
        Self {
            key_peer: KeyPeer::new(downloader, scope.clone(), pools.clone()),
            scope,
            bus,
            base_headers,
            source_url: None,
            key_registry,
            pools,
            keys: Arc::new(DashMap::new()),
        }
    }

    fn aes128_key_urls(media_playlists: &[crate::playlist::parse::MediaPlaylist]) -> HashSet<Url> {
        let mut urls: HashSet<Url> = HashSet::new();
        for playlist in media_playlists {
            for segment in &playlist.segments {
                if let Some(ref seg_key) = segment.key
                    && matches!(
                        seg_key.method,
                        crate::playlist::parse::EncryptionMethod::Aes128
                    )
                    && let Some(ref key_info) = seg_key.key_info
                    && let Ok(seg_url) = playlist.url.join(&segment.uri)
                    && let Ok(key_url) = resolve_key_url(key_info, &seg_url)
                {
                    urls.insert(key_url);
                }
            }
        }
        urls
    }

    async fn fetch_processed_body(
        &self,
        url: &Url,
        cmd: FetchCmd,
        auth: Option<&RegisteredKeyRequestFacts>,
    ) -> HlsResult<(Bytes, Option<u64>)> {
        tracing::info!(url = %RedactedUrl::new(url), "drm key: fetching from network");
        let started_at = Instant::now();
        let resp = self.key_peer.execute(cmd).await.map_err(|error| {
            tracing::warn!(
                url = %RedactedUrl::new(url),
                error = %RedactedNetError::new(&error),
                "drm key: network fetch failed"
            );
            publish_key_fetch_failed(&self.bus, url, KeyFailureStage::Network, "key fetch failed");
            publish_decryption_error(&self.bus, "key fetch failed");
            registered_key_fetch_error(&error, auth, "key fetch failed")
        })?;
        let latency_ms = u64::try_from(started_at.elapsed().as_millis()).ok();
        let raw_key = resp.body.collect().await.map_err(|e| {
            tracing::warn!(
                url = %RedactedUrl::new(url),
                error = %RedactedNetError::new(&e),
                "drm key: body collect failed"
            );
            publish_key_fetch_failed(
                &self.bus,
                url,
                KeyFailureStage::BodyCollect,
                "key body read failed",
            );
            publish_decryption_error(&self.bus, "key body read failed");
            registered_key_fetch_error(&e, auth, "key body read failed")
        })?;
        Ok((raw_key, latency_ms))
    }

    async fn fetch_registered_key(
        &self,
        cache_key: &ResourceKey,
        url: &Url,
        registry: &KeyProcessorRegistry,
    ) -> HlsResult<Bytes> {
        if let Some(cached) = self.keys.get(url).map(|entry| entry.value().clone()) {
            publish_key_acquired(&self.bus, url, KeySource::MemCache, cached.len(), None);
            return Ok(cached);
        }

        if let Some(cached) = self.validated_key_cache(cache_key, url).await? {
            return Ok(cached);
        }

        let Some(request) = registry.prepare(url) else {
            return self.fetch_plain_key_from_network(cache_key, url).await;
        };
        let (cmd, processor, auth) = self.prepared_request(request);
        let (raw_key, latency_ms) = self.fetch_processed_body(url, cmd, auth.as_ref()).await?;
        let decrypted = self.process_key(url, &processor, raw_key)?;

        tracing::info!(
            url = %RedactedUrl::new(url),
            bytes = decrypted.len(),
            "drm key: fetched + decrypted, caching to asset store"
        );

        if let Err(error) = self.key_peer.write_back(cache_key, url, &decrypted).await {
            tracing::warn!(
                url = %RedactedUrl::new(url),
                error = %error,
                "drm key: valid final key could not be persisted; using session memory"
            );
        }

        self.keys.insert(url.clone(), decrypted.clone());
        publish_key_acquired(
            &self.bus,
            url,
            KeySource::Network,
            decrypted.len(),
            latency_ms,
        );
        Ok(decrypted)
    }

    /// Synchronous key lookup - no network I/O.
    ///
    /// Keys normally come from the in-memory map populated by a prior [`Self::get_raw_key`] call on
    /// this session. The persistent [`AssetStore`](kithara_assets::AssetStore) remains a fallback
    /// for callers that have not prefetched.
    ///
    /// # Errors
    ///
    /// Returns an error when the key has not been fetched yet.
    pub fn get_cached_key(&self, url: &Url) -> HlsResult<Bytes> {
        if let Some(cached) = self.keys.get(url).map(|entry| entry.value().clone()) {
            publish_key_acquired(&self.bus, url, KeySource::MemCache, cached.len(), None);
            return Ok(cached);
        }

        let cache_key = self.scope.key(&AssetResource::Url(url.clone()))?;
        let res = self
            .scope
            .store()
            .open_resource(&cache_key, None)
            .map_err(|_e| {
                publish_key_fetch_failed(
                    &self.bus,
                    url,
                    KeyFailureStage::Missing,
                    "key not in cache",
                );
                HlsError::KeyProcessing("key not in cache".to_string())
            })?;
        let mut buf = self.pools.get::<u8>();
        let n = res.read_into(&mut buf).map_err(|_e| {
            publish_key_fetch_failed(
                &self.bus,
                url,
                KeyFailureStage::Missing,
                "cached key read failed",
            );
            HlsError::KeyProcessing("cached key read failed".to_string())
        })?;
        if n == 0 {
            publish_key_fetch_failed(
                &self.bus,
                url,
                KeyFailureStage::Missing,
                "cached key is empty",
            );
            return Err(HlsError::KeyProcessing("cached key is empty".to_string()));
        }
        let bytes = Bytes::copy_from_slice(&buf[..n]);
        if let Err(error) = validate_aes128_key(&bytes) {
            publish_key_fetch_failed(
                &self.bus,
                url,
                KeyFailureStage::Missing,
                "cached key has invalid length",
            );
            return Err(error);
        }
        self.keys.insert(url.clone(), bytes.clone());
        publish_key_acquired(&self.bus, url, self.asset_cache_source(), bytes.len(), None);
        Ok(bytes)
    }

    /// Load the final AES-128 key through an optional prepared request and processor.
    /// Cached bytes use the original URL identity and contain only processed key material.
    ///
    /// # Errors
    /// Returns an error when the fetch or the processor fails.
    ///
    pub async fn get_raw_key(
        &self,
        url: &Url,
        _iv: Option<[u8; consts::AES_KEY_LEN]>,
    ) -> HlsResult<Bytes> {
        if let Some(cached) = self.keys.get(url).map(|entry| entry.value().clone()) {
            tracing::debug!(url = %RedactedUrl::new(url), "key: served from in-memory cache");
            publish_key_acquired(&self.bus, url, KeySource::MemCache, cached.len(), None);
            return Ok(cached);
        }

        let cache_key = self.scope.key(&AssetResource::Url(url.clone()))?;
        let store = self.scope.store().clone();
        store
            .with_resource_transaction(&cache_key, || {
                self.fetch_key_in_transaction(&cache_key, url)
            })
            .await
    }

    async fn fetch_key_in_transaction(
        &self,
        cache_key: &ResourceKey,
        url: &Url,
    ) -> HlsResult<Bytes> {
        if let Some(registry) = self.key_registry.as_ref() {
            return self.fetch_registered_key(cache_key, url, registry).await;
        }
        if let Some(cached) = self.keys.get(url).map(|entry| entry.value().clone()) {
            publish_key_acquired(&self.bus, url, KeySource::MemCache, cached.len(), None);
            return Ok(cached);
        }
        if let Some(cached) = self.validated_key_cache(cache_key, url).await? {
            return Ok(cached);
        }
        self.fetch_plain_key_from_network(cache_key, url).await
    }

    async fn fetch_plain_key_from_network(
        &self,
        cache_key: &ResourceKey,
        url: &Url,
    ) -> HlsResult<Bytes> {
        let headers = self.merged_headers(url, None);
        let started_at = Instant::now();
        let key = self
            .key_peer
            .fetch_validated_in_transaction(cache_key, url, headers, validated_key_bytes, |_| true)
            .await?;
        let latency_ms = u64::try_from(started_at.elapsed().as_millis()).ok();
        self.keys.insert(url.clone(), key.clone());
        publish_key_acquired(&self.bus, url, KeySource::Network, key.len(), latency_ms);
        Ok(key)
    }

    fn merged_headers(
        &self,
        target: &Url,
        rule_headers: Option<&HashMap<String, String>>,
    ) -> Option<Headers> {
        let base = self.base_headers.as_ref().and_then(|headers| {
            self.source_url.as_ref().map_or_else(
                || Some(headers.clone()),
                |origin| headers.for_target(origin, target),
            )
        });
        let extra = rule_headers.cloned().map(Headers::from);
        match (base, extra) {
            (None, None) => None,
            (Some(base), None) => Some(base),
            (None, Some(req)) => Some(req),
            (Some(base), Some(req)) => {
                let mut merged = base;
                for (k, v) in req.iter() {
                    merged.insert(k, v);
                }
                Some(merged)
            }
        }
    }

    /// Eagerly fetch every AES-128 key referenced by `media_playlists`,
    /// so [`Self::resolve_decrypt_ctx`] can serve them synchronously
    /// during variant construction. Cleartext playlists yield no
    /// fetches and the call resolves immediately.
    ///
    /// # Errors
    /// Returns the first [`HlsError`] from an underlying key fetch.
    pub(crate) async fn prefetch_aes128_keys(
        &self,
        media_playlists: &[crate::playlist::parse::MediaPlaylist],
    ) -> HlsResult<()> {
        let urls = Self::aes128_key_urls(media_playlists);
        let futs = urls
            .into_iter()
            .map(|url| async move { self.get_raw_key(&url, None).await.map(drop) });
        try_join_all(futs).await?;
        Ok(())
    }

    fn prepared_request(
        &self,
        request: PreparedKeyRequest,
    ) -> (FetchCmd, KeyProcessor, Option<RegisteredKeyRequestFacts>) {
        let headers = self.merged_headers(&request.url, Some(&request.headers));
        let auth = registered_key_auth_facts(request.provider, headers.as_ref());
        let cmd = FetchCmd::get(request.url).maybe_headers(headers).build();
        (cmd, request.processor, auth)
    }

    fn process_key(&self, url: &Url, processor: &KeyProcessor, raw_key: Bytes) -> HlsResult<Bytes> {
        let decrypted = processor(raw_key).map_err(|_error| {
            tracing::warn!(
                url = %RedactedUrl::new(url),
                "drm key: registry processor (decrypt) failed"
            );
            publish_key_fetch_failed(
                &self.bus,
                url,
                KeyFailureStage::Processor,
                "key processor failed",
            );
            publish_decryption_error(&self.bus, "key processor failed");
            HlsError::KeyProcessing("key processor failed".to_string())
        })?;
        if let Err(error) = validate_aes128_key(&decrypted) {
            tracing::warn!(
                url = %RedactedUrl::new(url),
                error = %error,
                "drm key: processed key has invalid length"
            );
            publish_key_fetch_failed(
                &self.bus,
                url,
                KeyFailureStage::Processor,
                "processed key has invalid length",
            );
            publish_decryption_error(&self.bus, "processed key has invalid length");
            return Err(error);
        }
        Ok(decrypted)
    }

    fn asset_cache_source(&self) -> KeySource {
        if self.scope.store().ephemeral_cache_capacity().is_some() {
            KeySource::MemCache
        } else {
            KeySource::DiskCache
        }
    }

    async fn validated_key_cache(
        &self,
        cache_key: &ResourceKey,
        url: &Url,
    ) -> HlsResult<Option<Bytes>> {
        let Some(bytes) = self.key_peer.try_cached(cache_key, url).await? else {
            return Ok(None);
        };
        if let Err(error) = validate_aes128_key(&bytes) {
            tracing::warn!(
                url = %RedactedUrl::new(url),
                error = %error,
                "drm key: cached final key is invalid; removing it before refetch"
            );
            self.key_peer.invalidate(cache_key).await?;
            return Ok(None);
        }
        let source = self.asset_cache_source();
        tracing::info!(
            url = %RedactedUrl::new(url),
            bytes = bytes.len(),
            ?source,
            "drm key: served from asset cache"
        );
        self.keys.insert(url.clone(), bytes.clone());
        publish_key_acquired(&self.bus, url, source, bytes.len(), None);
        Ok(Some(bytes))
    }

    #[must_use]
    pub fn with_options(
        downloader: PeerHandle,
        scope: AssetScope<S>,
        bus: EventBus,
        base_headers: Option<Headers>,
        options: crate::config::KeyOptions,
        pools: PoolRegion<S>,
    ) -> Self {
        Self::new(
            downloader,
            scope,
            bus,
            base_headers,
            options.key_registry,
            pools,
        )
    }
}

fn validate_aes128_key(bytes: &[u8]) -> HlsResult<()> {
    if bytes.len() == consts::AES_KEY_LEN {
        return Ok(());
    }
    Err(invalid_key_length(bytes.len()))
}

fn validated_key_bytes(bytes: &[u8]) -> HlsResult<Bytes> {
    validate_aes128_key(bytes)?;
    Ok(Bytes::copy_from_slice(bytes))
}

fn invalid_key_length(actual: usize) -> HlsError {
    HlsError::KeyProcessing(format!(
        "AES-128 key must be {} bytes, got {actual}",
        consts::AES_KEY_LEN
    ))
}

pub(crate) fn derive_iv(
    key_info: &crate::playlist::parse::KeyInfo,
    sequence: u64,
) -> [u8; consts::AES_KEY_LEN] {
    if let Some(iv) = key_info.iv {
        return iv;
    }
    let mut iv = [0u8; consts::AES_KEY_LEN];
    iv[consts::IV_SEQUENCE_OFFSET..].copy_from_slice(&sequence.to_be_bytes());
    iv
}

/// Build a [`DecryptContext`] from a pre-fetched key. Glues
/// `resolve_key_url` + `get_cached_key` + `derive_iv` into a single
/// sync step that runs after [`KeyStore::get_raw_key`] has populated the
/// cache. Caller invokes this only for AES-128 segments - the
/// presence of [`KeyInfo`](crate::playlist::parse::KeyInfo) means a key is
/// required, so every failure path here is a real error.
///
/// # Errors
/// - [`HlsError::InvalidUrl`] when the key URI cannot be resolved.
/// - [`HlsError::KeyProcessing`] when the cached key is missing,
///   empty, or not 16 bytes (AES-128 size).
pub(crate) fn resolve_decrypt_ctx<S>(
    key_store: &KeyStore<S>,
    key_info: &crate::playlist::parse::KeyInfo,
    segment_url: &Url,
    sequence: u64,
) -> HlsResult<DecryptContext>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let key_url = resolve_key_url(key_info, segment_url)?;
    let key_bytes = key_store.get_cached_key(&key_url)?;
    let key: [u8; consts::AES_KEY_LEN] = key_bytes.as_ref().try_into().map_err(|_| {
        publish_key_fetch_failed(
            &key_store.bus,
            &key_url,
            KeyFailureStage::Missing,
            "cached key has invalid length",
        );
        invalid_key_length(key_bytes.len())
    })?;
    Ok(DecryptContext::new(key, derive_iv(key_info, sequence)))
}

/// Resolve the [`DecryptContext`] for a variant's init segment.
/// Returns `None` for no init segment, cleartext init, or key resolution failure.
/// This matches the media-segment fallback policy.
pub(crate) fn resolve_init_decrypt_ctx<S>(
    key_store: &KeyStore<S>,
    playlist: &crate::playlist::parse::MediaPlaylist,
) -> Option<DecryptContext>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let init = playlist.init_segment.as_ref()?;
    let key = init.key.as_ref()?;
    if !matches!(key.method, crate::playlist::parse::EncryptionMethod::Aes128) {
        return None;
    }
    let key_info = key.key_info.as_ref()?;
    let init_url = playlist.url.join(&init.uri).ok()?;
    match resolve_decrypt_ctx(key_store, key_info, &init_url, 0) {
        Ok(ctx) => Some(ctx),
        Err(e) => {
            tracing::warn!(
                url = %RedactedUrl::new(&init_url),
                error = %e,
                "resolve_init_decrypt_ctx failed; init will be unreadable",
            );
            None
        }
    }
}

pub(crate) fn resolve_key_url(
    key_info: &crate::playlist::parse::KeyInfo,
    segment_url: &Url,
) -> HlsResult<Url> {
    let key_uri = key_info
        .uri
        .as_ref()
        .ok_or_else(|| HlsError::InvalidUrl("missing key URI".to_string()))?;

    if key_uri.starts_with("http://") || key_uri.starts_with("https://") {
        Url::parse(key_uri).map_err(|e| HlsError::InvalidUrl(format!("Invalid key URL: {e}")))
    } else {
        segment_url
            .join(key_uri)
            .map_err(|e| HlsError::InvalidUrl(format!("Failed to resolve key URL: {e}")))
    }
}

fn resolve_segment_decrypt_ctx<S>(
    key_store: &KeyStore<S>,
    media_url: &Url,
    segment: &crate::playlist::parse::MediaSegment,
) -> Option<DecryptContext>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let key = segment.key.as_ref()?;
    if !matches!(key.method, crate::playlist::parse::EncryptionMethod::Aes128) {
        return None;
    }
    let key_info = key.key_info.as_ref()?;
    let segment_url = media_url.join(&segment.uri).ok()?;
    match resolve_decrypt_ctx(key_store, key_info, &segment_url, segment.sequence) {
        Ok(ctx) => Some(ctx),
        Err(e) => {
            tracing::warn!(
                url = %RedactedUrl::new(&segment_url),
                sequence = segment.sequence,
                error = %e,
                "resolve_decrypt_ctx failed; segment will be unreadable",
            );
            None
        }
    }
}

/// Resolve one [`DecryptContext`] per segment of `playlist`, using keys pre-fetched by [`KeyStore::prefetch_aes128_keys`].
/// Cleartext segments map to `None`; AES-128 segments map to `Some(ctx)`.
/// Resolution failures log and fall back to `None`.
/// Dispatch then surfaces a decoder error instead of shipping garbage bytes.
pub(crate) fn resolve_variant_decrypt_contexts<S>(
    key_store: &KeyStore<S>,
    playlist: &crate::playlist::parse::MediaPlaylist,
) -> Vec<Option<DecryptContext>>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    playlist
        .segments
        .iter()
        .map(|segment| resolve_segment_decrypt_ctx(key_store, &playlist.url, segment))
        .collect()
}

fn publish_decryption_error(bus: &EventBus, detail: &str) {
    bus.publish(HlsEvent::Error {
        error: HlsFailure::Decryption(detail.to_string()),
    });
}

fn publish_key_acquired(
    bus: &EventBus,
    url: &Url,
    source: KeySource,
    bytes: usize,
    latency_ms: Option<u64>,
) {
    bus.publish(DrmEvent::KeyAcquired {
        source,
        bytes,
        latency_ms,
        key_host: key_host(url),
    });
}

fn publish_key_fetch_failed(bus: &EventBus, url: &Url, stage: KeyFailureStage, detail: &str) {
    bus.publish(DrmEvent::KeyFetchFailed {
        stage,
        key_host: key_host(url),
        detail: detail.to_string(),
    });
}

fn registered_key_auth_facts(
    provider: Option<String>,
    headers: Option<&Headers>,
) -> Option<RegisteredKeyRequestFacts> {
    Some(RegisteredKeyRequestFacts {
        auth_token: header_present(headers, "X-Auth-Token"),
        provider: provider.filter(|name| !name.is_empty())?,
        sp_zv: header_present(headers, "X-SP-ZV"),
    })
}

fn header_present(headers: Option<&Headers>, name: &str) -> bool {
    headers.is_some_and(|headers| {
        headers
            .iter()
            .any(|(header, value)| header.eq_ignore_ascii_case(name) && !value.is_empty())
    })
}

fn registered_key_fetch_error(
    error: &NetError,
    auth: Option<&RegisteredKeyRequestFacts>,
    fallback: &str,
) -> HlsError {
    let Some(sanitized) = sanitized_key_fetch_error(error) else {
        return HlsError::KeyProcessing(fallback.to_string());
    };
    registered_key_auth_error(auth, &sanitized).unwrap_or(HlsError::Net(sanitized))
}

fn registered_key_auth_error(
    auth: Option<&RegisteredKeyRequestFacts>,
    sanitized: &NetError,
) -> Option<HlsError> {
    let auth = auth?;
    let NetError::Status { status, .. } = sanitized.cause() else {
        return None;
    };
    let status = status.get();
    if !matches!(status, 401 | 403) {
        return None;
    }
    Some(HlsError::RegisteredKeyAuth {
        auth: RegisteredKeyAuth::new(auth.provider.clone(), status, auth.auth_token, auth.sp_zv),
        cause: sanitized.clone(),
    })
}

fn sanitized_key_fetch_error(error: &NetError) -> Option<NetError> {
    match error.cause() {
        NetError::Status {
            status,
            retry_after_secs,
            ..
        } if registered_key_fetch_keeps_status(status.get()) => Some(NetError::Status {
            status: *status,
            url: None,
            body: None,
            retry_after_secs: *retry_after_secs,
        }),
        NetError::Timeout => Some(NetError::Timeout),
        NetError::Network(_) => Some(NetError::Network("network error".to_string())),
        _ => None,
    }
}

fn registered_key_fetch_keeps_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 408 | 429 | 500..=599)
}

fn key_host(url: &Url) -> Option<String> {
    url.host_str().map(ToString::to_string)
}

#[cfg(test)]
mod tests {
    #[derive(Clone, Debug, kithara_events::EventSet)]
    enum TestEvent {
        Drm(DrmEvent),
        Hls(HlsEvent),
    }

    use std::{
        collections::HashMap,
        convert::Infallible,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use axum::{
        Router,
        body::Body,
        extract::Query,
        http::{HeaderMap, HeaderValue, StatusCode},
        response::IntoResponse,
        routing::get,
    };
    use bytes::Bytes;
    #[cfg(target_os = "android")]
    use kithara_android as _;
    use kithara_assets::{
        AcquisitionResult, AssetResource, AssetScope, AssetSource, AssetStore, StorageBackend,
        WriteSide,
    };
    use kithara_download::Peer;
    use kithara_drm::{
        DrmError, KeyProcessor, KeyProcessorRegistry, KeyRequest, KeyRequestFactory,
        KeyRequestResolver, PreparedKeyRequest,
    };
    use kithara_events::EventBus;
    use kithara_net::{NetError, NetOptions, RetryPolicy};
    use kithara_platform::{
        CancelToken,
        sync::{Arc, Notify},
        time::{Duration, Instant, timeout},
        tokio::{join, task::spawn as tokio_spawn},
    };
    use kithara_test_utils::{TestHttpServer, free_loopback_port, kithara};
    use tempfile::tempdir;

    use super::*;
    use crate::playlist::parse::parse_media_playlist;

    type TestAssetScope = AssetScope<crate::test_pools::TestPools>;
    type TestAssetStore = AssetStore<crate::test_pools::TestPools>;
    type TestKeyStore = KeyStore<crate::test_pools::TestPools>;

    struct MockPeer {
        cancel: CancelToken,
    }

    impl kithara_abr::Abr for MockPeer {
        fn cancel(&self) -> CancelToken {
            self.cancel.clone()
        }
    }

    impl Peer for MockPeer {}

    struct HostResolver {
        host: &'static str,
        request_factory: KeyRequestFactory,
    }

    impl KeyRequestResolver for HostResolver {
        fn prepare(&self, url: &Url) -> Option<PreparedKeyRequest> {
            if url.host_str() != Some(self.host) {
                return None;
            }
            let request = (self.request_factory)();
            Some(PreparedKeyRequest::new(
                url.clone(),
                request.headers,
                request.processor,
            ))
        }
    }

    struct FixedRequestResolver {
        host: &'static str,
        headers: HashMap<String, String>,
        processor: KeyProcessor,
        url: Url,
    }

    impl KeyRequestResolver for FixedRequestResolver {
        fn prepare(&self, url: &Url) -> Option<PreparedKeyRequest> {
            (url.host_str() == Some(self.host)).then(|| {
                PreparedKeyRequest::new(
                    self.url.clone(),
                    self.headers.clone(),
                    Arc::clone(&self.processor),
                )
            })
        }
    }

    fn const_factory(processor: KeyProcessor) -> KeyRequestFactory {
        Arc::new(move || KeyRequest::new(HashMap::new(), Arc::clone(&processor)))
    }

    fn registry_for(host: &'static str, processor: KeyProcessor) -> KeyProcessorRegistry {
        registry_for_factory(host, const_factory(processor))
    }

    fn registry_for_factory(
        host: &'static str,
        request_factory: KeyRequestFactory,
    ) -> KeyProcessorRegistry {
        let mut registry = KeyProcessorRegistry::new();
        registry.register(Arc::new(HostResolver {
            host,
            request_factory,
        }));
        registry
    }

    async fn spawn_key_server_with_body(body: Bytes) -> (TestHttpServer, Arc<AtomicUsize>) {
        let requests = Arc::new(AtomicUsize::new(0));
        let handler_requests = Arc::clone(&requests);
        let app = Router::new().route(
            "/key.bin",
            get(move || {
                let body = body.clone();
                let requests = Arc::clone(&handler_requests);
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    Result::<_, Infallible>::Ok(Body::from(body))
                }
            }),
        );
        (TestHttpServer::new(app).await, requests)
    }

    async fn spawn_key_server() -> TestHttpServer {
        spawn_key_server_with_body(Bytes::from_static(consts::VALID_KEY))
            .await
            .0
    }

    async fn spawn_refusing_key_server(status: StatusCode, body: &'static str) -> TestHttpServer {
        spawn_refusing_key_server_with_retry_after(status, body, None).await
    }

    async fn spawn_refusing_key_server_with_retry_after(
        status: StatusCode,
        body: &'static str,
        retry_after: Option<&'static str>,
    ) -> TestHttpServer {
        let app = Router::new().route(
            "/key.bin",
            get(move || async move {
                let mut response = (status, body).into_response();
                if let Some(value) = retry_after {
                    response
                        .headers_mut()
                        .insert("retry-after", HeaderValue::from_static(value));
                }
                response
            }),
        );
        TestHttpServer::new(app).await
    }

    fn registry_with_auth_header(host: &'static str, token: &'static str) -> KeyProcessorRegistry {
        registry_for_factory(
            host,
            Arc::new(move || {
                KeyRequest::new(
                    HashMap::from([("X-Auth-Token".to_string(), token.to_string())]),
                    Arc::new(Ok::<Bytes, DrmError>),
                )
            }),
        )
    }

    struct NamedHostResolver {
        headers: HashMap<String, String>,
        host: &'static str,
        provider: &'static str,
    }

    impl KeyRequestResolver for NamedHostResolver {
        fn prepare(&self, url: &Url) -> Option<PreparedKeyRequest> {
            (url.host_str() == Some(self.host)).then(|| {
                PreparedKeyRequest::new(
                    url.clone(),
                    self.headers.clone(),
                    Arc::new(Ok::<Bytes, DrmError>),
                )
                .with_provider(self.provider)
            })
        }
    }

    fn registry_with_named_provider(
        host: &'static str,
        provider: &'static str,
        headers: HashMap<String, String>,
    ) -> KeyProcessorRegistry {
        let mut registry = KeyProcessorRegistry::new();
        registry.register(Arc::new(NamedHostResolver {
            headers,
            host,
            provider,
        }));
        registry
    }

    async fn spawn_domain_key_server() -> (TestHttpServer, Url, Url) {
        let reversed = Bytes::from(consts::VALID_KEY.iter().rev().copied().collect::<Vec<_>>());
        let masked = Bytes::from(
            consts::VALID_KEY
                .iter()
                .map(|byte| byte ^ 0xaa)
                .collect::<Vec<_>>(),
        );
        let app = Router::new()
            .route(
                "/reversed.key",
                get(move || {
                    let body = reversed.clone();
                    async move { Result::<_, Infallible>::Ok(Body::from(body)) }
                }),
            )
            .route(
                "/masked.key",
                get(move || {
                    let body = masked.clone();
                    async move { Result::<_, Infallible>::Ok(Body::from(body)) }
                }),
            );
        let server = TestHttpServer::new(app).await;
        let port = server.base_url().port().expect("server port");
        let localhost =
            Url::parse(&format!("http://localhost:{port}/reversed.key")).expect("localhost URL");
        let loopback = server.url("/masked.key");
        (server, localhost, loopback)
    }

    async fn spawn_prepared_request_server() -> (TestHttpServer, Url, Url, Arc<AtomicUsize>) {
        let requests = Arc::new(AtomicUsize::new(0));
        let handler_requests = Arc::clone(&requests);
        let reversed = Bytes::from(consts::VALID_KEY.iter().rev().copied().collect::<Vec<_>>());
        let app = Router::new().route(
            "/wire.key",
            get(
                move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
                    let requests = Arc::clone(&handler_requests);
                    let reversed = reversed.clone();
                    async move {
                        requests.fetch_add(1, Ordering::SeqCst);
                        let authorized = headers
                            .get("X-Key-Auth")
                            .and_then(|value| value.to_str().ok())
                            == Some("authorized")
                            && query.get("session").map(String::as_str) == Some("fresh");
                        if authorized {
                            (StatusCode::OK, Body::from(reversed))
                        } else {
                            (StatusCode::UNAUTHORIZED, Body::empty())
                        }
                    }
                },
            ),
        );
        let server = TestHttpServer::new(app).await;
        let original = server.url("/original.key");
        let wire = server.url("/wire.key?session=fresh");
        (server, original, wire, requests)
    }

    #[kithara::flash(false)]
    async fn wait_for_key_request(seen: &Notify) {
        timeout(Duration::from_secs(2), seen.notified())
            .await
            .expect("the key server never received the key request");
    }

    async fn spawn_gated_key_server() -> (TestHttpServer, Arc<AtomicUsize>, Arc<Notify>, Arc<Notify>)
    {
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Notify::default());
        let release = Arc::new(Notify::default());
        let handler_requests = Arc::clone(&requests);
        let handler_seen = Arc::clone(&seen);
        let handler_release = Arc::clone(&release);
        let app = Router::new().route(
            "/key.bin",
            get(move || {
                let requests = Arc::clone(&handler_requests);
                let seen = Arc::clone(&handler_seen);
                let release = Arc::clone(&handler_release);
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    seen.notify_one();
                    release.notified().await;
                    Result::<_, Infallible>::Ok(Body::from(Bytes::from_static(consts::VALID_KEY)))
                }
            }),
        );
        (TestHttpServer::new(app).await, requests, seen, release)
    }

    fn collect_events(events: &mut kithara_events::EventReceiver<TestEvent>) -> Vec<TestEvent> {
        std::iter::from_fn(|| events.try_recv().ok())
            .map(|envelope| envelope.event)
            .collect()
    }

    fn make_store(
        bus: &EventBus,
        cancel: CancelToken,
        registry: Option<KeyProcessorRegistry>,
    ) -> TestKeyStore {
        make_store_with_options(bus, cancel, registry, NetOptions::default())
    }

    fn make_store_with_options(
        bus: &EventBus,
        cancel: CancelToken,
        registry: Option<KeyProcessorRegistry>,
        options: NetOptions,
    ) -> TestKeyStore {
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cancel(cancel.clone())
            .build();
        make_store_with_assets_and_options(bus, cancel, registry, &store, options)
    }

    fn test_scope(store: &TestAssetStore) -> TestAssetScope {
        store
            .scope::<crate::Hls<crate::test_pools::TestPools>>(&AssetSource::Remote {
                url: Url::parse("https://example.com/master.m3u8").expect("master url"),
                discriminator: Some("key-test".to_owned()),
            })
            .expect("key asset scope")
    }

    fn make_store_with_assets(
        bus: &EventBus,
        network_cancel: CancelToken,
        registry: Option<KeyProcessorRegistry>,
        store: &TestAssetStore,
    ) -> TestKeyStore {
        make_store_with_assets_and_options(
            bus,
            network_cancel,
            registry,
            store,
            NetOptions::default(),
        )
    }

    fn make_store_with_assets_and_options(
        bus: &EventBus,
        network_cancel: CancelToken,
        registry: Option<KeyProcessorRegistry>,
        store: &TestAssetStore,
        options: NetOptions,
    ) -> TestKeyStore {
        let downloader = crate::test_downloader::downloader_with_options(options, network_cancel);
        let handle = downloader.register(
            Arc::new(MockPeer {
                cancel: CancelToken::never(),
            }),
            Some(bus.clone()),
        );
        KeyStore::new(
            handle,
            test_scope(store),
            bus.clone(),
            None,
            registry,
            crate::test_pools::pools(),
        )
    }

    fn commit_key(store: &TestAssetStore, url: &Url, bytes: &[u8]) {
        let key = test_scope(store)
            .key(&AssetResource::Url(url.clone()))
            .expect("key resource path");
        let AcquisitionResult::Pending(writer) =
            store.acquire_resource(&key, None).expect("acquire key")
        else {
            panic!("fresh key must be pending");
        };
        writer.write_at(0, bytes).expect("write key");
        writer.commit(Some(bytes.len() as u64)).expect("commit key");
    }

    async fn assert_failed_persistence_keeps_prefetched_key(
        registry: Option<KeyProcessorRegistry>,
    ) {
        let (server, requests, seen, release) = spawn_gated_key_server().await;
        let url = server.url("/key.bin");
        let store_cancel = CancelToken::never();
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cancel(store_cancel.clone())
            .build();
        let bus = EventBus::new(8);
        let keys = make_store_with_assets(&bus, CancelToken::never(), registry, &store);
        let media_url = url.join("/media.m3u8").expect("media url");
        let playlist = parse_media_playlist(
            media_url,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:10,\nseg.ts\n#EXT-X-ENDLIST\n",
        )
        .expect("media playlist");
        let task_keys = keys.clone();
        let task_playlist = playlist.clone();
        let prefetch = tokio_spawn(async move {
            task_keys
                .prefetch_aes128_keys(std::slice::from_ref(&task_playlist))
                .await
        });
        wait_for_key_request(&seen).await;
        store_cancel.cancel();
        release.notify_one();

        prefetch
            .await
            .expect("prefetch task")
            .expect("network key remains usable");
        let contexts = resolve_variant_decrypt_contexts(&keys, &playlist);
        assert_eq!(contexts.len(), 1);
        assert!(contexts[0].is_some());
        assert_eq!(
            keys.get_cached_key(&url).expect("session key").as_ref(),
            consts::VALID_KEY
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[kithara::test(tokio)]
    async fn key_fetch_success_publishes_network_acquired() {
        let bus = EventBus::new(8);
        let mut events = bus.subscribe();
        let registry = registry_for("127.0.0.1", Arc::new(Ok::<Bytes, DrmError>));
        let store = make_store(&bus, CancelToken::never(), Some(registry));
        let server = spawn_key_server().await;
        let url = server.url("/key.bin");

        let key = store
            .get_raw_key(&url, None)
            .await
            .expect("key fetch succeeds");
        assert_eq!(key.as_ref(), consts::VALID_KEY);

        let events = collect_events(&mut events);
        assert!(events.iter().any(|event| matches!(
            event,
            TestEvent::Drm(DrmEvent::KeyAcquired {
                key_host: Some(host),
                source: KeySource::Network,
                bytes: 16,
                latency_ms: Some(_),
            }) if host == "127.0.0.1"
        )));
    }

    #[kithara::test(tokio)]
    async fn plain_key_fetch_success_publishes_network_acquired() {
        const VALID_KEY_BYTES: usize = consts::VALID_KEY.len();
        const TEST_BUS_CAPACITY: usize = 8;
        let bus = EventBus::new(TEST_BUS_CAPACITY);
        let mut events = bus.subscribe();
        let store = make_store(&bus, CancelToken::never(), None);
        let server = spawn_key_server().await;
        let url = server.url("/key.bin");

        let key = store
            .get_raw_key(&url, None)
            .await
            .expect("key fetch succeeds");
        assert_eq!(key.as_ref(), consts::VALID_KEY);

        let events = collect_events(&mut events);
        assert!(events.iter().any(|event| matches!(
            event,
            TestEvent::Drm(DrmEvent::KeyAcquired {
                key_host: Some(host),
                source: KeySource::Network,
                bytes: VALID_KEY_BYTES,
                latency_ms: Some(_),
            }) if host == "127.0.0.1"
        )));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, TestEvent::Drm(DrmEvent::KeyAcquired { .. })))
                .count(),
            1
        );
    }

    #[kithara::test(tokio)]
    async fn unmatched_registry_plain_key_publishes_network_acquired() {
        const VALID_KEY_BYTES: usize = consts::VALID_KEY.len();
        const TEST_BUS_CAPACITY: usize = 8;
        let bus = EventBus::new(TEST_BUS_CAPACITY);
        let mut events = bus.subscribe();
        let registry = registry_for("example.test", Arc::new(Ok::<Bytes, DrmError>));
        let store = make_store(&bus, CancelToken::never(), Some(registry));
        let server = spawn_key_server().await;
        let url = server.url("/key.bin");

        let key = store
            .get_raw_key(&url, None)
            .await
            .expect("unmatched registry key fetch succeeds");
        assert_eq!(key.as_ref(), consts::VALID_KEY);

        let events = collect_events(&mut events);
        assert!(events.iter().any(|event| matches!(
            event,
            TestEvent::Drm(DrmEvent::KeyAcquired {
                source: KeySource::Network,
                bytes: VALID_KEY_BYTES,
                latency_ms: Some(_),
                ..
            })
        )));
    }

    #[kithara::test(tokio)]
    async fn persisted_plain_key_publishes_disk_cache_acquired() {
        const VALID_KEY_BYTES: usize = consts::VALID_KEY.len();
        const TEST_BUS_CAPACITY: usize = 8;
        let (server, requests) =
            spawn_key_server_with_body(Bytes::from_static(consts::VALID_KEY)).await;
        let url = server.url("/key.bin");
        let dir = tempdir().expect("tempdir");
        let assets = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .cancel(CancelToken::never())
            .build();
        commit_key(&assets, &url, consts::VALID_KEY);
        assets.checkpoint().expect("persist key");
        drop(assets);

        let bus = EventBus::new(TEST_BUS_CAPACITY);
        let mut events = bus.subscribe();
        let reopened = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .cancel(CancelToken::never())
            .build();
        let store = make_store_with_assets(&bus, CancelToken::never(), None, &reopened);
        assert_eq!(
            store
                .get_raw_key(&url, None)
                .await
                .expect("cached key")
                .as_ref(),
            consts::VALID_KEY
        );
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        let events = collect_events(&mut events);
        assert!(events.iter().any(|event| matches!(
            event,
            TestEvent::Drm(DrmEvent::KeyAcquired {
                source: KeySource::DiskCache,
                bytes: VALID_KEY_BYTES,
                latency_ms: None,
                ..
            })
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            TestEvent::Drm(DrmEvent::KeyAcquired {
                source: KeySource::Network,
                ..
            })
        )));
    }

    #[kithara::test(tokio)]
    async fn shared_memory_store_plain_key_publishes_mem_cache_acquired() {
        const TEST_BUS_CAPACITY: usize = 8;
        let (server, requests) =
            spawn_key_server_with_body(Bytes::from_static(consts::VALID_KEY)).await;
        let url = server.url("/key.bin");
        let assets = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cancel(CancelToken::never())
            .build();
        let bus = EventBus::new(TEST_BUS_CAPACITY);
        let mut events = bus.subscribe();
        let first = make_store_with_assets(&bus, CancelToken::never(), None, &assets);
        let second = make_store_with_assets(&bus, CancelToken::never(), None, &assets);

        assert_eq!(
            first
                .get_raw_key(&url, None)
                .await
                .expect("network key")
                .as_ref(),
            consts::VALID_KEY
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let _ = collect_events(&mut events);

        assert_eq!(
            second
                .get_raw_key(&url, None)
                .await
                .expect("shared memory key")
                .as_ref(),
            consts::VALID_KEY
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let events = collect_events(&mut events);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    TestEvent::Drm(DrmEvent::KeyAcquired {
                        source: KeySource::MemCache,
                        ..
                    })
                ))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, TestEvent::Drm(DrmEvent::KeyAcquired { .. })))
                .count(),
            1
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            TestEvent::Drm(DrmEvent::KeyAcquired {
                source: KeySource::DiskCache | KeySource::Network,
                ..
            })
        )));
    }

    #[kithara::test(tokio)]
    async fn get_cached_key_from_memory_store_publishes_mem_cache_acquired() {
        const TEST_BUS_CAPACITY: usize = 8;
        const VALID_KEY_BYTES: usize = consts::VALID_KEY.len();
        let url = Url::parse("https://example.com/key.bin").expect("key URL");
        let assets = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cancel(CancelToken::never())
            .build();
        commit_key(&assets, &url, consts::VALID_KEY);
        let bus = EventBus::new(TEST_BUS_CAPACITY);
        let mut events = bus.subscribe();
        let keys = make_store_with_assets(&bus, CancelToken::never(), None, &assets);

        let bytes = keys.get_cached_key(&url).expect("cached key");
        assert_eq!(bytes.as_ref(), consts::VALID_KEY);

        let events = collect_events(&mut events);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    TestEvent::Drm(DrmEvent::KeyAcquired {
                        source: KeySource::MemCache,
                        bytes: VALID_KEY_BYTES,
                        latency_ms: None,
                        ..
                    })
                ))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, TestEvent::Drm(DrmEvent::KeyAcquired { .. })))
                .count(),
            1
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            TestEvent::Drm(DrmEvent::KeyAcquired {
                source: KeySource::DiskCache | KeySource::Network,
                ..
            })
        )));
    }

    #[kithara::test(tokio)]
    async fn domain_rules_apply_distinct_key_processors_end_to_end() {
        let (_server, localhost_url, loopback_url) = spawn_domain_key_server().await;
        let localhost_calls = Arc::new(AtomicUsize::new(0));
        let loopback_calls = Arc::new(AtomicUsize::new(0));

        let reverse_calls = Arc::clone(&localhost_calls);
        let mut registry = registry_for(
            "localhost",
            Arc::new(move |key| {
                reverse_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Bytes::from(key.iter().rev().copied().collect::<Vec<_>>()))
            }),
        );
        let mask_calls = Arc::clone(&loopback_calls);
        registry.register(Arc::new(HostResolver {
            host: "127.0.0.1",
            request_factory: const_factory(Arc::new(move |key| {
                mask_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Bytes::from(
                    key.iter().map(|byte| byte ^ 0xaa).collect::<Vec<_>>(),
                ))
            })),
        }));
        let store = make_store(&EventBus::new(8), CancelToken::never(), Some(registry));

        let localhost_key = store
            .get_raw_key(&localhost_url, None)
            .await
            .expect("localhost key");
        let loopback_key = store
            .get_raw_key(&loopback_url, None)
            .await
            .expect("loopback key");

        assert_eq!(localhost_key.as_ref(), consts::VALID_KEY);
        assert_eq!(loopback_key.as_ref(), consts::VALID_KEY);
        assert_eq!(localhost_calls.load(Ordering::SeqCst), 1);
        assert_eq!(loopback_calls.load(Ordering::SeqCst), 1);
    }

    #[kithara::test(tokio)]
    #[case::unauthorized(StatusCode::UNAUTHORIZED, 401)]
    #[case::forbidden(StatusCode::FORBIDDEN, 403)]
    async fn registered_key_auth_refusal_fails_immediately_without_secrets(
        #[case] status: StatusCode,
        #[case] code: u16,
    ) {
        const SECRET: &str = "hls-key-auth-secret-9911";
        const USER: &str = "key-user";
        let bus = EventBus::new(8);
        let mut events = bus.subscribe();
        let registry = registry_with_auth_header("127.0.0.1", SECRET);
        let store = make_store(&bus, CancelToken::never(), Some(registry));
        let server = spawn_refusing_key_server(status, SECRET).await;
        let mut url = server.url("/key.bin");
        url.set_username(USER).expect("username");
        url.set_password(Some(SECRET)).expect("password");
        url.set_query(Some(&format!("access_token={SECRET}")));

        let started = Instant::now();
        let err = timeout(Duration::from_secs(2), store.get_raw_key(&url, None))
            .await
            .expect("auth refusal must not hang")
            .expect_err("auth refusal must fail the key fetch");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "auth refusal must fail immediately"
        );
        assert!(
            matches!(
                &err,
                HlsError::Net(NetError::Status {
                    status,
                    url: None,
                    body: None,
                    ..
                }) if status.get() == code
            ),
            "registered key fetch must keep a sanitized HTTP status, got {err:?}"
        );

        let events = collect_events(&mut events);
        let display = err.to_string();
        let debug = format!("{err:?}");
        let rendered_events = format!("{events:?}");
        assert!(
            events.iter().any(|event| matches!(
                event,
                TestEvent::Drm(DrmEvent::KeyFetchFailed {
                    stage: KeyFailureStage::Network,
                    detail,
                    ..
                }) if detail == "key fetch failed"
            )),
            "network refusal must publish the key-fetch failure event, got {events:?}"
        );
        for rendered in [&display, &debug, &rendered_events] {
            assert!(
                !rendered.contains(SECRET),
                "auth refusal must not expose the secret response body, query, or userinfo: {rendered}"
            );
            assert!(
                !rendered.contains(USER),
                "auth refusal must not expose URL userinfo: {rendered}"
            );
            assert!(
                !rendered.contains("access_token"),
                "auth refusal must not expose the secret query: {rendered}"
            );
        }
    }

    #[kithara::test(tokio)]
    #[case::unauthorized(StatusCode::UNAUTHORIZED, 401, true, true)]
    #[case::forbidden(StatusCode::FORBIDDEN, 403, true, true)]
    #[case::no_auth_token(StatusCode::UNAUTHORIZED, 401, false, true)]
    #[case::no_sp_zv(StatusCode::FORBIDDEN, 403, true, false)]
    #[case::no_tokens(StatusCode::UNAUTHORIZED, 401, false, false)]
    async fn registered_named_provider_auth_refusal_keeps_safe_facts(
        #[case] status: StatusCode,
        #[case] code: u16,
        #[case] auth_token: bool,
        #[case] sp_zv: bool,
    ) {
        const SECRET: &str = "hls-key-auth-secret-9911";
        const USER: &str = "key-user";
        const PROVIDER: &str = "zvuk-prod";
        let bus = EventBus::new(8);
        let mut events = bus.subscribe();
        let registry = registry_with_named_provider(
            "127.0.0.1",
            PROVIDER,
            HashMap::from([(
                "x-sp-zv".to_string(),
                if sp_zv {
                    SECRET.to_string()
                } else {
                    String::new()
                },
            )]),
        );
        let mut store = make_store(&bus, CancelToken::never(), Some(registry));
        store.base_headers = Some(Headers::from(HashMap::from([(
            "x-auth-token".to_string(),
            if auth_token {
                SECRET.to_string()
            } else {
                String::new()
            },
        )])));
        let server = spawn_refusing_key_server(status, SECRET).await;
        let url = secret_key_url(&server, USER, SECRET);

        let err = timeout(Duration::from_secs(2), store.get_raw_key(&url, None))
            .await
            .expect("auth refusal must not hang")
            .expect_err("auth refusal must fail the key fetch");
        let facts = err
            .registered_key_auth()
            .expect("named registered refusal keeps provider facts");
        assert_eq!(facts.provider, PROVIDER);
        assert_eq!(facts.status, code);
        assert_eq!(facts.auth_token, auth_token);
        assert_eq!(facts.sp_zv, sp_zv);
        assert!(
            matches!(
                &err,
                HlsError::RegisteredKeyAuth {
                    cause: NetError::Status {
                        url: None,
                        body: None,
                        ..
                    },
                    ..
                }
            ),
            "named registered refusal must keep a sanitized HTTP cause, got {err:?}"
        );

        let events = collect_events(&mut events);
        assert_key_fetch_hides_secrets(&err, &events, SECRET, USER);
        let rendered = format!("{err:?}{err}");
        assert!(
            !rendered.contains(SECRET),
            "named registered refusal must not expose header secrets: {rendered}"
        );
    }

    #[kithara::test(tokio)]
    async fn registered_key_unrelated_status_keeps_key_processing() {
        const SECRET: &str = "hls-key-auth-secret-9911";
        const USER: &str = "key-user";
        let bus = EventBus::new(8);
        let mut events = bus.subscribe();
        let registry = registry_with_auth_header("127.0.0.1", SECRET);
        let store = make_store(&bus, CancelToken::never(), Some(registry));
        let server = spawn_refusing_key_server(StatusCode::NOT_FOUND, SECRET).await;
        let mut url = server.url("/key.bin");
        url.set_username(USER).expect("username");
        url.set_password(Some(SECRET)).expect("password");
        url.set_query(Some(&format!("access_token={SECRET}")));

        let err = timeout(Duration::from_secs(2), store.get_raw_key(&url, None))
            .await
            .expect("unrelated status must not hang")
            .expect_err("unrelated status must fail the key fetch");
        assert!(
            matches!(&err, HlsError::KeyProcessing(detail) if detail == "key fetch failed"),
            "unrelated key fetch errors must stay KeyProcessing, got {err:?}"
        );

        let events = collect_events(&mut events);
        let display = err.to_string();
        let debug = format!("{err:?}");
        let rendered_events = format!("{events:?}");
        for rendered in [&display, &debug, &rendered_events] {
            assert!(
                !rendered.contains(SECRET),
                "unrelated key fetch must not expose the secret response body, query, or userinfo: {rendered}"
            );
            assert!(
                !rendered.contains(USER),
                "unrelated key fetch must not expose URL userinfo: {rendered}"
            );
            assert!(
                !rendered.contains("access_token"),
                "unrelated key fetch must not expose the secret query: {rendered}"
            );
        }
    }

    fn secret_key_url(server: &TestHttpServer, user: &str, secret: &str) -> Url {
        let mut url = server.url("/key.bin");
        url.set_username(user).expect("username");
        url.set_password(Some(secret)).expect("password");
        url.set_query(Some(&format!("access_token={secret}")));
        url
    }

    fn assert_key_fetch_hides_secrets(
        err: &HlsError,
        events: &[TestEvent],
        secret: &str,
        user: &str,
    ) {
        let display = err.to_string();
        let debug = format!("{err:?}");
        let rendered_events = format!("{events:?}");
        for rendered in [&display, &debug, &rendered_events] {
            assert!(
                !rendered.contains(secret),
                "key fetch must not expose secret body, query, header, or userinfo: {rendered}"
            );
            assert!(
                !rendered.contains(user),
                "key fetch must not expose URL userinfo: {rendered}"
            );
            assert!(
                !rendered.contains("access_token"),
                "key fetch must not expose the secret query: {rendered}"
            );
        }
    }

    #[kithara::test(tokio)]
    #[case::too_many_requests(StatusCode::TOO_MANY_REQUESTS, 429, Some("30"), Some(30))]
    #[case::service_unavailable(StatusCode::SERVICE_UNAVAILABLE, 503, Some("10"), Some(10))]
    #[case::internal(StatusCode::INTERNAL_SERVER_ERROR, 500, None, None)]
    #[case::request_timeout(StatusCode::REQUEST_TIMEOUT, 408, None, None)]
    async fn registered_key_transient_status_keeps_sanitized_http_cause(
        #[case] status: StatusCode,
        #[case] code: u16,
        #[case] retry_after: Option<&'static str>,
        #[case] retry_after_secs: Option<u64>,
    ) {
        const SECRET: &str = "hls-key-transient-secret-7722";
        const USER: &str = "key-user";
        let bus = EventBus::new(8);
        let mut events = bus.subscribe();
        let registry = registry_with_auth_header("127.0.0.1", SECRET);
        let store = make_store(&bus, CancelToken::never(), Some(registry));
        let server = spawn_refusing_key_server_with_retry_after(status, SECRET, retry_after).await;
        let url = secret_key_url(&server, USER, SECRET);

        let err = timeout(Duration::from_secs(10), store.get_raw_key(&url, None))
            .await
            .expect("transient key fetch must not hang")
            .expect_err("transient status must fail the key fetch");
        assert!(
            matches!(
                &err,
                HlsError::Net(NetError::Status {
                    status,
                    url: None,
                    body: None,
                    retry_after_secs: got,
                    ..
                }) if status.get() == code && *got == retry_after_secs
            ),
            "registered key fetch must keep a sanitized HTTP status and Retry-After, got {err:?}"
        );

        let events = collect_events(&mut events);
        assert_key_fetch_hides_secrets(&err, &events, SECRET, USER);
    }

    #[kithara::test(tokio)]
    async fn registered_key_network_failure_keeps_sanitized_network_cause() {
        const SECRET: &str = "hls-key-network-secret-8833";
        const USER: &str = "key-user";
        let bus = EventBus::new(8);
        let mut events = bus.subscribe();
        let registry = registry_with_auth_header("127.0.0.1", SECRET);
        let store = make_store_with_options(
            &bus,
            CancelToken::never(),
            Some(registry),
            NetOptions::builder()
                .retry_policy(RetryPolicy::builder().max_retries(0).build())
                .build(),
        );
        let port = free_loopback_port().expect("loopback port");
        let mut url = Url::parse(&format!("http://127.0.0.1:{port}/key.bin")).expect("closed port");
        url.set_username(USER).expect("username");
        url.set_password(Some(SECRET)).expect("password");
        url.set_query(Some(&format!("access_token={SECRET}")));

        let err = timeout(Duration::from_secs(10), store.get_raw_key(&url, None))
            .await
            .expect("network key fetch must not hang")
            .expect_err("closed port must fail the key fetch");
        assert!(
            matches!(&err, HlsError::Net(NetError::Network(detail)) if detail == "network error"),
            "registered key fetch must keep a sanitized network cause, got {err:?}"
        );

        let events = collect_events(&mut events);
        assert_key_fetch_hides_secrets(&err, &events, SECRET, USER);
    }

    #[kithara::test]
    fn registered_key_timeout_and_network_causes_sanitize_without_backend_text() {
        const SECRET: &str = concat!(
            "https://key-user:hls-key-timeout-secret@127.0.0.1/key.bin",
            "?access_token=hls-key-timeout-secret",
        );
        let timeout = sanitized_key_fetch_error(&NetError::Timeout).expect("timeout stays typed");
        assert!(matches!(timeout, NetError::Timeout));

        let network = sanitized_key_fetch_error(&NetError::Network(SECRET.to_string()))
            .expect("network stays typed");
        assert!(
            matches!(&network, NetError::Network(detail) if detail == "network error"),
            "network sanitizer must drop backend text, got {network:?}"
        );
        let rendered = format!("{network:?}{network}");
        assert!(
            !rendered.contains("hls-key-timeout-secret") && !rendered.contains("access_token"),
            "sanitized network cause must not keep the request URL: {rendered}"
        );

        let exhausted = NetError::RetryExhausted {
            max_retries: 3,
            source: Box::new(NetError::Status {
                status: std::num::NonZeroU16::new(429).expect("non-zero status"),
                url: Some(Box::new(Url::parse(SECRET).expect("secret url"))),
                body: Some(SECRET.to_string()),
                retry_after_secs: Some(30),
            }),
        };
        let limited = sanitized_key_fetch_error(&exhausted).expect("429 stays typed");
        assert!(
            matches!(
                limited,
                NetError::Status {
                    status,
                    url: None,
                    body: None,
                    retry_after_secs: Some(30),
                } if status.get() == 429
            ),
            "spent 429 budget must keep Retry-After without URL or body, got {limited:?}"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod trace {
        use std::io::{Read as _, Seek as _};

        use kithara_test_utils::test::with_tracing_layer;
        use tracing_subscriber::Layer as _;

        use super::*;

        /// `flash(false)`: TRACE capture needs a current-thread runtime under a
        /// thread-local subscriber, and the key fetch uses live loopback HTTP.
        #[kithara::test(native, flash(false))]
        fn registered_key_http_trace_omits_sentinel_credentials() {
            const SECRET: &str = "hls-key-trace-secret-6644";
            const USER: &str = "trace-user";
            const PATH_SECRET: &str = "path-key-secret-2255";
            let output = Arc::new(tempfile::tempfile().expect("trace output"));
            let layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .without_time()
                .with_writer(Arc::clone(&output))
                .with_filter(tracing_subscriber::EnvFilter::new("trace"));
            let err = with_tracing_layer(layer, || {
                kithara_platform::tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("trace runtime")
                    .block_on(async {
                        let bus = EventBus::new(8);
                        let registry = registry_with_auth_header("127.0.0.1", SECRET);
                        let store = make_store(&bus, CancelToken::never(), Some(registry));
                        let server = TestHttpServer::new(Router::new().route(
                            "/key/{token}/key.bin",
                            get(|| async { (StatusCode::UNAUTHORIZED, SECRET) }),
                        ))
                        .await;
                        let mut url = secret_key_url(&server, USER, SECRET);
                        url.set_path(&format!("/key/{PATH_SECRET}/key.bin"));
                        timeout(Duration::from_secs(2), store.get_raw_key(&url, None))
                            .await
                            .expect("traced key fetch must not hang")
                            .expect_err("auth refusal must fail the key fetch")
                    })
            });

            let mut reader = output.try_clone().expect("trace reader");
            reader.rewind().expect("rewind trace output");
            let mut trace = String::new();
            reader
                .read_to_string(&mut trace)
                .expect("read trace output");
            assert!(
                trace.lines().any(|line| {
                    line.starts_with("TRACE ") && line.contains("fetch: outgoing FetchCmd")
                }),
                "TRACE capture must include the outgoing FetchCmd, got {trace}"
            );
            assert!(
                trace.lines().any(|line| {
                    line.trim_start().starts_with("INFO ")
                        && line.contains("drm key: fetching from network")
                }),
                "capture must include the key-fetch INFO event, got {trace}"
            );
            assert!(
                matches!(
                    &err,
                    HlsError::Net(NetError::Status {
                        status,
                        url: None,
                        body: None,
                        ..
                    }) if status.get() == 401
                ),
                "traced auth refusal must keep a sanitized HTTP status, got {err:?}"
            );
            for sentinel in [SECRET, USER, PATH_SECRET, "access_token"] {
                assert!(
                    !trace.contains(sentinel),
                    "TRACE output must omit sentinel credentials, got {trace}"
                );
            }
        }
    }

    #[kithara::test(tokio)]
    async fn prepared_request_rewrites_wire_url_and_forwards_headers() {
        let (_server, original_url, wire_url, requests) = spawn_prepared_request_server().await;
        let mut registry = KeyProcessorRegistry::new();
        registry.register(Arc::new(FixedRequestResolver {
            headers: HashMap::from([("X-Key-Auth".to_string(), "authorized".to_string())]),
            host: "127.0.0.1",
            processor: Arc::new(|key| {
                Ok(Bytes::from(key.iter().rev().copied().collect::<Vec<_>>()))
            }),
            url: wire_url,
        }));
        let store = make_store(&EventBus::new(8), CancelToken::never(), Some(registry));

        let key = store
            .get_raw_key(&original_url, None)
            .await
            .expect("prepared request key");

        assert_eq!(key.as_ref(), consts::VALID_KEY);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[kithara::test(tokio)]
    async fn persisted_final_key_does_not_prepare_fresh_request() {
        let (server, requests) =
            spawn_key_server_with_body(Bytes::from_static(consts::VALID_KEY)).await;
        let url = server.url("/key.bin");
        let dir = tempdir().expect("tempdir");
        let assets = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .cancel(CancelToken::never())
            .build();
        let bus = EventBus::new(8);

        let first_prepares = Arc::new(AtomicUsize::new(0));
        let first_counter = Arc::clone(&first_prepares);
        let first_registry = registry_for_factory(
            "127.0.0.1",
            Arc::new(move || {
                first_counter.fetch_add(1, Ordering::SeqCst);
                KeyRequest::new(HashMap::new(), Arc::new(Ok::<Bytes, DrmError>))
            }),
        );
        let first =
            make_store_with_assets(&bus, CancelToken::never(), Some(first_registry), &assets);
        assert_eq!(
            first
                .get_raw_key(&url, None)
                .await
                .expect("network key")
                .as_ref(),
            consts::VALID_KEY
        );
        assert_eq!(first_prepares.load(Ordering::SeqCst), 1);
        assets.checkpoint().expect("persist final key");
        drop(first);
        drop(assets);

        let reopened_prepares = Arc::new(AtomicUsize::new(0));
        let reopened_counter = Arc::clone(&reopened_prepares);
        let reopened_registry = registry_for_factory(
            "127.0.0.1",
            Arc::new(move || {
                reopened_counter.fetch_add(1, Ordering::SeqCst);
                KeyRequest::new(HashMap::new(), Arc::new(Ok::<Bytes, DrmError>))
            }),
        );
        let reopened_assets = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .cancel(CancelToken::never())
            .build();
        let reopened = make_store_with_assets(
            &bus,
            CancelToken::never(),
            Some(reopened_registry),
            &reopened_assets,
        );

        assert_eq!(
            reopened
                .get_raw_key(&url, None)
                .await
                .expect("cached key")
                .as_ref(),
            consts::VALID_KEY
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(reopened_prepares.load(Ordering::SeqCst), 0);
    }

    #[kithara::test(tokio)]
    async fn key_resolution_failure_publishes_hls_error() {
        let bus = EventBus::new(8);
        let mut events = bus.subscribe();
        let registry = registry_for(
            "127.0.0.1",
            Arc::new(|_bytes| Err(DrmError::KeyProcessing("fixture processor failed".into()))),
        );
        let store = make_store(&bus, CancelToken::never(), Some(registry));
        let server = spawn_key_server().await;
        let url = server.url("/key.bin");

        let err = store
            .get_raw_key(&url, None)
            .await
            .expect_err("processor fails");
        assert!(
            matches!(err, HlsError::KeyProcessing(detail) if detail.contains("key processor failed"))
        );
        let events = collect_events(&mut events);
        assert!(events.iter().any(|event| matches!(
            event,
            TestEvent::Drm(DrmEvent::KeyFetchFailed {
                key_host: Some(host),
                stage: KeyFailureStage::Processor,
                detail,
            }) if host == "127.0.0.1" && detail == "key processor failed"
        )));
        let hls_error = events
            .into_iter()
            .find(|event| matches!(event, TestEvent::Hls(HlsEvent::Error { .. })));
        assert!(matches!(
            hls_error,
            Some(TestEvent::Hls(HlsEvent::Error {
                error: HlsFailure::Decryption(detail),
            })) if detail == "key processor failed"
        ));
    }

    #[kithara::test(tokio)]
    async fn key_mem_cache_hit_publishes_mem_cache_acquired() {
        let bus = EventBus::new(8);
        let mut events = bus.subscribe();
        let prepares = Arc::new(AtomicUsize::new(0));
        let prepare_counter = Arc::clone(&prepares);
        let registry = registry_for_factory(
            "127.0.0.1",
            Arc::new(move || {
                prepare_counter.fetch_add(1, Ordering::SeqCst);
                KeyRequest::new(HashMap::new(), Arc::new(Ok::<Bytes, DrmError>))
            }),
        );
        let store = make_store(&bus, CancelToken::never(), Some(registry));
        let server = spawn_key_server().await;
        let url = server.url("/key.bin");

        let _ = store
            .get_raw_key(&url, None)
            .await
            .expect("first fetch succeeds");
        assert_eq!(prepares.load(Ordering::SeqCst), 1);
        let _ = collect_events(&mut events);
        let key = store
            .get_raw_key(&url, None)
            .await
            .expect("mem cache hit succeeds");
        assert_eq!(key.as_ref(), consts::VALID_KEY);
        assert_eq!(prepares.load(Ordering::SeqCst), 1);

        let events = collect_events(&mut events);
        assert!(events.iter().any(|event| matches!(
            event,
            TestEvent::Drm(DrmEvent::KeyAcquired {
                key_host: Some(host),
                source: KeySource::MemCache,
                bytes: 16,
                latency_ms: None,
            }) if host == "127.0.0.1"
        )));
    }

    #[kithara::test(tokio)]
    async fn corrupt_persisted_plain_key_is_invalidated_and_refetched_once() {
        let (server, requests) =
            spawn_key_server_with_body(Bytes::from_static(consts::VALID_KEY)).await;
        let url = server.url("/key.bin");
        let dir = tempdir().expect("tempdir");
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .cancel(CancelToken::never())
            .build();
        commit_key(&store, &url, b"corrupt");
        store.checkpoint().expect("persist corrupt key");
        drop(store);

        let bus = EventBus::new(8);
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .cancel(CancelToken::never())
            .build();
        let keys = make_store_with_assets(&bus, CancelToken::never(), None, &store);
        let key = keys
            .get_raw_key(&url, None)
            .await
            .expect("corrupt key must be repaired");
        assert_eq!(key.as_ref(), consts::VALID_KEY);
        assert_eq!(keys.get_cached_key(&url).expect("memory key"), key);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        store.checkpoint().expect("persist repaired key");
        drop(keys);
        drop(store);

        let reopened = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .cancel(CancelToken::never())
            .build();
        let keys = make_store_with_assets(&bus, CancelToken::never(), None, &reopened);
        assert_eq!(
            keys.get_raw_key(&url, None)
                .await
                .expect("repaired key must persist")
                .as_ref(),
            consts::VALID_KEY
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[kithara::test(tokio)]
    async fn processed_key_repair_is_serialized_across_key_stores() {
        let (server, requests) =
            spawn_key_server_with_body(Bytes::from_static(consts::VALID_KEY)).await;
        let url = server.url("/key.bin");
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cancel(CancelToken::never())
            .build();
        commit_key(&store, &url, b"corrupt");
        let bus = EventBus::new(16);
        let registry = registry_for("127.0.0.1", Arc::new(Ok::<Bytes, DrmError>));
        let first =
            make_store_with_assets(&bus, CancelToken::never(), Some(registry.clone()), &store);
        let second = make_store_with_assets(&bus, CancelToken::never(), Some(registry), &store);

        let (first, second) = join!(
            first.get_raw_key(&url, None),
            second.get_raw_key(&url, None)
        );

        assert_eq!(
            first.expect("first repaired key").as_ref(),
            consts::VALID_KEY
        );
        assert_eq!(
            second.expect("second repaired key").as_ref(),
            consts::VALID_KEY
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[kithara::test(tokio)]
    #[case(false)]
    #[case(true)]
    async fn failed_key_persistence_does_not_break_prefetch_resolution(#[case] processed: bool) {
        let registry =
            processed.then(|| registry_for("127.0.0.1", Arc::new(Ok::<Bytes, DrmError>)));
        assert_failed_persistence_keeps_prefetched_key(registry).await;
    }
}
