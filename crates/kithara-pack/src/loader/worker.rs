use futures::channel::oneshot;
use kithara_platform::{
    sync::OnceLock,
    tokio::{self, sync::mpsc, task},
};

use super::LoadError;

type Job = Box<dyn FnOnce() + Send>;

/// Store attachment and lease cleanup can park on a shard held by the downloader.
pub(super) struct Worker(OnceLock<mpsc::Sender<Job>>);

impl Worker {
    pub(super) const fn new() -> Self {
        Self(OnceLock::new())
    }

    fn start() -> mpsc::Sender<Job> {
        let (sender, mut jobs) = mpsc::channel::<Job>(1);
        drop(task::spawn_blocking(move || {
            drop(task::spawn(async move {
                while let Some(job) = jobs.recv().await {
                    job();
                }
            }));
        }));
        sender
    }

    pub(super) async fn run<T, F>(
        &self,
        open: impl FnOnce() -> F + Send + 'static,
    ) -> Result<T, LoadError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, LoadError>> + 'static,
    {
        let (mut reply, result) = oneshot::channel();
        let job = Box::new(move || {
            drop(task::spawn(async move {
                tokio::select! {
                    biased;
                    () = reply.cancellation() => {}
                    ready = open() => drop(reply.send(ready)),
                }
            }));
        });
        self.0
            .get_or_init(Self::start)
            .send(job)
            .await
            .map_err(|_| LoadError::Interrupted)?;
        result.await.map_err(|_| LoadError::Interrupted)?
    }
}

#[cfg(test)]
mod tests {
    use futures::{channel::oneshot, poll};
    use kithara_platform::thread;
    use kithara_test_utils::kithara;

    use super::Worker;

    #[kithara::test(tokio, browser, flash(false))]
    async fn dropped_opens_release_their_work_on_the_store_worker() {
        let worker = Worker::new();
        let caller = thread::current_thread_id();
        let (started, running) = oneshot::channel();
        let (release, gate) = oneshot::channel::<()>();
        let mut open = Box::pin(worker.run(move || async move {
            started.send(thread::current_thread_id()).expect("caller");
            gate.await.expect("pending until cancellation");
            Ok(())
        }));
        assert!(poll!(&mut open).is_pending());
        let owner = running.await.expect("worker started");
        assert_ne!(owner, caller);
        let second = worker
            .run(|| async { Ok(thread::current_thread_id()) })
            .await
            .expect("concurrent job");
        assert_eq!(owner, second);
        drop(open);
        let mut release = release;
        release.cancellation().await;
    }
}
