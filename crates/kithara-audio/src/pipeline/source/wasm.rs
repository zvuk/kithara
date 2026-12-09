use kithara_platform::tokio::{runtime::Handle, task::spawn_blocking_on};

/// Runs a source rebuild as a blocking pool task.
pub(super) fn spawn_rebuild<F>(runtime: &Handle, job: F)
where
    F: FnOnce() + Send + 'static,
{
    drop(spawn_blocking_on(runtime, job));
}
