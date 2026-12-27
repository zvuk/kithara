use std::time::Duration;

pub(crate) const OUTPUT_LIMIT: u64 = 1_048_576;
pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// The daemon's counters without its entry inventory or session summaries.
pub(crate) const STATS_REQUEST: &[u8] = b"{\"stats\":{\"include_entries\":false,\"include_summaries\":false,\"sort_by\":null,\"event_hours\":24,\"event_secs\":86400,\"client_epoch\":0}}\n";
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long a stopped daemon can keep its runtime handles before cleanup fails.
pub(crate) const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
/// Windows names a handle that another process still holds a sharing violation.
/// Other platforms reuse the number for an unrelated fault.
pub(super) const SHARING_VIOLATION: i32 = 32;
pub(crate) const DAEMON_IDLE_TIMEOUT: &str = "180";
