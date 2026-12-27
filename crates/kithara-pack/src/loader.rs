#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::sync::atomic::AtomicU64;

use futures::{
    FutureExt,
    future::{BoxFuture, Shared, WeakShared},
};
use kithara_assets::{
    AcquisitionResult, AssetReader, AssetResource, AssetSource, AssetStore, AssetsError, ReadSide,
    ResourceKey, WriterHandle,
};
use kithara_bufpool::{HasPool, PoolError, PoolRegion};
use kithara_download::Downloader;
use kithara_net::NetError;
use kithara_platform::{
    CancelToken,
    sync::{Arc, OnceLock},
    tokio,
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
    /// The store could not acquire or publish a resource.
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
    /// The blocking worker stopped before it returned the snapshot.
    #[error("pack scan interrupted")]
    Interrupted,
    /// Failure shared by the consumers of one transfer.
    #[error(transparent)]
    Transfer(Arc<Self>),
}

type Completion = BoxFuture<'static, Result<Arc<Directory>, Arc<LoadError>>>;
// Waiters own the writer lease. The store context must not keep that lease alive.
type Session = OnceLock<WeakShared<Completion>>;

/// A store and its application pool. Each open supplies its own cancellation child.
pub struct PackLoader<S: HasPool<u8> + Send + Sync + 'static> {
    store: AssetStore<S>,
    pools: PoolRegion<S>,
}

enum Source {
    Remote(Downloader, Url),
    #[cfg(not(target_arch = "wasm32"))]
    Local(ResourceKey),
}

enum Admission {
    Cached(Arc<Directory>),
    Pending(Shared<Completion>),
}

impl<S: HasPool<u8> + Send + Sync + 'static> PackLoader<S> {
    /// Bind the application's store and byte pool.
    pub const fn new(store: AssetStore<S>, pools: PoolRegion<S>) -> Self {
        Self { store, pools }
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
        self.open(
            identity,
            Source::Remote(downloader.clone(), url),
            pin,
            limits,
            cancel,
        )
        .await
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
            Source::Local(ResourceKey::absolute(path)?),
            pin,
            limits,
            cancel,
        )
        .await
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

    async fn open(
        &self,
        identity: AssetSource,
        source: Source,
        pin: PackPin,
        limits: Limits,
        cancel: CancelToken,
    ) -> Result<ReadyPack<S>, LoadError> {
        let decoder = Decoder::new(pin, limits)?;
        let key = self.key(&identity, pin)?;
        let acquire = async {
            let (reader, admission) = self
                .store
                .with_resource_transaction(&key, || self.attach(&key, source, pin, decoder, &cancel))
                .await?;
            let directory = match admission {
                Admission::Cached(directory) => directory,
                Admission::Pending(transfer) => {
                    let directory = transfer.await.map_err(LoadError::Transfer)?;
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
            Ok(ReadyPack { reader, directory })
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(LoadError::Cancelled),
            result = acquire => result,
        }
    }

    async fn attach(
        &self,
        key: &ResourceKey,
        source: Source,
        pin: PackPin,
        decoder: Decoder,
        cancel: &CancelToken,
    ) -> Result<(AssetReader<S>, Admission), LoadError> {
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
                    Ok(directory) => Ok((reader, Admission::Cached(Arc::new(directory)))),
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
            let loader = Self::new(self.store.clone(), self.pools.clone());
            let transfer = async move {
                let result = loader.transfer(source, pin, decoder, &writer).await;
                drop(writer);
                drop(lease);
                result
            }
            .boxed()
            .shared();
            let weak = transfer.downgrade().ok_or(LoadError::Unavailable)?;
            context.set(weak).map_err(|_| LoadError::Unavailable)?;
            transfer
        } else {
            lease
                .context()
                .and_then(|slot| slot.downcast::<Session>().ok())
                .and_then(|session| session.get().and_then(WeakShared::upgrade))
                .ok_or(LoadError::Unavailable)?
        };
        Ok((reader, Admission::Pending(transfer)))
    }

    async fn transfer(
        &self,
        source: Source,
        pin: PackPin,
        decoder: Decoder,
        writer: &WriterHandle<S>,
    ) -> Result<Arc<Directory>, Arc<LoadError>> {
        let epoch = writer.epoch();
        let stage = Stage::new(decoder, Some(writer.epoch()));
        let cancel = writer.writer_cancel();
        let verified = match source {
            Source::Remote(downloader, url) => stage.fetch(&downloader, url, pin, cancel).await,
            #[cfg(not(target_arch = "wasm32"))]
            Source::Local(key) => match self.store.open_resource(&key, None) {
                Ok(reader) => self.scan(reader, pin, cancel, stage).await,
                Err(error) => Err(error.into()),
            },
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

    async fn scan(
        &self,
        reader: AssetReader<S>,
        pin: PackPin,
        cancel: CancelToken,
        mut stage: Stage<S>,
    ) -> Result<Directory, LoadError> {
        let pools = self.pools.clone();
        let verify = move || {
            if reader.len() != Some(pin.byte_length) {
                return Err(Error::Integrity.into());
            }
            let chunk_size = usize::try_from(pin.byte_length)
                .unwrap_or(usize::MAX)
                .min(16 * 1024);
            let mut buffer = pools.get_with_len::<u8>(chunk_size)?;
            let mut offset = 0;
            while offset < pin.byte_length {
                if cancel.is_cancelled() {
                    return Err(LoadError::Cancelled);
                }
                let count = reader.read_at(offset, &mut buffer)?;
                if count == 0 {
                    return Err(Error::Integrity.into());
                }
                stage.push(&buffer[..count])?;
                offset += count as u64;
            }
            stage.finish()
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            tokio::task::spawn_sync(verify)
                .await
                .map_err(|_| LoadError::Interrupted)?
        }
        #[cfg(target_arch = "wasm32")]
        {
            verify()
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod native;
