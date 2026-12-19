use kithara_platform::time::Duration;

/// Watchdog budget for the blocking [`Read`](std::io::Read) adapter.
/// The network inactivity timeout and retry budget must fail stalled ranges first.
/// Only a read that neither progresses nor fails is a hang.
/// Sized like the storage and HLS blocking-wait watchdogs.
pub(crate) const READ_HANG_TIMEOUT: Duration = Duration::from_secs(180);
