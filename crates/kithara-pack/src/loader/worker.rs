use futures::channel::oneshot;
use kithara_platform::{
    sync::OnceLock,
    tokio::{
        self,
        sync::{mpsc, mpsc::TrySendError, watch},
        task,
    },
};

use super::LoadError;

type Job = Box<dyn FnOnce() + Send>;

/// Store attachment and lease cleanup can park on a shard held by the downloader.
pub(super) struct Worker(OnceLock<Queue>);

struct Queue {
    sender: mpsc::Sender<Job>,
    space: watch::Receiver<()>,
}

impl Queue {
    fn channel() -> (Self, impl Future<Output = ()> + Send) {
        let (sender, mut jobs) = mpsc::channel::<Job>(1);
        let (available, space) = watch::channel(());
        let drain = async move {
            while let Some(job) = jobs.recv().await {
                available.send_replace(());
                job();
            }
        };
        (Self { sender, space }, drain)
    }

    /// Broadcast each free slot. An idle sender cannot reserve it.
    async fn submit(&self, mut job: Job) -> Result<(), LoadError> {
        let mut space = self.space.clone();
        loop {
            match self.sender.try_send(job) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Closed(_)) => return Err(LoadError::Interrupted),
                Err(TrySendError::Full(pending)) => job = pending,
            }
            space.changed().await.map_err(|_| LoadError::Interrupted)?;
        }
    }
}

impl Worker {
    pub(super) const fn new() -> Self {
        Self(OnceLock::new())
    }

    fn start() -> Queue {
        let (queue, drain) = Queue::channel();
        drop(task::spawn_blocking(move || {
            drop(task::spawn(drain));
        }));
        queue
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
        self.0.get_or_init(Self::start).submit(job).await?;
        result.await.map_err(|_| LoadError::Interrupted)?
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        task::{Context, Wake, Waker},
    };

    use futures::{channel::oneshot, poll};
    use kithara_platform::{sync::Arc, thread};
    use kithara_test_utils::kithara;

    use super::{Queue, Worker};

    #[derive(Default)]
    struct Woken(AtomicBool);

    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[kithara::test(tokio, browser, flash(false))]
    async fn an_idle_sender_cannot_claim_the_next_free_slot() {
        let (queue, drain) = Queue::channel();
        let mut drain = Box::pin(drain);
        queue.submit(Box::new(|| {})).await.expect("first job");
        let mut idle = Box::pin(queue.submit(Box::new(|| panic!("idle job"))));
        let (done, finished) = oneshot::channel();
        let mut next = Box::pin(queue.submit(Box::new(move || done.send(()).expect("reply"))));
        assert!(poll!(&mut idle).is_pending());
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(woken.clone());
        assert!(
            next.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        assert!(poll!(&mut drain).is_pending());
        assert!(woken.0.load(Ordering::Acquire));
        next.await.expect("active sender");
        assert!(poll!(&mut drain).is_pending());
        finished.await.expect("active job ran");
        drop(idle);
    }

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
