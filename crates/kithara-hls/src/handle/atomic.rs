#![forbid(unsafe_code)]

use std::{
    io::{self, ErrorKind},
    marker::PhantomData,
};

use bytes::Bytes;
use kithara_assets::{
    AcquisitionResult, AssetScope, AssetWriter, AssetsError, ReadSide, ResourceKey, WriteSide,
};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_download::{FetchCmd, FetchResponse, PeerHandle, reject_html_response};
use kithara_net::{Headers, NetError};
use kithara_platform::tokio::task::spawn_sync;
use tracing::{
    Span, debug,
    dispatcher::{get_default, with_default},
    warn,
};
use url::Url;

use crate::{HlsError, HlsResult, logging::RedactedUrl};

/// Marker for a small atomic resource fetched through the disk cache +
/// unified downloader pipeline. The associated `KIND` is used for the
/// asset-store / tracing tag.
pub(crate) trait AtomicResource {
    const KIND: &'static str;
}

#[derive(Clone, Copy)]
pub(crate) struct Playlist;

#[derive(Clone, Copy)]
pub(crate) struct Key;

impl AtomicResource for Playlist {
    const KIND: &'static str = "playlist";
}

impl AtomicResource for Key {
    const KIND: &'static str = "key";
}

/// Typed handle for fetching a small atomic body (playlist or DRM key)
/// through the disk cache + unified downloader pipeline.
#[derive_where::derive_where(Clone; S: HasPool<u8> + Send + Sync + 'static)]
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct AtomicFetch<R, S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    #[field(get, vis = "pub(crate)")]
    scope: AssetScope<S>,
    downloader: PeerHandle,
    _marker: PhantomData<R>,
    pools: PoolRegion<S>,
}

pub(crate) type PlaylistPeer<S> = AtomicFetch<Playlist, S>;
pub(crate) type KeyPeer<S> = AtomicFetch<Key, S>;

impl<R, S> AtomicFetch<R, S>
where
    R: AtomicResource,
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) const fn new(
        downloader: PeerHandle,
        scope: AssetScope<S>,
        pools: PoolRegion<S>,
    ) -> Self {
        Self {
            downloader,
            scope,
            pools,
            _marker: PhantomData,
        }
    }

    pub(crate) async fn download(
        &self,
        key: &ResourceKey,
        url: &Url,
        headers: Option<Headers>,
    ) -> HlsResult<Bytes> {
        debug!(
            url = %RedactedUrl::new(url),
            asset_root = %self.scope.asset_root(),
            rel_path = %rel_path_for_log(key),
            resource_kind = R::KIND,
            "kithara-hls: fetching from network"
        );
        download_atomic_bytes(&self.downloader, url.clone(), headers).await
    }

    /// Execute a custom fetch command through the underlying downloader.
    ///
    /// # Errors
    /// Returns the underlying [`NetError`] when the fetch fails.
    pub(crate) async fn execute(&self, cmd: FetchCmd) -> Result<FetchResponse, NetError> {
        self.downloader.execute(cmd).await
    }

    pub(crate) async fn invalidate(&self, key: &ResourceKey) -> HlsResult<()> {
        let offload = self.needs_blocking_io(key);
        let store = self.scope.store().clone();
        let key = key.clone();
        run_store_io(offload, move || {
            store.remove_resource(&key)?;
            Ok(())
        })
        .await
    }

    fn needs_blocking_io(&self, key: &ResourceKey) -> bool {
        key.is_absolute() || self.scope.store().ephemeral_cache_capacity().is_none()
    }

    /// Try to read the resource from the cache. Returns `Ok(Some(bytes))`
    /// on a cache hit, `Ok(None)` on miss.
    ///
    /// # Errors
    /// Returns an error when the cache read fails.
    pub(crate) async fn try_cached(
        &self,
        key: &ResourceKey,
        url: &Url,
    ) -> HlsResult<Option<Bytes>> {
        let offload = self.needs_blocking_io(key);
        let scope = self.scope.clone();
        let pools = self.pools.clone();
        let key = key.clone();
        let url = url.clone();
        run_store_io(offload, move || {
            let rel_path = rel_path_for_log(&key);
            try_read_cached(&scope, &pools, &key, &url, rel_path, R::KIND)
        })
        .await
    }

    /// Cache `bytes` under the URL's resource key.
    /// Acquires the writer after the bytes are in hand. An already committed
    /// resource is left unchanged.
    ///
    /// # Errors
    /// Returns an error when acquiring the resource fails.
    pub(crate) async fn write_back(
        &self,
        key: &ResourceKey,
        url: &Url,
        bytes: &Bytes,
    ) -> HlsResult<()> {
        let offload = self.needs_blocking_io(key);
        let scope = self.scope.clone();
        let key = key.clone();
        let url = url.clone();
        let bytes = bytes.clone();
        run_store_io(offload, move || {
            let rel_path = rel_path_for_log(&key);
            if let AcquisitionResult::Pending(writer) =
                scope.store().acquire_resource(&key, None)?
            {
                write_back_cache(writer.retain(), &bytes, &scope, &url, rel_path, R::KIND);
            }
            Ok(())
        })
        .await
    }
}

