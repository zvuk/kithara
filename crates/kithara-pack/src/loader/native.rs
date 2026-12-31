use std::{
    io::Read,
    path::{Path, PathBuf},
};

use kithara_assets::AssetSource;
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::{CancelToken, tokio::task::spawn_sync};
use kithara_storage::{StorageError, snapshot::SnapshotReader};

use super::{LoadError, PackLoader, acquisition::Source};
use crate::{Directory, Error, Limits, PackPin, ReadyPack, transfer::Stage};

impl<S: HasPool<u8> + Send + Sync + 'static> PackLoader<S> {
    pub(super) async fn copy_local(
        path: PathBuf,
        pools: PoolRegion<S>,
        pin: PackPin,
        cancel: CancelToken,
        stage: Stage<S>,
    ) -> Result<Directory, LoadError> {
        spawn_sync(move || {
            let mut file = SnapshotReader::open(&path)?
                .ok_or(Error::Invalid("source must be a regular file"))?;
            if file.byte_length() != pin.byte_length {
                return Err(Error::Integrity.into());
            }
            let directory = Self::read_chunks(&pools, pin, &cancel, stage, |_, buffer| {
                file.read(buffer).map_err(StorageError::from)
            })?;
            if !file.finish()? {
                return Err(Error::Integrity.into());
            }
            Ok(directory)
        })
        .await
        .unwrap_or(Err(LoadError::Interrupted))
    }

    /// Copy an absolute local file into a pinned store snapshot on a miss.
    ///
    /// # Errors
    /// Returns source, acquisition or verification errors.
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
}
