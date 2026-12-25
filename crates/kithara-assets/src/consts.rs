use std::num::NonZeroUsize;

use kithara_platform::time::Duration;

/// Default [`ProcessedWriter`] transform pass size. One pass over a 64 `KiB`
/// window keeps the pooled input and output buffers page-sized while still
/// committing most resources in a handful of passes.
pub(crate) const DEFAULT_CHUNK_SIZE: usize = 64 * 1024;

/// Default backstop between [`ReadinessGate`] wakeups. `notify_all` wakes the
/// gate on every state change. This bounds only how long a waiter sleeps
/// before checking an unsignaled abort.
pub(crate) const DEFAULT_GATE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The asset root an absolute key is filed under.
pub(crate) const ABSOLUTE_ROOT: &str = "__absolute__";

pub(crate) const DEFAULT_EXTENSION: &str = "bin";
pub(crate) const MAX_EXTENSION_LEN: usize = 16;
pub(crate) const HASH_BYTES: usize = 16;

/// Windows hashes a path as wide units under a domain of its own, so this
/// one names no platform there.
#[cfg(not(windows))]
pub(crate) const LOCAL_UNIX_DOMAIN: &[u8] = b"kithara.asset-root.local.unix.v1\0";

#[cfg(windows)]
pub(crate) const LOCAL_WINDOWS_DOMAIN: &[u8] = b"kithara.asset-root.local.windows.v1\0";

pub(crate) const REMOTE_DOMAIN: &[u8] = b"kithara.asset-root.remote.v1\0";
pub(crate) const MAX_COMPONENT_LEN: usize = 96;
pub(crate) const HASH_PREFIX_BYTES: usize = 16;

/// Default handle-cache capacity for durable stores (init + 2-3 media segments).
pub(crate) const DEFAULT_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(5).unwrap();
/// Default entry capacity for ephemeral memory stores where the cache holds all bytes.
pub(crate) const DEFAULT_EPHEMERAL_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(128).unwrap();
pub(crate) const DEFAULT_SEGMENT_RESERVATION: u64 = 1024 * 1024;

/// Startup marks an available-offline pin failed when a required payload is gone.
pub(crate) const MISSING_OFFLINE_PAYLOAD: &str = "missing committed payload on recovery";

/// Asset root the unit tests file their resources under.
#[cfg(test)]
pub(crate) const TEST_ASSET_ROOT: &str = "test_asset";