async fn run_store_io<F, T>(offload: bool, op: F) -> HlsResult<T>
where
    F: FnOnce() -> HlsResult<T> + Send + 'static,
    T: Send + 'static,
{
    if !offload {
        return op();
    }
    let dispatch = get_default(Clone::clone);
    let span = Span::current();
    spawn_sync(move || {
        with_default(&dispatch, || {
            let _entered = span.enter();
            op()
        })
    })
    .await
    .map_err(|err| {
        if err.is_cancelled() {
            HlsError::Cancelled
        } else {
            HlsError::Assets(AssetsError::Io(io::Error::other(err)))
        }
    })?
}

impl<R, S> AtomicFetch<R, S>
where
    R: AtomicResource,
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Fetch and validate an atomic resource within one store transaction.
    /// # Errors
    /// Returns an error when cache invalidation, network fetch, validation, or
    /// cache acquisition fails.
    pub(crate) async fn fetch_validated<T, F, C>(
        &self,
        key: &ResourceKey,
        url: &Url,
        headers: Option<Headers>,
        validate: F,
        cacheable: C,
    ) -> HlsResult<T>
    where
        F: Fn(&[u8]) -> HlsResult<T>,
        C: Fn(&T) -> bool,
    {
        let store = self.scope.store().clone();
        store
            .with_resource_transaction(key, || async {
                self.fetch_validated_in_transaction(key, url, headers, validate, cacheable)
                    .await
            })
            .await
    }

    pub(crate) async fn fetch_validated_in_transaction<T, F, C>(
        &self,
        key: &ResourceKey,
        url: &Url,
        headers: Option<Headers>,
        validate: F,
        cacheable: C,
    ) -> HlsResult<T>
    where
        F: Fn(&[u8]) -> HlsResult<T>,
        C: Fn(&T) -> bool,
    {
        if let Some(bytes) = self.try_cached(key, url).await? {
            match validate(&bytes) {
                Ok(value) if cacheable(&value) => return Ok(value),
                Ok(_) => self.invalidate(key).await?,
                Err(error) => {
                    warn!(
                        url = %RedactedUrl::new(url),
                        error = %error,
                        resource_kind = R::KIND,
                        "kithara-hls: cached atomic resource is invalid; removing it before refetch"
                    );
                    self.invalidate(key).await?;
                }
            }
        }

        let bytes = self.download(key, url, headers).await?;
        let value = validate(&bytes)?;
        if cacheable(&value)
            && let Err(error) = self.write_back(key, url, &bytes).await
        {
            warn!(
                url = %RedactedUrl::new(url),
                error = %error,
                resource_kind = R::KIND,
                "kithara-hls: valid atomic resource could not be persisted; using network bytes"
            );
        }
        Ok(value)
    }
}

fn write_back_cache<S>(
    writer: AssetWriter<S>,
    bytes: &Bytes,
    scope: &AssetScope<S>,
    url: &Url,
    rel_path: &str,
    resource_kind: &str,
) -> bool
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let Ok(final_len) = u64::try_from(bytes.len()) else {
        warn!(
            url = %RedactedUrl::new(url),
            resource_kind,
            "kithara-hls: cache write skipped because body length does not fit u64"
        );
        return false;
    };
    let result = writer
        .write_at(0, bytes)
        .and_then(|()| writer.commit(Some(final_len)).map(|_reader| ()));
    if let Err(error) = result {
        warn!(
            url = %RedactedUrl::new(url),
            error = %error,
            resource_kind,
            "kithara-hls: cache write failed"
        );
        return false;
    }
    debug!(
        url = %RedactedUrl::new(url),
        asset_root = %scope.asset_root(),
        rel_path = %rel_path,
        bytes = bytes.len(),
        resource_kind,
        "kithara-hls: fetched from network and cached"
    );
    true
}

