use std::future::Future;

use kithara::platform::{
    CancelToken,
    thread::{self, JoinHandle},
    tokio::{
        runtime::Handle,
        sync::{mpsc::UnboundedReceiver, oneshot},
    },
};

use super::{Engine, EngineError, Envelope, serve};

pub(crate) struct Driver {
    thread: JoinHandle<()>,
}

impl Driver {
    pub(crate) fn finish(self) -> Result<(), EngineError> {
        let joined = self.thread.join();
        joined.map_err(|_| EngineError::Panicked)
    }
}

/// Runs `job` on a named OS thread that drives its future on `runtime`.
pub(crate) fn spawn_dedicated<F, Fut>(runtime: &Handle, name: &str, job: F) -> JoinHandle<()>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let driven = runtime.clone();
    thread::spawn_named(name, move || {
        driven.block_on(job());
    })
}

pub(crate) fn spawn(
    runtime: &Handle,
    build: impl FnOnce() -> Result<Engine, EngineError> + Send + 'static,
    commands: UnboundedReceiver<Envelope>,
    cancel: CancelToken,
) -> Result<Driver, EngineError> {
    let (built_tx, built) = oneshot::channel();
    let thread = spawn_dedicated(runtime, "kithara-app-engine", move || {
        serve(build, built_tx, commands, cancel)
    });
    match runtime
        .block_on(built)
        .unwrap_or(Err(EngineError::Panicked))
    {
        Ok(()) => Ok(Driver { thread }),
        Err(error) => {
            thread.join().map_err(|_| EngineError::Panicked)?;
            Err(error)
        }
    }
}
