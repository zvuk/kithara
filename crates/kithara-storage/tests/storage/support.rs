use kithara_storage::ResourceRead;
use kithara_test_utils::bufpool::pools;

pub(crate) use self::platform::open_test_resource;

/// Reads up to `len` bytes of `resource` at `offset` through a pooled buffer.
///
/// # Panics
///
/// Panics when the requested buffer exceeds the shared pool budget.
pub(crate) fn read_bytes<R: ResourceRead>(resource: &R, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = pools()
        .get_with_len::<u8>(len)
        .expect("read buffer fits the test pool budget");
    let read = resource.read_at(offset, &mut buf).unwrap_or(0);
    buf[..read].to_vec()
}

/// The resource each target stores test bytes in: a file on disk natively.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod platform {
    use std::path::PathBuf;

    use kithara_platform::CancelToken;
    use kithara_storage::{MmapOptions, MmapResource, Resource};
    use kithara_test_utils::TestTempDir;

    pub(crate) fn open_test_resource(
        temp_dir: &TestTempDir,
        name: &str,
        cancel: CancelToken,
    ) -> MmapResource {
        open_mmap_at(temp_dir.path().join(name), None, cancel)
    }

    /// Opens the mmap resource at `path`, sized up front when `initial_len` is set.
    ///
    /// # Panics
    ///
    /// Panics if the file cannot be opened.
    pub(crate) fn open_mmap_at(
        path: PathBuf,
        initial_len: Option<u64>,
        cancel: CancelToken,
    ) -> MmapResource {
        let opts = MmapOptions::for_path(path)
            .maybe_initial_len(initial_len)
            .build();
        Resource::open(cancel, opts).expect("open should succeed")
    }
}

/// The resource each target stores test bytes in: memory on wasm.
#[cfg(target_arch = "wasm32")]
pub(crate) mod platform {
    use kithara_platform::CancelToken;
    use kithara_storage::{MemOptions, MemResource};
    use kithara_test_utils::{TestTempDir, bufpool::pools};

    pub(crate) fn open_test_resource(
        temp_dir: &TestTempDir,
        name: &str,
        cancel: CancelToken,
    ) -> MemResource {
        let _ = (temp_dir, name);
        MemResource::new(cancel, pools().get::<u8>())
    }

    /// A committed in-memory resource pre-filled with `data`, the wasm stand-in
    /// for a file already on disk.
    ///
    /// # Panics
    ///
    /// Panics if the in-memory resource rejects its initial data.
    pub(crate) fn mem_resource_with_bytes(data: &[u8], cancel: CancelToken) -> MemResource {
        MemResource::open(
            cancel,
            MemOptions::builder()
                .buffer(pools().get::<u8>())
                .initial_data(data.to_vec())
                .build(),
        )
        .expect("an in-memory resource with initial data opens")
    }
}
