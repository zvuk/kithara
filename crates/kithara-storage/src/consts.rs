use kithara_platform::time::Duration;

/// Watchdog timeout for the network-bound `wait_range_inner`: sized well
/// above the `kithara-net` `inactivity_timeout` (plus retry backoff) so a
/// stalled upstream is failed by the network layer (this wait then returns
/// `Failed`) before the deadlock-watchdog fires. Only a wait that never
/// returns after the fetch resolved is a real deadlock.
pub(crate) const WAIT_HANG_TIMEOUT: Duration = Duration::from_secs(180);
