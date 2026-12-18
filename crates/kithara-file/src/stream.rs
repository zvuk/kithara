use std::{any::Any, marker::PhantomData, path::PathBuf};

use kithara_assets::{
    AcquisitionResult, AssetReader, AssetResource, AssetSource, AssetStore, AssetsError, ReadSide,
    ResourceKey, ResourceLease,
};
use kithara_bufpool::HasPool;
use kithara_download::Downloader;
use kithara_events::EventBus;
use kithara_net::NetError;
use kithara_platform::{CancelScope, CancelToken, sync::Arc, time::sleep, tokio};
use kithara_storage::{ResourceStatus, StorageError};
use kithara_stream::{PlayheadState, SourceError as StreamSourceError, StreamType};
#[cfg(test)]
use kithara_test_utils::kithara;
use url::Url;

use crate::{
    FileError, FileEvent, FileIoError,
    config::{FileConfig, FileSrc},
    consts,
    coord::FileCoord,
    error::SourceError,
    reservation::{ClaimedFile, FileAttachment, FileReservation},
    session::{
        FileAssetCtx, FileInner, FileLocalConfig, FilePeer, FileSource, FileSourceCtx,
        sniff_media_info,
    },
};

/// Marker type for file streaming.
pub struct File<S>(PhantomData<fn() -> S>);

struct RemoteFileOpen<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    config: Arc<FileConfig<S>>,
    coord: Arc<FileCoord>,
    cancel: CancelToken,
    downloader: Downloader,
    bus: EventBus,
}

fn local_key(path: PathBuf) -> Result<ResourceKey, SourceError> {
    if !path.is_absolute() {
        return Err(SourceError::InvalidPath(format!(
            "path must be absolute: {}",
            path.display()
        )));
    }
    if path.exists() {
        return ResourceKey::absolute(path).map_err(SourceError::from);
    }
    Err(SourceError::InvalidPath(format!(
        "file not found: {}",
        path.display()
    )))
}

fn coord_with_total(len: Option<u64>) -> Arc<FileCoord> {
    let coord = Arc::new(FileCoord::new(Arc::new(PlayheadState::new())));
    coord.set_total_bytes(len);
    coord
}

fn completed_coord(len: Option<u64>) -> Arc<FileCoord> {
    let coord = coord_with_total(len);
    coord.set_download_pos(len.unwrap_or(0));
    coord
}

fn cached_source<S>(
    reader: AssetReader<S>,
    bus: EventBus,
    cancel: CancelToken,
    config: Arc<FileConfig<S>>,
) -> FileSource<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    if let Some(slot) = &config.initial_response {
        drop(slot.take());
    }
    let coord = completed_coord(reader.len());
    let cached_media_info = sniff_media_info(&reader);
    FileSource::local(
        FileLocalConfig::builder()
            .reader(reader)
            .coord(coord)
            .bus(bus)
            .cancel(cancel)
            .maybe_cached_media_info(cached_media_info)
            .build(),
        config,
    )
}

fn publish_open_error(bus: Option<&EventBus>, error: &SourceError) {
    if let Some(bus) = bus {
        bus.publish(FileEvent::Error {
            error: FileError::Io(match error {
                SourceError::Net(net) => FileIoError::net(net.to_string(), net.clone()),
                other => FileIoError::from(other.to_string()),
            }),
        });
    }
}

fn valid_extension(extension: &str) -> Option<String> {
    let extension = extension.strip_prefix('.').unwrap_or(extension);
    (!extension.is_empty()
        && extension.len() <= consts::MAX_EXTENSION_LEN
        && extension.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    .then(|| extension.to_ascii_lowercase())
}

/// Cache file extension from `hint`, else the URL leaf, else the default.
#[must_use]
pub fn source_extension(url: &Url, hint: Option<&str>) -> String {
    hint.and_then(valid_extension)
        .or_else(|| {
            url.path_segments()
                .and_then(Iterator::last)
                .and_then(|leaf| leaf.rsplit_once('.'))
                .filter(|(stem, _)| !stem.is_empty())
                .and_then(|(_, extension)| valid_extension(extension))
        })
        .unwrap_or_else(|| consts::DEFAULT_EXTENSION.to_string())
}

fn remote_key<S>(
    store: &AssetStore<S>,
    url: &Url,
    discriminator: Option<String>,
    extension: Option<&str>,
) -> Result<ResourceKey, SourceError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let source = AssetSource::Remote {
        discriminator,
        url: url.clone(),
    };
    let scope = store.scope::<File<S>>(&source)?;
    let resource = AssetResource::Source {
        extension: source_extension(url, extension),
    };
    scope.key(&resource).map_err(SourceError::from)
}

