#![forbid(unsafe_code)]

use std::fmt;

use arc_swap::ArcSwapOption;
use kithara_bufpool::ByteBuffer;
use kithara_config::Config;
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex, Retired},
};
use rangemap::RangeSet;

use crate::{
    StorageError, StorageResult,
    backend::{
        resource::ResourceWriter,
        traits::{Driver, DriverState},
    },
};

/// Options for creating a [`MemResource`].
#[derive(Debug, Config)]
#[config(construction)]
#[non_exhaustive]
pub struct MemOptions {
    /// Pool-owned working buffer for this resource.
    #[config(skip = "transferred to the driver state")]
    pub buffer: ByteBuffer,
    /// Pre-fill the resource with this data (committed on creation).
    #[config(skip = "consumed when the resource is opened")]
    pub initial_data: Option<Vec<u8>>,
    /// Initial capacity hint in bytes.
    /// The buffer starts with this capacity but grows as needed on writes.
    /// Defaults to 0 (start empty, grow on demand).
    #[config(skip = "consumed to reserve the initial buffer", builder(default))]
    pub capacity: usize,
}

/// Internal state of the growable memory driver.
pub(super) struct MemState {
    /// Pool-managed byte buffer. Grows through `ensure_len()`.
    pub(super) buf: ByteBuffer,
    /// Logical length: highest write extent across all writes.
    pub(super) len: u64,
}

/// In-memory storage driver backed by a growable byte pool buffer.
///
/// Uses the pooled buffer injected through [`MemOptions`] for memory management
/// with byte-budget enforcement. Data is never evicted -
/// [`valid_window()`](crate::DriverIo::valid_window) returns `None`.
///
/// `path()` returns `None`.
pub struct MemDriver {
    /// Immutable committed snapshot for the lock-free read fast path.
    pub(super) committed: ArcSwapOption<Vec<u8>>,
    pub(super) retired: Mutex<Retired<Vec<u8>>>,
    pub(super) state: Mutex<MemState>,
}

impl fmt::Debug for MemDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock();
        f.debug_struct("MemDriver")
            .field("len", &state.len)
            .field("capacity", &state.buf.capacity())
            .field("committed", &self.committed.load().is_some())
            .field("retired", &"writer-owned")
            .finish()
    }
}

impl Driver for MemDriver {
    type Options = MemOptions;

    /// Zero-length committed data publishes no snapshot, matching the mmap `Empty` contract where
    /// `committed_len()` returns `None`.
    fn open(opts: MemOptions) -> StorageResult<(Self, DriverState)> {
        let MemOptions {
            initial_data,
            capacity,
            mut buffer,
        } = opts;

        let (len, init_state, committed) = if let Some(data) = initial_data {
            let data_len = data.len();
            if data_len > 0 {
                buffer
                    .ensure_len(data_len)
                    .map_err(|_| StorageError::Failed("byte budget exhausted".to_string()))?;
                buffer[..data_len].copy_from_slice(&data);
            }
            let len = u64::try_from(data_len).map_err(|err| {
                StorageError::Failed(format!(
                    "memory open: initial len {data_len} does not fit u64: {err}"
                ))
            })?;
            let mut available = RangeSet::new();
            if len > 0 {
                available.insert(0..len);
            }
            let committed = if data.is_empty() {
                ArcSwapOption::empty()
            } else {
                ArcSwapOption::from(Some(Arc::new(data)))
            };
            (
                len,
                DriverState {
                    available,
                    is_committed: true,
                    final_len: Some(len),
                },
                committed,
            )
        } else {
            if capacity > 0 {
                buffer
                    .ensure_len(capacity)
                    .map_err(|_| StorageError::Failed("byte budget exhausted".to_string()))?;
            }
            (0, DriverState::default(), ArcSwapOption::empty())
        };

        let driver = Self {
            committed,
            retired: Mutex::default(),
            state: Mutex::new(MemState { len, buf: buffer }),
        };

        Ok((driver, init_state))
    }
}

/// In-memory storage resource.
///
/// Type alias for [`ResourceWriter<MemDriver>`]. Drop-in replacement for
/// [`MmapResource`](crate::MmapResource) on platforms without filesystem access.
pub type MemResource = ResourceWriter<MemDriver>;

impl MemResource {
    /// Create a new empty in-memory resource.
    ///
    /// # Panics
    ///
    /// Panics if `MemDriver::open` rejects the empty pooled buffer.
    #[must_use]
    pub fn new(cancel: CancelToken, buffer: ByteBuffer) -> Self {
        Self::open(cancel, MemOptions::builder().buffer(buffer).build())
            .expect("BUG: MemDriver::open with default options is infallible")
    }
}
