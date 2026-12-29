#[cfg(all(unix, not(target_arch = "wasm32")))]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(not(target_arch = "wasm32"))]
use std::{
    fs::OpenOptions,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};
use std::{
    marker::PhantomData,
    sync::atomic::AtomicU64,
    task::{Context, Poll, Wake, Waker},
};

use futures::{FutureExt, channel::oneshot, future::BoxFuture};
use kithara_assets::{
    AcquisitionResult, AssetReader, AssetResource, AssetSource, AssetStore, AssetsError, ReadSide,
    ResourceKey, WriterHandle,
};
use kithara_bufpool::{HasPool, PoolError, PoolRegion};
use kithara_download::Downloader;
use kithara_net::NetError;
#[cfg(target_arch = "wasm32")]
use kithara_platform::thread;
#[cfg(not(target_arch = "wasm32"))]
use kithara_platform::tokio::task::spawn_sync;
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex, OnceLock, Weak},
    tokio::{self, runtime::Handle, sync::watch, task::spawn_on},
};
use kithara_storage::StorageError;
use url::Url;

use crate::{Decoder, Directory, Error, Limits, PackPin, ReadyPack, transfer::Stage};

/// Failure before admission or during an entry read.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LoadError {
    /// Archive framing, limits or pin validation failed.
    #[error(transparent)]
    Format(#[from] Error),
    /// The store could not open or publish a resource.
    #[error(transparent)]
    Assets(#[from] AssetsError),
    /// Backing storage failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The application pool refused a buffer.
    #[error(transparent)]
    Budget(#[from] PoolError),
    /// The downloader failed.
    #[error(transparent)]
    Network(#[from] NetError),
    /// The caller or acquisition owner cancelled the operation.
    #[error("pack acquisition cancelled")]
    Cancelled,
    /// The requested span crosses an entry boundary.
    #[error("read outside pack entry")]
    Bounds,
    /// An incompatible writer owns the requested store key.
    #[error("pack writer unavailable")]
    Unavailable,
    /// A native open needs an entered runtime for store work and cancellation.
    #[error("pack runtime unavailable")]
    Runtime,
    /// The blocking worker stopped before it returned the snapshot.
    #[error("pack scan interrupted")]
    Interrupted,
    /// Failure shared by the consumers of one transfer.
    #[error(transparent)]
    Transfer(Arc<Self>),
}

mod consts {
    pub(super) const SCAN_CHUNK_BYTES: usize = 16 * 1024;
}

type TransferResult = Result<Arc<Directory>, Arc<LoadError>>;
/// Waiters own the writer lease. The store context must not keep that lease alive.
type Session = OnceLock<Weak<Transfer>>;

struct Progress(watch::Sender<()>);

impl Wake for Progress {
    fn wake(self: Arc<Self>) {
        self.0.send_replace(());
    }
}

enum Work {
    Pending(BoxFuture<'static, TransferResult>),
    Done(TransferResult),
}

/// Each waiter can advance the work. The work must wake all registered waiters.
struct Transfer {
    work: Mutex<Work>,
    progress: Arc<Progress>,
}

impl Transfer {
    fn new(work: BoxFuture<'static, TransferResult>) -> Self {
        Self {
            work: Mutex::new(Work::Pending(work)),
            progress: Arc::new(Progress(watch::channel(()).0)),
        }
    }

    fn poll(&self, waker: &Waker) -> Poll<TransferResult> {
        let mut work = self.work.lock();
        let result = match &mut *work {
            Work::Done(result) => return Poll::Ready(result.clone()),
            Work::Pending(future) => {
                std::task::ready!(future.poll_unpin(&mut Context::from_waker(waker)))
            }
        };
        *work = Work::Done(result.clone());
        drop(work);
        waker.wake_by_ref();
        Poll::Ready(result)
    }

    async fn wait(&self) -> TransferResult {
        let mut progress = self.progress.0.subscribe();
        let waker = Waker::from(self.progress.clone());
        loop {
            if let Poll::Ready(result) = self.poll(&waker) {
                return result;
            }
            progress
                .changed()
                .await
                .map_err(|_| Arc::new(LoadError::Interrupted))?;
        }
    }
}

/// A store and its application pool. Each open supplies its own cancellation child.
#[non_exhaustive]
pub struct PackLoader<S: HasPool<u8> + Send + Sync + 'static> {
    store: AssetStore<S>,
    pools: PoolRegion<S>,
    #[cfg(target_arch = "wasm32")]
    worker: worker::Worker,
}

enum Source<S: HasPool<u8> + Send + Sync + 'static> {
    Remote(Downloader, Url, PhantomData<fn() -> S>),
    #[cfg(not(target_arch = "wasm32"))]
    Local(PathBuf, PoolRegion<S>),
}

/// Keep the transfer alive until concurrent callers finish attachment.
struct Waiter<S: HasPool<u8> + Send + Sync + 'static> {
    store: AssetStore<S>,
    runtime: Handle,
    transfer: Option<Arc<Transfer>>,
    key: ResourceKey,
}

impl<S: HasPool<u8> + Send + Sync + 'static> Drop for Waiter<S> {
    fn drop(&mut self) {
        let Some(transfer) = self.transfer.take() else {
            return;
        };
        let store = self.store.clone();
        let key = self.key.clone();
        let mut release = Box::pin(async move {
            store
                .with_resource_transaction(&key, || async move { drop(transfer) })
                .await;
        });
        if release.as_mut().now_or_never().is_none() {
            drop(spawn_on(&self.runtime, release));
        }
    }
}