impl<S> FileConfig<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Canonical storage identity shared by prefetch and playback.
    ///
    /// # Errors
    /// Returns source or layout validation errors.
    pub fn resource_key(&self) -> Result<ResourceKey, StreamSourceError> {
        match &self.src {
            FileSrc::Local(path) => local_key(path.clone()),
            FileSrc::Remote(url) => remote_key(
                &self.store,
                url,
                self.discriminator.clone(),
                self.extension.as_deref(),
            ),
        }
        .map_err(StreamSourceError::from)
    }
}

impl<S> RemoteFileOpen<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn into_source(self, attachment: FileAttachment<S>) -> FileSource<S> {
        let Self {
            config,
            bus,
            cancel,
            coord,
            downloader,
        } = self;

        let (reader, resource_lease, writer) = attachment;
        if let Some(len) = reader.len() {
            coord.set_download_pos(len);
        }

        let inner = Arc::new(FileInner::new(
            config,
            FileSourceCtx {
                cancel,
                coord: Arc::clone(&coord),
                bus: bus.clone(),
            },
            FileAssetCtx { reader },
            false,
            Some(resource_lease),
        ));

        let peer_handle = downloader.register(Arc::new(FilePeer::new(&inner, writer)), Some(bus));

        inner.arm_reader_waker();
        let mut source = FileSource::with_inner(inner, coord);
        source.set_peer_handle(peer_handle);
        source
    }
}

impl<S> StreamType for File<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    type Config = FileConfig<S>;
    type Events = EventBus;
    type Source = FileSource<S>;

    async fn create(config: Self::Config) -> Result<Self::Source, StreamSourceError> {
        let config = Arc::new(config);
        let cancel = CancelScope::new(config.cancel.clone()).token();
        let src = config.src.clone();

        match src {
            FileSrc::Local(path) => {
                Self::create_local(path, config, &cancel).map_err(StreamSourceError::from)
            }
            FileSrc::Remote(url) => Self::create_remote_wait_for_claim(url, config, cancel).await,
        }
    }

    fn event_bus(config: &Self::Config) -> Option<Self::Events> {
        config.bus.clone()
    }
}

