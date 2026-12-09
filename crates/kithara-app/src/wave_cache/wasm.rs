use kithara::platform::tokio::task::JoinHandle;

/// Leaves the task behind `handle` running: the browser build does not abort it.
pub(super) fn abort_task<T>(_: &JoinHandle<T>) {}
