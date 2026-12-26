use std::time::Duration;

/// Lease filename protecting a build directory during compilation and execution.
pub const FILE: &str = ".devtools-job-lease";

/// Heartbeat file refreshed while a build lease is held.
pub const HEARTBEAT: &str = ".devtools-job-heartbeat";

pub(crate) const LEASE_WAIT: Duration = Duration::from_secs(10 * 60);
pub const LEASE_HEARTBEAT: Duration = Duration::from_secs(30);
pub(crate) const LOCK_WAIT_POLL: Duration = Duration::from_secs(1);
pub const LOCK_WAIT_HEARTBEAT: Duration = Duration::from_secs(30);
pub(crate) const CHILD_POLL: Duration = Duration::from_millis(100);
