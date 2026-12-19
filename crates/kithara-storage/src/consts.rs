use kithara_platform::time::Duration;

/// Watchdog timeout for the network-bound `wait_range_inner`.
/// Exceeds `kithara-net` `inactivity_timeout` plus retry backoff.
/// The network layer fails stalled upstreams first, returning `Failed`.
/// Only a wait that hangs after fetch resolution is a real deadlock.
pub(crate) const WAIT_HANG_TIMEOUT: Duration = Duration::from_secs(180);
