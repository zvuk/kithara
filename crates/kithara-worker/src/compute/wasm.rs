use kithara_platform::sync::Arc;

use super::ComputeSubmitError;
use crate::{config::PoolConfig, threads::Threads};

/// Owned compute pool that runs each admitted job on its own spawned thread.
pub(crate) struct ComputePool {
    pub(super) threads: Arc<Threads>,
}

impl ComputePool {
    pub(super) fn new(threads: Arc<Threads>) -> Self {
        Self { threads }
    }

    pub(super) fn spawner(&self, config: &PoolConfig) -> Result<Spawner, ComputeSubmitError> {
        let PoolConfig::OwnedLazy(config) = config else {
            return Err(ComputeSubmitError::Unavailable);
        };
        Ok(Spawner {
            name: config.name.clone(),
            threads: Arc::clone(&self.threads),
        })
    }

    /// Admitted jobs run detached, so there is no pool to stop.
    pub(crate) fn stop(&self) {}
}

pub(super) struct Spawner {
    name: String,
    threads: Arc<Threads>,
}

impl Spawner {
    pub(super) fn spawn<F: FnOnce() + Send + 'static>(self, job: F) {
        self.threads.spawn(self.name, job);
    }
}