fn rel_path_for_log(key: &ResourceKey) -> &str {
    key.rel_path().unwrap_or("<absolute>")
}

fn try_read_cached<S>(
    scope: &AssetScope<S>,
    pools: &PoolRegion<S>,
    key: &ResourceKey,
    url: &Url,
    rel_path: &str,
    resource_kind: &str,
) -> HlsResult<Option<Bytes>>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let res = match scope.store().open_resource(key, None) {
        Ok(resource) => resource,
        Err(AssetsError::Io(error)) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut buf = pools.get::<u8>();
    let n = res.read_into(&mut buf)?;
    if n == 0 {
        warn!(
            url = %RedactedUrl::new(url),
            asset_root = %scope.asset_root(),
            rel_path,
            resource_kind,
            "kithara-hls: cached atomic resource is empty; removing it before refetch"
        );
        scope.store().remove_resource(key)?;
        return Ok(None);
    }
    let _pinned = res.retain();
    debug!(
        url = %RedactedUrl::new(url),
        asset_root = %scope.asset_root(),
        rel_path = %rel_path,
        bytes = n,
        resource_kind,
        "kithara-hls: cache hit (pinned)"
    );
    Ok(Some(Bytes::copy_from_slice(&buf)))
}

/// Fetch a URL and collect the full body into a `Bytes` buffer.
async fn download_atomic_bytes(
    downloader: &PeerHandle,
    url: Url,
    headers: Option<Headers>,
) -> HlsResult<Bytes> {
    let cmd = FetchCmd::get(url)
        .maybe_headers(headers)
        .validator(reject_html_response)
        .build();
    let resp = downloader.execute(cmd).await.map_err(HlsError::from)?;
    resp.body.collect().await.map_err(HlsError::from)
}

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests {
    use std::{
        collections::HashSet,
        fmt,
        future::Future,
        pin::Pin,
        task::{Context, Poll},
        thread::ThreadId,
    };

    use axum::{Router, routing::get};
    use kithara_abr::Abr;
    use kithara_assets::{AssetResource, AssetSource, AssetStore, StorageBackend};
    use kithara_download::{Downloader, DownloaderConfig, Peer};
    use kithara_net::{HttpClient, NetOptions};
    use kithara_platform::{
        CancelToken,
        sync::{Arc, Mutex},
        thread,
        tokio::runtime::Handle,
    };
    use kithara_test_utils::{TestHttpServer, kithara};
    use tempfile::tempdir;
    use tracing::{
        Dispatch, Event, Metadata, Subscriber,
        field::{Field, Visit},
        span::{Attributes, Id, Record},
    };

    use super::*;

    struct MockPeer {
        cancel: CancelToken,
    }

    impl Abr for MockPeer {
        fn cancel(&self) -> CancelToken {
            self.cancel.clone()
        }
    }

    impl Peer for MockPeer {}

    struct MessageVisitor {
        matched: bool,
    }

    impl MessageVisitor {
        fn record_text(&mut self, field: &Field, text: &str) {
            if field.name() == "message"
                && (text.contains("kithara-hls: fetched from network and cached")
                    || text.contains("kithara-hls: cache hit (pinned)"))
            {
                self.matched = true;
            }
        }
    }

    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.record_text(field, &format!("{value:?}"));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            self.record_text(field, value);
        }
    }

    struct EventThreadRecorder {
        io_threads: Arc<Mutex<Vec<ThreadId>>>,
    }

    impl Subscriber for EventThreadRecorder {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn enter(&self, _span: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let mut visitor = MessageVisitor { matched: false };
            event.record(&mut visitor);
            if visitor.matched {
                self.io_threads.lock().push(thread::current().id());
            }
        }

        fn exit(&self, _span: &Id) {}

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
    }

    struct RecordingPoll<F> {
        inner: Pin<Box<F>>,
        dispatch: Dispatch,
        poll_threads: Arc<Mutex<HashSet<ThreadId>>>,
    }

    impl<F: Future> Future for RecordingPoll<F> {
        type Output = F::Output;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            self.poll_threads.lock().insert(thread::current().id());
            let dispatch = self.dispatch.clone();
            with_default(&dispatch, || self.inner.as_mut().poll(cx))
        }
    }

    #[kithara::test]
    fn cache_write_failure_is_nonfatal() {
        let cancel = CancelToken::never();
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cancel(cancel.clone())
            .build();
        let url = Url::parse("https://example.com/master.m3u8").unwrap();
        let scope = store
            .scope::<crate::Hls<crate::test_pools::TestPools>>(&AssetSource::Remote {
                url: url.clone(),
                discriminator: Some("failed-cache-write".to_owned()),
            })
            .expect("test asset scope");
        let key = scope
            .key(&AssetResource::Url(url.clone()))
            .expect("playlist key");
        let AcquisitionResult::Pending(writer) =
            scope.store().acquire_resource(&key, None).unwrap()
        else {
            panic!("fresh resource must be pending");
        };
        cancel.cancel();

        assert!(!write_back_cache(
            writer,
            &Bytes::from_static(b"#EXTM3U\n"),
            &scope,
            &url,
            rel_path_for_log(&key),
            Playlist::KIND,
        ));
    }

    #[kithara::test(tokio)]
    async fn fetch_validated_runs_memory_store_io_inline() {
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .build();
        let (recorded_io, recorded_polls) = probe_fetch_validated_threads(store).await;
        for tid in &recorded_io {
            assert!(
                recorded_polls.contains(tid),
                "in-memory store I/O unexpectedly offloaded to thread {tid:?} instead of running inline (polls={recorded_polls:?}, io={recorded_io:?})"
            );
        }
    }

    #[kithara::test(tokio)]
    async fn fetch_validated_runs_store_io_off_the_polling_thread() {
        let dir = tempdir().expect("tempdir");
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .build();
        let (recorded_io, recorded_polls) = probe_fetch_validated_threads(store).await;
        for tid in &recorded_io {
            assert!(
                !recorded_polls.contains(tid),
                "store I/O ran on polling thread {tid:?} instead of blocking pool (polls={recorded_polls:?}, io={recorded_io:?})"
            );
        }
    }

    async fn probe_fetch_validated_threads(
        store: AssetStore<crate::test_pools::TestPools>,
    ) -> (Vec<ThreadId>, HashSet<ThreadId>) {
        let app = Router::new().route("/master.m3u8", get(|| async { "#EXTM3U\n" }));
        let server = TestHttpServer::new(app).await;
        let url = server.url("/master.m3u8");
        let cancel = CancelToken::never();
        let scope = store
            .scope::<crate::Hls<crate::test_pools::TestPools>>(&AssetSource::Remote {
                url: url.clone(),
                discriminator: Some("offload-check".to_owned()),
            })
            .expect("test asset scope");
        let key = scope
            .key(&AssetResource::Url(url.clone()))
            .expect("playlist key");

        let downloader = Downloader::new(
            DownloaderConfig::for_client(HttpClient::new(
                NetOptions::default(),
                crate::test_pools::pools(),
                cancel.clone(),
            ))
            .runtime(Handle::current())
            .build(),
        );
        let peer_handle = downloader.register(
            Arc::new(MockPeer {
                cancel: cancel.clone(),
            }),
            None,
        );
        let playlist_peer = PlaylistPeer::new(peer_handle, scope, crate::test_pools::pools());

        let io_threads = Arc::new(Mutex::new(Vec::new()));
        let poll_threads = Arc::new(Mutex::new(HashSet::new()));
        let dispatch = Dispatch::new(EventThreadRecorder {
            io_threads: Arc::clone(&io_threads),
        });

        let body1 = RecordingPoll {
            inner: Box::pin(playlist_peer.fetch_validated(
                &key,
                &url,
                None,
                |bytes| Ok(Bytes::copy_from_slice(bytes)),
                |_| true,
            )),
            dispatch: dispatch.clone(),
            poll_threads: Arc::clone(&poll_threads),
        }
        .await
        .expect("network fetch + cache write");
        assert_eq!(body1.as_ref(), b"#EXTM3U\n");

        let body2 = RecordingPoll {
            inner: Box::pin(playlist_peer.fetch_validated(
                &key,
                &url,
                None,
                |bytes| Ok(Bytes::copy_from_slice(bytes)),
                |_| true,
            )),
            dispatch,
            poll_threads: Arc::clone(&poll_threads),
        }
        .await
        .expect("cache hit");
        assert_eq!(body2.as_ref(), b"#EXTM3U\n");

        let recorded_io = io_threads.lock().clone();
        let recorded_polls = poll_threads.lock().clone();
        assert_eq!(
            recorded_io.len(),
            2,
            "expected both write_back and cache-hit events"
        );
        assert!(
            !recorded_polls.is_empty(),
            "expected poll thread to be recorded"
        );
        (recorded_io, recorded_polls)
    }
}
