#[cfg(target_arch = "wasm32")]
use kithara_platform::tokio::sync::oneshot;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use kithara_platform::{
        sync::{Arc, OnceLock, mpsc},
        thread::{spawn_pool_thread, wrap_pool_task},
        tokio::{runtime::Handle, sync::oneshot},
    };

    type Job = Box<dyn FnOnce() + Send>;

    /// Transfer work runs independently of blocking readers on the caller's runtime.
    #[derive(Clone)]
    pub(crate) struct IoWorker {
        sender: Arc<OnceLock<mpsc::Sender<Job>>>,
        runtime: Handle,
    }

    impl Default for IoWorker {
        fn default() -> Self {
            Self::new(Handle::current())
        }
    }

    impl IoWorker {
        pub(crate) fn new(runtime: Handle) -> Self {
            Self {
                sender: Arc::default(),
                runtime,
            }
        }

        #[track_caller]
        pub(crate) fn submit<F, R>(&self, work: F) -> oneshot::Receiver<R>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            let sender = self.sender.get_or_init(|| {
                let (sender, receiver) = mpsc::channel::<Job>();
                let runtime = self.runtime.clone();
                drop(spawn_pool_thread("kithara-download-io", move || {
                    let _entered = runtime.enter();
                    while let Ok(job) = receiver.recv() {
                        if catch_unwind(AssertUnwindSafe(job)).is_err() {
                            tracing::error!("download I/O operation panicked");
                        }
                    }
                }));
                sender
            });
            let (done, result) = oneshot::channel();
            let job = wrap_pool_task(move || {
                let _ = done.send(work());
            });
            let _ = sender.send(Box::new(job));
            result
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::IoWorker;

#[cfg(target_arch = "wasm32")]
#[derive(Clone, Default)]
pub(crate) struct IoWorker;

#[cfg(target_arch = "wasm32")]
impl IoWorker {
    pub(crate) fn submit<F, R>(&self, work: F) -> oneshot::Receiver<R>
    where
        F: FnOnce() -> R + kithara_platform::maybe_send::MaybeSend + 'static,
        R: kithara_platform::maybe_send::MaybeSend + 'static,
    {
        let (done, result) = oneshot::channel();
        drop(kithara_platform::tokio::task::spawn_sync(move || {
            let _ = done.send(work());
        }));
        result
    }
}