enum Admission<S: HasPool<u8> + Send + Sync + 'static> {
    Cached(Arc<Directory>),
    Pending(Waiter<S>),
}

/// On cancellation, drop the reader before the last waiter releases the writer.
struct Attachment<S: HasPool<u8> + Send + Sync + 'static> {
    reader: AssetReader<S>,
    admission: Admission<S>,
}

impl<S: HasPool<u8> + Send + Sync + 'static> PackLoader<S> {
    /// Bind the application's store and byte pool.
    #[must_use]
    pub const fn new(store: AssetStore<S>, pools: PoolRegion<S>) -> Self {
        Self {
            store,
            pools,
            #[cfg(target_arch = "wasm32")]
            worker: worker::Worker::new(),
        }
    }

    /// An idle caller must not hold the key while a cache scan completes.
    async fn acquire(
        &self,
        key: ResourceKey,
        source: Source<S>,
        pin: PackPin,
        decoder: Decoder,
        cancel: CancelToken,
    ) -> Result<Attachment<S>, LoadError> {
        let loader = Self::new(self.store.clone(), self.pools.clone());
        let mut transaction = Box::pin(async move {
            loader
                .store
                .with_resource_transaction(&key, || {
                    loader.attach(&key, source, pin, decoder, &cancel)
                })
                .await
        });
        if let Some(result) = transaction.as_mut().now_or_never() {
            return result;
        }
        let runtime = Handle::try_current().map_err(|_| LoadError::Runtime)?;
        let (mut reply, result) = oneshot::channel();
        drop(spawn_on(&runtime, async move {
            tokio::select! {
                biased;
                () = reply.cancellation() => {}
                attachment = transaction => drop(reply.send(attachment)),
            }
        }));
        result.await.map_err(|_| LoadError::Interrupted)?
    }

    async fn attach(
        &self,
        key: &ResourceKey,
        source: Source<S>,
        pin: PackPin,
        decoder: Decoder,
        cancel: &CancelToken,
    ) -> Result<Attachment<S>, LoadError> {
        let runtime = Handle::try_current().map_err(|_| LoadError::Runtime)?;
        #[cfg(not(target_arch = "wasm32"))]
        self.check_disk_hit(key)?;
        let context = Arc::new(Session::new());
        let acquisition = self.store.attach_pending_resource_with_context(
            key,
            Arc::new(AtomicU64::new(0)),
            None,
            Some(context.clone()),
        )?;
        let attachment = match acquisition {
            AcquisitionResult::Ready(reader) => {
                let stage = Stage::new(decoder, None);
                let result = self.scan(reader.clone(), pin, cancel.clone(), stage).await;
                return match result {
                    Ok(directory) => Ok(Attachment {
                        reader,
                        admission: Admission::Cached(Arc::new(directory)),
                    }),
                    Err(error) => {
                        drop(reader);
                        if matches!(
                            error,
                            LoadError::Format(Error::Integrity | Error::Invalid(_) | Error::Io(_))
                        ) {
                            self.store.remove_resource(key)?;
                        }
                        Err(error)
                    }
                };
            }
            AcquisitionResult::Pending(attachment) => attachment,
            _ => return Err(LoadError::Unavailable),
        };
        let (reader, lease, writer) = attachment.into();
        let transfer = if let Some(writer) = writer {
            let work = async move {
                let result = Self::transfer(source, pin, decoder, &writer).await;
                drop(writer);
                drop(lease);
                result
            };
            let transfer = Arc::new(Transfer::new(work.boxed()));
            context
                .set(Arc::downgrade(&transfer))
                .map_err(|_| LoadError::Unavailable)?;
            transfer
        } else {
            lease
                .context()
                .and_then(|slot| slot.downcast::<Session>().ok())
                .and_then(|session| session.get().and_then(Weak::upgrade))
                .ok_or(LoadError::Unavailable)?
        };
        let waiter = Waiter {
            store: self.store.clone(),
            runtime,
            transfer: Some(transfer),
            key: key.clone(),
        };
        Ok(Attachment {
            reader,
            admission: Admission::Pending(waiter),
        })
    }

    /// A damaged file can lose its committed length when the store restarts.
    #[cfg(not(target_arch = "wasm32"))]
    fn check_disk_hit(&self, key: &ResourceKey) -> Result<(), LoadError> {
        if self.store.ephemeral_cache_capacity().is_some() {
            return Ok(());
        }
        if self.store.final_len(key).is_none() {
            let path = self
                .store
                .root_dir()
                .join(key.asset_root().ok_or(AssetsError::InvalidKey)?)
                .join(key.rel_path().ok_or(AssetsError::InvalidKey)?);
            match path.symlink_metadata() {
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(StorageError::from(error).into()),
                Ok(_) => {}
            }
        }
        if self.store.invalidate_unopenable(key)? {
            return Err(Error::Integrity.into());
        }
        Ok(())
    }

    fn key(&self, identity: &AssetSource, pin: PackPin) -> Result<ResourceKey, LoadError> {
        self.store
            .scope::<Self>(identity)?
            .key(&AssetResource::Named {
                namespace: "pack".into(),
                name: format!("{}-{}", hex::encode(pin.sha256), pin.byte_length),
            })
            .map_err(LoadError::from)
    }

    /// Copy an absolute local file into a pinned store snapshot on a miss.
    ///
    /// # Errors
    /// Returns source, acquisition or verification errors.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn local(
        &self,
        path: &Path,
        pin: PackPin,
        limits: Limits,
        cancel: CancelToken,
    ) -> Result<ReadyPack<S>, LoadError> {
        let identity = AssetSource::Local { path: path.into() };
        self.open(
            identity,
            Source::Local(path.into(), self.pools.clone()),
            pin,
            limits,
            cancel,
        )
        .await
    }

    async fn open(
        &self,
        identity: AssetSource,
        source: Source<S>,
        pin: PackPin,
        limits: Limits,
        cancel: CancelToken,
    ) -> Result<ReadyPack<S>, LoadError> {
        let decoder = Decoder::new(pin, limits)?;
        let key = self.key(&identity, pin)?;
        let acquire = async {
            let attachment = self
                .acquire(key, source, pin, decoder, cancel.clone())
                .await?;
            let directory = match &attachment.admission {
                Admission::Cached(directory) => Arc::clone(directory),
                Admission::Pending(waiter) => {
                    let transfer = waiter.transfer.as_ref().ok_or(LoadError::Unavailable)?;
                    let directory = transfer.wait().await.map_err(LoadError::Transfer)?;
                    if directory.pin() != pin {
                        return Err(Error::Integrity.into());
                    }
                    let mut payload = 0;
                    for (count, (_, range)) in directory.entries().enumerate() {
                        payload = limits.admit(count, payload, range.end - range.start)?;
                    }
                    directory
                }
            };
            if cancel.is_cancelled() {
                return Err(LoadError::Cancelled);
            }
            Ok(ReadyPack {
                directory,
                reader: attachment.reader,
            })
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(LoadError::Cancelled),
            result = acquire => result,
        }
    }

    fn read_chunks<F>(
        pools: &PoolRegion<S>,
        pin: PackPin,
        cancel: &CancelToken,
        mut stage: Stage<S>,
        mut read: F,
    ) -> Result<Directory, LoadError>
    where
        F: FnMut(u64, &mut [u8]) -> Result<usize, StorageError>,
    {
        let chunk_size = usize::try_from(pin.byte_length)
            .unwrap_or(usize::MAX)
            .min(consts::SCAN_CHUNK_BYTES);
        let mut buffer = pools.get_with_len::<u8>(chunk_size)?;
        let mut offset = 0;
        while offset < pin.byte_length {
            if cancel.is_cancelled() {
                return Err(LoadError::Cancelled);
            }
            let remaining = usize::try_from(pin.byte_length - offset).unwrap_or(usize::MAX);
            let count = read(offset, &mut buffer[..remaining.min(chunk_size)])?;
            if count == 0 {
                return Err(Error::Integrity.into());
            }
            stage.push(&buffer[..count])?;
            offset += count as u64;
        }
        stage.finish()
    }

    /// Open a pinned URL. Supply a discriminator for distinct security namespaces.
    ///
    /// # Errors
    /// Returns acquisition or verification errors without a second fetch.
    pub async fn remote(
        &self,
        downloader: &Downloader,
        url: Url,
        discriminator: Option<String>,
        pin: PackPin,
        limits: Limits,
        cancel: CancelToken,
    ) -> Result<ReadyPack<S>, LoadError> {
        let identity = AssetSource::Remote {
            url: url.clone(),
            discriminator,
        };
        let source = Source::Remote(downloader.clone(), url, PhantomData);
        #[cfg(target_arch = "wasm32")]
        if thread::is_main_thread() {
            let loader = Self::new(self.store.clone(), self.pools.clone());
            let request = cancel.clone();
            return tokio::select! {
                biased;
                () = cancel.cancelled() => Err(LoadError::Cancelled),
                result = self.worker.run(move || async move {
                    loader.open(identity, source, pin, limits, request).await
                }) => result,
            };
        }
        self.open(identity, source, pin, limits, cancel).await
    }

    async fn scan(
        &self,
        reader: AssetReader<S>,
        pin: PackPin,
        cancel: CancelToken,
        stage: Stage<S>,
    ) -> Result<Directory, LoadError> {
        let pools = self.pools.clone();
        let verify = move || {
            if reader.len() != Some(pin.byte_length) {
                return Err(Error::Integrity.into());
            }
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(path) = reader.path() {
                match path.symlink_metadata() {
                    Ok(meta) if meta.is_file() && meta.len() == pin.byte_length => {}
                    Err(error) if error.kind() != ErrorKind::NotFound => {
                        return Err(StorageError::from(error).into());
                    }
                    _ => return Err(Error::Integrity.into()),
                }
            }
            Self::read_chunks(&pools, pin, &cancel, stage, |offset, buffer| {
                reader.read_at(offset, buffer)
            })
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            spawn_sync(verify)
                .await
                .map_err(|_| LoadError::Interrupted)?
        }
        #[cfg(target_arch = "wasm32")]
        {
            verify()
        }
    }

    async fn transfer(
        source: Source<S>,
        pin: PackPin,
        decoder: Decoder,
        writer: &WriterHandle<S>,
    ) -> TransferResult {
        let epoch = writer.epoch();
        let stage = Stage::new(decoder, Some(writer.epoch()));
        let cancel = writer.writer_cancel();
        let verified = match source {
            Source::Remote(downloader, url, _) => stage.fetch(&downloader, url, pin, cancel).await,
            #[cfg(not(target_arch = "wasm32"))]
            Source::Local(path, pools) => spawn_sync(move || {
                if !path.metadata().map_err(StorageError::from)?.is_file() {
                    return Err(Error::Invalid("source must be a regular file").into());
                }
                let mut options = OpenOptions::new();
                options.read(true);
                #[cfg(unix)]
                options.custom_flags(libc::O_NONBLOCK);
                let mut file = options.open(path).map_err(StorageError::from)?;
                let metadata = file.metadata().map_err(StorageError::from)?;
                if !metadata.is_file() || metadata.len() != pin.byte_length {
                    return Err(Error::Integrity.into());
                }
                let directory = Self::read_chunks(&pools, pin, &cancel, stage, |_, buffer| {
                    file.read(buffer).map_err(StorageError::from)
                })?;
                if file.read(&mut [0]).map_err(StorageError::from)? != 0
                    || file.metadata().map_err(StorageError::from)?.len() != pin.byte_length
                {
                    return Err(Error::Integrity.into());
                }
                Ok(directory)
            })
            .await
            .unwrap_or(Err(LoadError::Interrupted)),
        };
        match verified {
            Ok(directory) => {
                epoch
                    .commit(Some(pin.byte_length))
                    .current()
                    .ok_or(LoadError::Cancelled)?
                    .map_err(LoadError::from)?;
                Ok(Arc::new(directory))
            }
            Err(error) => {
                let error = Arc::new(error);
                if let Some(result) = epoch
                    .fail_with_cause("pack acquisition failed".into(), Some(error.clone()))
                    .current()
                {
                    result.map_err(LoadError::from)?;
                }
                Err(error)
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/mod.rs"]
mod tests;

#[cfg(target_arch = "wasm32")]
mod worker;
