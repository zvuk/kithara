//! Owner of a Host for the offline harness: a dedicated thread natively, the
//! calling thread on wasm, where the caller is already the worker the Host
//! belongs to.

#[cfg(target_arch = "wasm32")]
pub(super) use inline::InlineOwner as HostOwner;
#[cfg(not(target_arch = "wasm32"))]
pub(super) use kithara_test_utils::off_thread::OffThread as HostOwner;

#[cfg(target_arch = "wasm32")]
mod inline {
    use futures::channel::oneshot;
    use kithara::platform::{
        sync::{
            Mutex,
            mpsc::{Sender, channel},
        },
        thread::spawn_named,
    };

    type ControlJob = Box<dyn FnOnce() + Send>;

    pub(in crate::offline) struct InlineOwner<T> {
        value: Mutex<T>,
        controls: Sender<ControlJob>,
        done: oneshot::Receiver<()>,
    }

    impl<T: 'static> InlineOwner<T> {
        pub(in crate::offline) async fn spawn<E, I>(_name: &'static str, init: I) -> Result<Self, E>
        where
            I: FnOnce() -> Result<T, E>,
        {
            let value = init()?;
            let (started, ready) = oneshot::channel();
            let (finished, done) = oneshot::channel();
            let (controls, incoming) = channel::<ControlJob>();
            spawn_named("offline-control", move || {
                let _ = started.send(());
                while let Ok(job) = incoming.recv() {
                    job();
                }
                let _ = finished.send(());
            });
            ready.await.expect("offline control worker starts");
            Ok(Self {
                value: Mutex::new(value),
                controls,
                done,
            })
        }

        pub(in crate::offline) async fn call<R, F>(&self, job: F) -> R
        where
            F: FnOnce(&mut T) -> R,
        {
            job(&mut self.value.lock())
        }

        pub(in crate::offline) async fn run<R, F>(&self, job: F) -> R
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            let (reply_tx, reply_rx) = oneshot::channel();
            self.controls
                .send(Box::new(move || {
                    let _ = reply_tx.send(job());
                }))
                .expect("offline control worker is alive");
            reply_rx.await.expect("offline control call completes")
        }

        pub(in crate::offline) async fn close(self) {
            let Self {
                value,
                controls,
                done,
            } = self;
            drop(controls);
            let _ = done.await;
            drop(value);
        }
    }
}
