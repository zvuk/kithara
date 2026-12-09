use kithara_platform::{
    thread::{self, ThreadClass},
    tokio::runtime::Handle,
};

/// Runs a source rebuild on its own named feed-class thread inside `runtime`,
/// so a replacement never shares the Tokio blocking pool.
pub(super) fn spawn_rebuild<F>(runtime: &Handle, job: F)
where
    F: FnOnce() + Send + 'static,
{
    let runtime = runtime.clone();
    drop(thread::spawn_named("kithara-audio-rebuild", move || {
        drop(thread::set_current_class(ThreadClass::AudioFeed));
        let _guard = runtime.enter();
        job();
    }));
}
