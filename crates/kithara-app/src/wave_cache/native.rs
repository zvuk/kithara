use kithara::platform::tokio::task::JoinHandle;

/// Stops the task behind `handle`.
pub(super) fn abort_task<T>(handle: &JoinHandle<T>) {
    handle.abort();
}
