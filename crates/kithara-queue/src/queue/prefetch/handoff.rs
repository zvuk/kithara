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

struct ActiveJob<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    key: ResourceKey,
    store: AssetStore<S>,
    cancel: CancelToken,
    generation: u64,
}

struct Taken<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    key: ResourceKey,
    lease: Option<ResourceLease<S>>,
    generation: Option<u64>,
    /// An unwritten transfer held for playback until completion or release.
    cancel: Option<CancelToken>,
}

struct State<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    wanted_queue: Vec<PrefetchTarget<S>>,
    tried_set: HashSet<ResourceKey>,
    taken_set: VecDeque<Taken<S>>,
    active_job: Option<ActiveJob<S>>,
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
            let task_runtime = runtime.clone();
            drop(spawn_on(
                runtime,
                async move { worker.run(task_runtime).await },
            ));
        }
        if changed || start {
            self.worker.wake.notify_one();
        }
    }

    /// Transfer an unwritten request to playback without restarting it.
    /// A written prefix can release its writer for playback to resume.
    pub(crate) fn take_over(&self, key: &ResourceKey) {
        let mut state = self.worker.state.lock();
        state.generation += 1;
        let mut taken = state
            .taken_set
            .iter()
            .position(|taken| &taken.key == key)
            .and_then(|index| state.taken_set.remove(index))
            .unwrap_or_else(|| Taken {
                key: key.clone(),
                lease: None,
                generation: None,
                cancel: None,
            });
        if let Some(job) = state.active_job.as_ref().filter(|job| &job.key == key) {
            taken.generation = Some(job.generation);
            if !job.store.contains_range(key, 0..1) {
                taken.cancel = state.active_job.take().map(|job| job.cancel);
            }
        }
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
        if let Some(taken) = released
            && let Some(cancel) = &taken.cancel
        {
            cancel.cancel();
        }
        self.worker.wake.notify_one();
    }

    pub(crate) fn release(&self, keys: &[ResourceKey]) {
        let mut state = self.worker.state.lock();
        let previous = state.taken_set.len();
        let mut released: Vec<ResourceLease<S>> = Vec::new();
        state.taken_set.retain_mut(|taken| {
            let keep = keys.contains(&taken.key);
            if !keep {
                if let Some(cancel) = &taken.cancel {
                    cancel.cancel();
                }
                if let Some(lease) = taken.lease.take() {
                    released.push(lease);
                }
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
    async fn run(self: Arc<Self>, runtime: Handle) {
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
                let Some(cancel) = self.claim(&key, generation, ready, &store) else {
                    continue;
                };
                let worker = Arc::clone(&self);
                drop(spawn_on(&runtime, async move {
                    worker.prefetch(key, generation, config, cancel).await;
                }));
                continue;
            }
            tokio::select! {
                () = self.cancel.cancelled() => {},
                () = wake => {}
            }
        }
    }

    async fn prefetch(
        &self,
        key: ResourceKey,
        generation: u64,
        config: ResourceConfig<S>,
        cancel: CancelToken,
    ) {
        let mut lease = match config.prefetch(cancel).await {
            Ok(lease) => lease,
            Err(error) => {
                warn!(%error, "queue prefetch ended before completion");
                None
            }
        };
        let mut state = self.state.lock();
        if let Some(taken) = state
            .taken_set
            .iter_mut()
            .find(|taken| taken.key == key && taken.generation == Some(generation))
        {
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
        self.wake.notify_one();
    }

    fn claim(
        &self,
        key: &ResourceKey,
        generation: u64,
        ready: bool,
        store: &AssetStore<S>,
    ) -> Option<CancelToken> {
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
            store: store.clone(),
            cancel: cancel.clone(),
            generation,
        });
        drop(state);
        Some(cancel)
    }

    fn candidate(&self) -> Option<Candidate<S>> {
        let state = self.state.lock();
        if state.active_job.is_some() {
            return None;
        }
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
