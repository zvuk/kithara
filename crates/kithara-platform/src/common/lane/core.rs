use std::{
    collections::VecDeque,
    future::Future,
    mem,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    task::{Context, Poll},
};

#[cfg(target_arch = "wasm32")]
use crate::tokio::task::spawn_sync;
#[cfg(not(target_arch = "wasm32"))]
use crate::tokio::{runtime::Handle, task::spawn_on};
use crate::{
    sync::{Arc, Mutex},
    tokio::sync::oneshot,
};

/// Why a lane job produced no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, derive_more::Display, derive_more::Error)]
pub enum LaneError {
    /// The drain stopped before running the job.
    #[display("lane job was abandoned before it ran")]
    Abandoned,
    /// The job panicked. The lane kept serving the jobs behind it.
    #[display("lane job panicked")]
    Panicked,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Box<dyn FnOnce() + Send>>,
    #[cfg(not(target_arch = "wasm32"))]
    runtime: Option<Handle>,
    serving: bool,
}

/// An owner's queue of short synchronous I/O jobs that shares one pool task.
///
/// At most one pool task serves a lane. It runs queued jobs in submission order
/// until the queue is empty, then returns its thread to the pool, so a burst of
/// events reuses one pool thread instead of growing the pool. Jobs always run:
/// dropping a [`LaneTask`] or every lane handle does not cancel them.
/// Jobs and results must be `Send` on every platform, including wasm workers.
///
/// Native jobs run on an I/O pool independent of Tokio's blocking workers.
/// The first submission captures the Tokio context and lifetime for later jobs,
/// including submissions from a thread outside that context.
#[derive(Clone, Default)]
pub struct SerialLane(Arc<Mutex<Queue>>);

impl SerialLane {
    /// Queue `job` behind the lane's earlier jobs.
    pub fn spawn<F, R>(&self, job: F) -> LaneTask<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let job = Box::new(move || {
            let outcome = catch_unwind(AssertUnwindSafe(job)).map_err(|_| LaneError::Panicked);
            drop(tx.send(outcome));
        });
        let mut queue = self.0.lock();
        #[cfg(not(target_arch = "wasm32"))]
        let runtime = queue.runtime.get_or_insert_with(Handle::current).clone();
        queue.jobs.push_back(job);
        let start = !mem::replace(&mut queue.serving, true);
        drop(queue);
        if start {
            let pending = PendingDrain(Some(Arc::clone(&self.0)));
            #[cfg(not(target_arch = "wasm32"))]
            {
                let context = runtime.clone();
                let work = crate::thread::wrap_pool_task(move || {
                    let _entered = context.enter();
                    pending.run();
                });
                drop(spawn_on(&runtime, async move {
                    blocking::unblock(work).await;
                }));
            }
            #[cfg(target_arch = "wasm32")]
            drop(spawn_sync(move || pending.run()));
        }
        LaneTask(rx)
    }
}

/// Resets an unstarted or unwinding drain until the queue becomes idle.
struct PendingDrain(Option<Arc<Mutex<Queue>>>);

impl PendingDrain {
    fn run(mut self) {
        if let Some(queue) = &self.0 {
            serve(queue);
        }
        self.0 = None;
    }
}

impl Drop for PendingDrain {
    fn drop(&mut self) {
        if let Some(queue) = self.0.take() {
            let jobs = {
                let mut queue = queue.lock();
                queue.serving = false;
                mem::take(&mut queue.jobs)
            };
            drop(jobs);
        }
    }
}

fn serve(queue: &Mutex<Queue>) {
    loop {
        let job = {
            let mut queue = queue.lock();
            let Some(job) = queue.jobs.pop_front() else {
                queue.serving = false;
                drop(queue);
                return;
            };
            job
        };
        if catch_unwind(AssertUnwindSafe(job)).is_err() {
            tracing::error!("lane job result handling panicked");
        }
    }
}

/// The result of a job queued on a [`SerialLane`].
pub struct LaneTask<R>(oneshot::Receiver<Result<R, LaneError>>);

impl<R> Future for LaneTask<R> {
    type Output = Result<R, LaneError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|received| received.unwrap_or(Err(LaneError::Abandoned)))
    }
}
