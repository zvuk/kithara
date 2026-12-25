use std::{
    collections::VecDeque,
    future::Future,
    mem,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    task::{Context, Poll},
};

use platform::Executor;

use crate::{
    sync::{Arc, Mutex},
    tokio::sync::oneshot,
};

/// Why a lane job produced no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, derive_more::Display, derive_more::Error)]
#[non_exhaustive]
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
    executor: Executor,
    jobs: VecDeque<Box<dyn FnOnce() + Send>>,
    serving: bool,
}

/// FIFO synchronous I/O on one shared pool task per owner. Dropping handles or
/// results does not cancel queued work; jobs and results must be `Send`.
/// Native jobs share one independent I/O thread and retain their owner's Tokio context.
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
        let spawner = queue.executor.claim();
        queue.jobs.push_back(job);
        let start = !mem::replace(&mut queue.serving, true);
        drop(queue);
        if start {
            spawner.spawn(PendingDrain(Some(Arc::clone(&self.0))));
        }
        LaneTask(rx)
    }
}

/// Resets an unstarted or unwinding drain until the queue becomes idle.
struct PendingDrain(Option<Arc<Mutex<Queue>>>);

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

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use std::num::NonZeroUsize;

    use super::{PendingDrain, Queue, SerialLane, serve_one};
    use crate::{
        sync::{Arc, Mutex},
        tokio::{runtime::Handle, task::spawn_on},
    };

    /// The Tokio runtime a lane drains on: the one bound at construction, else the
    /// one current at the first submission.
    #[derive(Default)]
    pub(super) struct Executor(Option<Handle>);

    impl Executor {
        pub(super) const fn bound(runtime: Handle) -> Self {
            Self(Some(runtime))
        }

        /// Pin the lane's runtime and return what starts a drain on it.
        pub(super) fn claim(&mut self) -> Spawner {
            Spawner(self.0.get_or_insert_with(Handle::current).clone())
        }
    }

    impl SerialLane {
        /// Bind native submissions to their owning runtime before the first job.
        #[must_use]
        pub fn new(runtime: Handle) -> Self {
            Self(Arc::new(Mutex::new(Queue {
                executor: Executor::bound(runtime),
                ..Queue::default()
            })))
        }
    }

    /// Starts a drain on the blocking pool, inside its owner's Tokio context.
    pub(super) struct Spawner(Handle);

    impl Spawner {
        pub(super) fn spawn(self, mut pending: PendingDrain) {
            let Self(runtime) = self;
            blocking::set_max_blocking_threads(NonZeroUsize::MIN);
            let context = runtime.clone();
            drop(spawn_on(&runtime, async move {
                let mut submitted = false;
                loop {
                    let Some(queue) = pending.0.clone() else {
                        break;
                    };
                    let entered = context.clone();
                    let work = crate::thread::wrap_pool_task(move || {
                        let _entered = entered.enter();
                        serve_one(&queue)
                    });
                    let work = blocking::unblock(work);
                    if !submitted {
                        tracing::trace!(
                            target: "kithara_platform_probe",
                            probe = "serial_lane_submitted"
                        );
                        submitted = true;
                    }
                    if !work.await {
                        pending.0 = None;
                        break;
                    }
                }
            }));
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use super::{PendingDrain, serve_one};
    use crate::tokio::task::spawn_sync;

    /// A wasm lane binds no runtime: every drain runs as a blocking pool task.
    #[derive(Default)]
    pub(super) struct Executor;

    impl Executor {
        pub(super) fn claim(&mut self) -> Spawner {
            Spawner
        }
    }

    pub(super) struct Spawner;

    impl Spawner {
        pub(super) fn spawn(self, mut pending: PendingDrain) {
            drop(spawn_sync(move || {
                if let Some(queue) = &pending.0 {
                    while serve_one(queue) {}
                }
                pending.0 = None;
            }));
        }
    }
}

fn serve_one(queue: &Mutex<Queue>) -> bool {
    let job = {
        let mut queue = queue.lock();
        let Some(job) = queue.jobs.pop_front() else {
            queue.serving = false;
            drop(queue);
            tracing::trace!(target: "kithara_platform_probe", probe = "serial_lane_idle");
            return false;
        };
        job
    };
    if catch_unwind(AssertUnwindSafe(job)).is_err() {
        tracing::error!("lane job result handling panicked");
    }
    let mut queue = queue.lock();
    if queue.jobs.is_empty() {
        queue.serving = false;
        drop(queue);
        tracing::trace!(target: "kithara_platform_probe", probe = "serial_lane_idle");
        false
    } else {
        true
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