impl<S> File<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Cache a remote file without opening a decoder. A session transferred from
    /// protocol detection is adopted with its initial response; otherwise the
    /// store's pending resource is claimed here. Either way the cache demands the
    /// whole file, and a cancelled prefetch that has not written yet releases a
    /// transferred session's writer role instead of failing the session, so
    /// playback that joined the resolving session takes it over.
    /// A returned lease keeps a cancelled prefix alive until playback attaches;
    /// its owner must hold it through the handoff.
    ///
    /// # Errors
    /// Returns source configuration, storage, or transfer failures.
    pub async fn prefetch(
        mut config: FileConfig<S>,
        parent: CancelToken,
    ) -> Result<Option<ResourceLease<S>>, StreamSourceError> {
        let cancel = parent.child();
        let _configured_cancel = config.cancel.as_ref().map(|configured| {
            let cancel = cancel.clone();
            configured.on_cancel(move || cancel.cancel())
        });
        let FileSrc::Remote(_) = &config.src else {
            return Ok(None);
        };
        config.look_ahead_bytes = None;
        let config = Arc::new(config);
        let claimed = config.reservation.as_ref().and_then(FileReservation::take);
        if cancel.is_cancelled() {
            drop(claimed);
            return Ok(None);
        }
        let downloader = config.downloader.clone().ok_or(SourceError::NoDownloader)?;
        let (key, coord, attachment) = if let Some(ClaimedFile {
            key,
            coord,
            attachment,
        }) = claimed
        {
            (key, coord, attachment)
        } else {
            let key = config.resource_key()?;
            let coord = coord_with_total(None);
            let attached = config
                .store
                .attach_pending_resource(&key, coord.read_pos_handle(), None)
                .map_err(SourceError::from)?;
            let AcquisitionResult::Pending(attachment) = attached else {
                return Ok(None);
            };
            (key, coord, attachment.into())
        };
        let (reader, lease, writer) = attachment;
        if writer.is_none() {
            return Ok(None);
        }
        lease.request_until(u64::MAX);
        let bus = config
            .bus
            .clone()
            .unwrap_or_else(|| EventBus::new(config.event_channel_capacity));
        let inner = Arc::new(FileInner::new(
            Arc::clone(&config),
            FileSourceCtx {
                coord,
                cancel,
                bus: bus.clone(),
            },
            FileAssetCtx { reader },
            false,
            Some(lease),
        ));
        let peer = Arc::new(FilePeer::new(&inner, writer));
        let handle = downloader.register(peer.clone(), Some(bus));
        peer.cache(&inner).await;
        drop(handle);
        if let ResourceStatus::Failed(reason) = inner.asset.reader.status() {
            let error = inner
                .resource_lease
                .as_ref()
                .and_then(ResourceLease::failure_cause)
                .and_then(|cause| cause.downcast_ref::<NetError>().cloned())
                .map_or_else(
                    || StreamSourceError::other(std::io::Error::other(reason)),
                    StreamSourceError::Net,
                );
            return Err(error);
        }
        if inner.source.cancel.is_cancelled()
            && matches!(inner.asset.reader.status(), ResourceStatus::Active)
        {
            let attachment = inner
                .config
                .store
                .attach_pending_resource(&key, inner.source.coord.read_pos_handle(), Some(0))
                .map_err(SourceError::from)?;
            if let AcquisitionResult::Pending(attachment) = attachment {
                let (_, lease, writer) = attachment.into();
                drop(writer);
                return Ok(Some(lease));
            }
        }
        Ok(None)
    }

    /// Claim a remote file session before awaiting protocol detection.
    ///
    /// Returns no reservation when the resource is already committed or its
    /// writer is settling. Only the reservation's writer should probe the URL.
    ///
    /// # Errors
    /// Returns an error when the remote key or pending resource cannot be acquired.
    pub fn reserve_remote(
        config: &FileConfig<S>,
        context: Option<Arc<dyn Any + Send + Sync>>,
    ) -> Result<Option<FileReservation<S>>, StreamSourceError> {
        let FileSrc::Remote(url) = &config.src else {
            return Ok(None);
        };
        let key = remote_key(
            &config.store,
            url,
            config.discriminator.clone(),
            config.extension.as_deref(),
        )
        .map_err(StreamSourceError::from)?;
        let coord = coord_with_total(None);
        match config
            .store
            .attach_pending_resource_with_context(
                &key,
                coord.read_pos_handle(),
                config.look_ahead_bytes,
                context,
            )
            .map_err(|error| StreamSourceError::from(SourceError::Assets(error)))?
        {
            AcquisitionResult::Pending(attachment) => {
                let bus = config
                    .bus
                    .clone()
                    .unwrap_or_else(|| EventBus::new(config.event_channel_capacity));
                Ok(Some(FileReservation::new(
                    key,
                    coord,
                    bus,
                    attachment.into(),
                )))
            }
            AcquisitionResult::Ready(_) | AcquisitionResult::Joined(_) => Ok(None),
            _ => Err(StreamSourceError::from(
                SourceError::UnexpectedAcquisitionState,
            )),
        }
    }

    /// Create a source for a local file.
    fn create_local(
        path: PathBuf,
        config: Arc<FileConfig<S>>,
        cancel: &CancelToken,
    ) -> Result<FileSource<S>, SourceError> {
        let key = local_key(path)?;
        let store = config.store.clone();
        let bus = config
            .bus
            .clone()
            .unwrap_or_else(|| EventBus::new(config.event_channel_capacity));
        let reader = store.open_resource(&key, None).map_err(|error| {
            let source_error = SourceError::Assets(error);
            publish_open_error(Some(&bus), &source_error);
            source_error
        })?;

        Ok(cached_source(reader, bus, cancel.child(), config))
    }

    /// Create a source for a remote file.
    ///
    /// Registers the source with the [`Downloader`] and returns immediately.
    /// Content-Length and Content-Type are discovered asynchronously via the
    /// `on_connect` callback when the HTTP response arrives. Until then,
    /// `len()` returns `None`.
    fn create_remote(
        url: &Url,
        config: Arc<FileConfig<S>>,
        cancel: CancelToken,
    ) -> Result<FileSource<S>, SourceError> {
        let downloader = config
            .downloader
            .clone()
            .ok_or(SourceError::NoDownloader)
            .inspect_err(|error| publish_open_error(config.bus.as_ref(), error))?;
        let publish_bus = config.bus.clone();
        let bus = config
            .bus
            .clone()
            .unwrap_or_else(|| EventBus::new(config.event_channel_capacity));
        let (coord, attachment) = if let Some(ClaimedFile {
            coord, attachment, ..
        }) =
            config.reservation.as_ref().and_then(FileReservation::take)
        {
            (coord, attachment)
        } else {
            let backend = &config.store;
            let key = remote_key(
                backend,
                url,
                config.discriminator.clone(),
                config.extension.as_deref(),
            )?;
            let coord = coord_with_total(None);
            let acq = backend
                .attach_pending_resource(&key, coord.read_pos_handle(), config.look_ahead_bytes)
                .map_err(SourceError::Assets)
                .inspect_err(|error| publish_open_error(publish_bus.as_ref(), error))?;
            let attachment = match acq {
                AcquisitionResult::Ready(reader) => {
                    tracing::debug!("file already cached, skipping download");
                    return Ok(cached_source(reader, bus, cancel.child(), config));
                }
                AcquisitionResult::Pending(attachment) => attachment.into(),
                AcquisitionResult::Joined(_) => return Err(SourceError::WriterSettling),
                _ => return Err(SourceError::UnexpectedAcquisitionState),
            };
            (coord, attachment)
        };
        Ok(RemoteFileOpen {
            config,
            coord,
            cancel,
            downloader,
            bus,
        }
        .into_source(attachment))
    }

    /// Wait for a live tmp claimant to settle, then open; dead owners' advisory locks are reclaimed.
    /// The caller's cancellation/deadline bounds the wait. Tmp growth is not a liveness signal:
    /// a paced download may stop filling its playback buffer while its holder remains alive.
    async fn create_remote_wait_for_claim(
        url: Url,
        config: Arc<FileConfig<S>>,
        cancel: CancelToken,
    ) -> Result<FileSource<S>, StreamSourceError> {
        let poll_interval = config.tmp_claim_poll_interval;
        loop {
            if cancel.is_cancelled() {
                return Err(StreamSourceError::Cancelled);
            }
            match Self::create_remote(&url, Arc::clone(&config), cancel.clone()) {
                Ok(src) => return Ok(src),
                Err(
                    SourceError::WriterSettling
                    | SourceError::Assets(AssetsError::Storage(StorageError::TmpClaimed(_))),
                ) => {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(StreamSourceError::Cancelled),
                        () = sleep(poll_interval) => {}
                    }
                }
                Err(e) => return Err(StreamSourceError::from(e)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_assets::{AcquisitionResult, AssetStore, StorageBackend};
    use kithara_platform::time::Duration;
    use tempfile::tempdir;

    use super::*;
    use crate::test_pools::{TestPools, pools};

    fn url(value: &str) -> Url {
        Url::parse(value).expect("valid test URL")
    }

    #[kithara::test]
    #[case("https://example.com/audio.MP3?token=secret", "mp3")]
    #[case("https://example.com/archive.tar.gz", "gz")]
    #[case("https://example.com/audio", "bin")]
    #[case("https://example.com/.mp3", "bin")]
    #[case("https://example.com/audio.thisextensionistoolong", "bin")]
    #[case("https://example.com/audio.m%2F4a", "bin")]
    fn source_extension_uses_safe_final_url_extension(#[case] value: &str, #[case] expected: &str) {
        assert_eq!(source_extension(&url(value), None), expected);
    }

    #[kithara::test]
    fn source_extension_prefers_explicit_safe_hint() {
        assert_eq!(
            source_extension(&url("https://example.com/audio.bin"), Some("FLAC")),
            "flac"
        );
    }

    #[kithara::test]
    fn remote_key_uses_file_source_layout() {
        let store = AssetStore::builder(pools())
            .backend(StorageBackend::Memory)
            .build();
        let key = remote_key(
            &store,
            &url("https://example.com/get/audio.MP3?token=secret"),
            Some("track-42".to_string()),
            None,
        )
        .expect("remote key");

        assert_eq!(key.rel_path(), Some("track/track.mp3"));
    }

    #[kithara::test]
    fn remote_key_uses_only_explicit_discriminator() {
        let store = AssetStore::builder(pools())
            .backend(StorageBackend::Memory)
            .build();
        let first = remote_key(
            &store,
            &url("https://example.com/audio.mp3?token=first"),
            None,
            None,
        )
        .expect("first key");
        let second = remote_key(
            &store,
            &url("https://example.com/audio.mp3?token=second"),
            None,
            None,
        )
        .expect("second key");
        let named = remote_key(
            &store,
            &url("https://example.com/audio.mp3?token=second"),
            Some("named".to_string()),
            None,
        )
        .expect("named key");

        assert_eq!(first.asset_root(), second.asset_root());
        assert_ne!(first.asset_root(), named.asset_root());
    }

    #[kithara::test]
    fn local_key_rejects_relative_paths_as_invalid_paths() {
        let result = local_key(PathBuf::from("relative/track.mp3"));

        assert!(matches!(result, Err(SourceError::InvalidPath(_))));
    }

    fn remote_config(
        store: AssetStore<TestPools>,
        url: Url,
        cancel: CancelToken,
        bus: EventBus,
    ) -> FileConfig<TestPools> {
        let pools = pools();
        FileConfig::for_src(FileSrc::Remote(url))
            .downloader(Downloader::new({
                let config =
                    kithara_download::DownloaderConfig::for_client(kithara_net::HttpClient::new(
                        kithara_net::NetOptions::default(),
                        pools,
                        CancelToken::never(),
                    ));
                #[cfg(not(target_arch = "wasm32"))]
                let config = config.runtime(tokio::runtime::Handle::current());
                config.build()
            }))
            .store(store)
            .cancel(cancel)
            .events(bus)
            .build()
    }

    /// A writer outside the pending index is settling, so the source opens after it.
    #[kithara::test(tokio, timeout(Long))]
    async fn a_source_waits_out_a_writer_of_its_own_store() {
        let dir = tempdir().expect("test cache directory");
        let store = AssetStore::builder(pools())
            .backend(StorageBackend::Disk {
                root: dir.path().to_path_buf(),
            })
            .build();
        let remote_url = url("http://example.test/audio.mp3");
        let key = remote_key(&store, &remote_url, None, None).expect("remote key");
        let holder = store.acquire_resource(&key, None).expect("holder acquires");
        let scope = CancelScope::new(None);
        let config = remote_config(store, remote_url, scope.token(), EventBus::new(8));
        let create = File::create(config);
        kithara_platform::tokio::pin!(create);
        kithara_platform::tokio::select! {
            _result = &mut create => panic!("the source opened over a live writer"),
            () = sleep(Duration::from_millis(50)) => {}
        }

        drop(holder);

        assert!(create.await.is_ok());
    }

    #[kithara::test(tokio, timeout(Long))]
    async fn remote_claim_wait_returns_cancelled() {
        let dir = tempdir().expect("test cache directory");
        let backend = StorageBackend::Disk {
            root: dir.path().to_path_buf(),
        };
        let pools = pools();
        let holder_store = AssetStore::builder(pools.clone())
            .backend(backend.clone())
            .build();
        let waiting_store = AssetStore::builder(pools.clone()).backend(backend).build();
        let remote_url = url("http://example.test/audio.mp3");
        let key = remote_key(&holder_store, &remote_url, None, None).expect("remote key");
        let holder = match holder_store
            .acquire_resource(&key, None)
            .expect("holder acquires resource")
        {
            AcquisitionResult::Pending(writer) => writer,
            AcquisitionResult::Ready(_) => panic!("holder must own the pending claim"),
            _ => panic!("holder returned an unexpected acquisition state"),
        };
        let scope = CancelScope::new(None);
        let cancel = scope.token();
        let bus = EventBus::new(8);
        let mut events = bus.subscribe();
        let config = remote_config(waiting_store, remote_url, cancel.clone(), bus);
        let create = File::create(config);
        kithara_platform::tokio::pin!(create);

        loop {
            kithara_platform::tokio::select! {
                _result = &mut create => panic!("claim wait returned before cancellation"),
                event = events.recv() => {
                    let event = event.expect("event channel remains open");
                    if matches!(event.event, FileEvent::Error { .. }) {
                        break;
                    }
                }
            }
        }

        scope.cancel();
        let result = create.await;

        assert!(matches!(result, Err(StreamSourceError::Cancelled)));
        drop(holder);
    }
}
