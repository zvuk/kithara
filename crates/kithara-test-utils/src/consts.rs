pub(crate) const BYTE_MAX_BUFFERS: usize = 32;
pub(crate) const BYTE_MAX_RETAINED_CAPACITY: usize = 2 * 1024 * 1024;
pub(crate) const DEFAULT_OVERALL_BYTES: usize = 256 * 1024 * 1024;
pub(crate) const SAMPLE_MAX_BUFFERS: usize = 128;
pub(crate) const SAMPLE_MAX_RETAINED_CAPACITY: usize = 200_000;

#[cfg(all(test, feature = "no-block"))]
pub(crate) const BUDGET_MS: u64 = 5;

#[cfg(all(test, feature = "no-block"))]
pub(crate) const SLEEP_MS: u64 = 1;
