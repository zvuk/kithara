use std::{io::ErrorKind, ops::Range};

use kithara_assets::{
    AssetReader, AssetScope, AssetsError, AssetsResult, ResourceAcquisition, ResourceKey,
};
use kithara_bufpool::HasPool;
use kithara_stream::{StreamError, StreamResult};
use kithara_test_utils::kithara;
use url::Url;

use crate::{HlsError, decrypt_processor::as_process_ctx, segment::SegmentContent};

#[derive(Clone, Copy, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct ResourceHandle<'a, S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    scope: &'a AssetScope<S>,
    key: &'a ResourceKey,
    #[field(get, vis = "pub(crate)")]
    url: &'a Url,
}

impl<'a, S> ResourceHandle<'a, S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) const fn new(scope: &'a AssetScope<S>, key: &'a ResourceKey, url: &'a Url) -> Self {
        Self { scope, key, url }
    }

    /// Get the resource for the write path by decryption disposition.
    /// `Plain` gets cleartext; `Encrypted` forwards the AES-128 [`DecryptContext`] as processing context.
    pub(crate) fn acquire(&self, content: &SegmentContent) -> AssetsResult<ResourceAcquisition<S>> {
        match content {
            SegmentContent::Plain => self.scope.store().acquire_resource(self.key, None),
            SegmentContent::Encrypted(c) => self.scope.store().acquire_resource_with_ctx(
                self.key,
                None,
                Some(as_process_ctx(c.clone())),
            ),
        }
    }

    /// Committed length per the availability manifest - the skip-fetch
    /// guard's size source.
    pub(crate) fn committed_len(&self) -> Option<u64> {
        self.scope.store().final_len(self.key)
    }

    /// Whether every byte in `range` is already present on disk for this
    /// resource (or `range` is empty).
    pub(crate) fn contains(&self, range: Range<u64>) -> bool {
        self.scope.store().contains_range(self.key, range)
    }

    /// Open the resource for reading. `Ok(None)` means it is not on disk yet
    /// (`NotFound`) - the caller treats that as a pending read.
    pub(crate) fn open(&self) -> StreamResult<Option<AssetReader<S>>> {
        let opened = self.scope.store().open_resource(self.key, None);
        kithara::probe_event!(segment_resource_opened, opened = opened.is_ok());
        match opened {
            Ok(res) => Ok(Some(res)),
            Err(AssetsError::Io(e)) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(StreamError::Source(HlsError::from(e).into())),
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::fs;

    use kithara_assets::{
        AcquisitionResult, AssetResource, AssetSource, AssetStore, StorageBackend, WriteSide,
    };

    use super::*;

    fn segment_fixture(
        dir: &std::path::Path,
    ) -> (AssetScope<crate::test_pools::TestPools>, ResourceKey, Url) {
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk { root: dir.into() })
            .build();
        let url = Url::parse("https://example.com/media/seg0.m4s").expect("segment url");
        let scope = store
            .scope::<crate::Hls<crate::test_pools::TestPools>>(&AssetSource::Remote {
                url: Url::parse("https://example.com/master.m3u8").expect("master url"),
                discriminator: None,
            })
            .expect("scope");
        let key = scope.key(&AssetResource::Url(url.clone())).expect("key");
        (scope, key, url)
    }

    #[kithara::test]
    fn committed_len_answers_from_the_availability_manifest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (scope, key, url) = segment_fixture(dir.path());

        let path = dir
            .path()
            .join(scope.asset_root())
            .join(key.rel_path().expect("relative key"));
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, b"unvouched-bytes").expect("write");

        let handle = ResourceHandle::new(&scope, &key, &url);
        assert_eq!(
            handle.committed_len(),
            None,
            "an unvouched file must be refetched, never sized"
        );

        let AcquisitionResult::Pending(writer) =
            scope.store().acquire_resource(&key, None).expect("acquire")
        else {
            panic!("unvouched file must reacquire as Pending");
        };
        writer.write_at(0, b"committed-bytes").expect("write_at");
        drop(writer.commit(Some(15)).expect("commit"));

        assert_eq!(handle.committed_len(), Some(15));
    }
}
