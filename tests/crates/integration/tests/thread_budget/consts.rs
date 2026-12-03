use kithara::platform::time::Duration;

pub(super) const QUIESCE_WATCHDOG: Duration = Duration::from_secs(30);
pub(super) const RUNTIME_THREADS: usize = 2;
