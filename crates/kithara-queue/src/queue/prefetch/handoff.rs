use std::collections::{HashSet, VecDeque};

use kithara_assets::{AssetResourceState, AssetStore, ResourceKey, ResourceLease};
use kithara_bufpool::HasPool;
use kithara_platform::{
    CancelScope, CancelToken,
    sync::{Arc, Mutex, Notify},
    tokio::{self, runtime::Handle, task::spawn_on},
};
use kithara_play::ResourceConfig;
use tracing::warn;

pub(crate) struct PrefetchTarget<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) key: ResourceKey,
    pub(crate) store: AssetStore<S>,
    pub(crate) config: ResourceConfig<S>,
}

struct Candidate<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    generation: u64,
    target: PrefetchTarget<S>,
}

struct ActiveJob {
    key: ResourceKey,
    cancel: CancelToken,
    generation: u64,
}

struct Taken<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    key: ResourceKey,
    lease: Option<ResourceLease<S>>,
}

struct State<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    wanted_queue: Vec<PrefetchTarget<S>>,
    tried_set: HashSet<ResourceKey>,
    taken_set: VecDeque<Taken<S>>,
    active_job: Option<ActiveJob>,
    generation: u64,
    started: bool,
}

struct Worker<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    state: Mutex<State<S>>,
    wake: Notify,
    cancel: CancelToken,
}

pub(crate) struct PrefetchCoordinator<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    worker: Arc<Worker<S>>,
    runtime: Option<Handle>,
}

impl<S> PrefetchCoordinator<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn new(parent: Option<CancelToken>, runtime: Option<Handle>) -> Self {
        Self {
            worker: Arc::new(Worker {
                state: Mutex::new(State {
                    wanted_queue: Vec::new(),
                    tried_set: HashSet::new(),
                    taken_set: VecDeque::new(),
                    active_job: None,
                    generation: 0,
                    started: false,
                }),
                wake: Notify::default(),
                cancel: CancelScope::new(parent).token(),
            }),
            runtime,
        }
    }

    pub(crate) fn update(&self, mut targets: Vec<PrefetchTarget<S>>) {
        targets.truncate(2);
        let mut state = self.worker.state.lock();
        let changed = state
            .wanted_queue
            .iter()
            .map(|target| &target.key)
            .ne(targets.iter().map(|target| &target.key));
        if changed {
            state.generation += 1;
            state
                .tried_set
                .retain(|key| targets.iter().any(|target| &target.key == key));
            if let Some(job) = &state.active_job
                && !targets.iter().any(|target| target.key == job.key)
            {
                job.cancel.cancel();
            }
        }
        state.wanted_queue = targets;
        let start = !state.started && !state.wanted_queue.is_empty() && self.runtime.is_some();
        state.started |= start;
        drop(state);
        if start && let Some(runtime) = &self.runtime {
            let worker = Arc::clone(&self.worker);
            drop(spawn_on(runtime, async move { worker.run().await }));
        }
        if changed || start {
            self.worker.wake.notify_one();
        }
    }

    /// Cancel I/O immediately. The asset election holds playback behind the
    /// current chunk until File leaves its prefix; the control thread never waits.
    pub(crate) fn take_over(&self, key: &ResourceKey) {
        let mut state = self.worker.state.lock();
        state.generation += 1;
        let taken = state
            .taken_set
            .iter()
            .position(|taken| &taken.key == key)
            .and_then(|index| state.taken_set.remove(index))
            .unwrap_or_else(|| Taken {
                key: key.clone(),
                lease: None,
            });
        state.taken_set.push_back(taken);
        let released = if state.taken_set.len() > 16 {
            state.taken_set.pop_front()
        } else {
            None
        };
        if let Some(job) = &state.active_job
            && &job.key == key
        {
            job.cancel.cancel();
        }
        drop(state);
        drop(released);
        self.worker.wake.notify_one();
    }

    pub(crate) fn release(&self, keys: &[ResourceKey]) {
        let mut state = self.worker.state.lock();
        let previous = state.taken_set.len();
        let mut released: Vec<ResourceLease<S>> = Vec::new();
        state.taken_set.retain_mut(|taken| {
            let keep = keys.contains(&taken.key);
            if !keep && let Some(lease) = taken.lease.take() {
                released.push(lease);
            }
            keep
        });
        let changed = state.taken_set.len() != previous;
        drop(state);
        drop(released);
        if changed {
            self.worker.wake.notify_one();
        }
    }
}

impl<S> Drop for PrefetchCoordinator<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn drop(&mut self) {
        self.worker.cancel.cancel();
    }
}

impl<S> Worker<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    async fn run(&self) {
        loop {
            let wake = self.wake.notified();
            if self.cancel.is_cancelled() {
                let taken = std::mem::take(&mut self.state.lock().taken_set);
                drop(taken);
                return;
            }
            if let Some(Candidate {
                generation,
                target: PrefetchTarget { key, store, config },
            }) = self.candidate()
            {
                let ready = matches!(
                    store.resource_state(&key),
                    Ok(AssetResourceState::Committed { .. } | AssetResourceState::Active)
                );
                let Some(cancel) = self.claim(&key, generation, ready) else {
                    continue;
                };
                let mut lease = match config.prefetch(cancel).await {
                    Ok(lease) => lease,
                    Err(error) => {
                        warn!(%error, "queue prefetch ended before completion");
                        None
                    }
                };
                let mut state = self.state.lock();
                if let Some(taken) = state.taken_set.iter_mut().find(|taken| taken.key == key) {
                    std::mem::swap(&mut taken.lease, &mut lease);
                }
                if state
                    .active_job
                    .as_ref()
                    .is_some_and(|job| job.generation == generation && job.key == key)
                {
                    state.active_job = None;
                }
                drop(state);
                drop(lease);
                continue;
            }
            tokio::select! {
                () = self.cancel.cancelled() => {},
                () = wake => {}
            }
        }
    }

    fn claim(&self, key: &ResourceKey, generation: u64, ready: bool) -> Option<CancelToken> {
        let mut state = self.state.lock();
        if self.cancel.is_cancelled()
            || state.generation != generation
            || !state.wanted_queue.iter().any(|target| &target.key == key)
            || state.taken_set.iter().any(|taken| &taken.key == key)
        {
            return None;
        }
        state.tried_set.insert(key.clone());
        if ready {
            return None;
        }
        let cancel = self.cancel.child();
        state.active_job = Some(ActiveJob {
            key: key.clone(),
            cancel: cancel.clone(),
            generation,
        });
        drop(state);
        Some(cancel)
    }

    fn candidate(&self) -> Option<Candidate<S>> {
        let state = self.state.lock();
        let candidate = state
            .wanted_queue
            .iter()
            .find(|target| {
                !state.tried_set.contains(&target.key)
                    && !state.taken_set.iter().any(|taken| taken.key == target.key)
            })
            .map(|target| Candidate {
                generation: state.generation,
                target: PrefetchTarget {
                    key: target.key.clone(),
                    store: target.store.clone(),
                    config: target.config.clone(),
                },
            });
        drop(state);
        candidate
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "tests.rs"]
mod tests;
