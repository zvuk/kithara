use std::sync::Weak;

use dashmap::DashMap;
#[cfg(target_arch = "wasm32")]
use dashmap::mapref::entry::Entry;
use kithara_platform::sync::{Arc, Mutex};
#[cfg(target_arch = "wasm32")]
use kithara_platform::{
    thread,
    tokio::task::{JoinHandle, spawn_blocking},
};

use crate::{layout::ResourceKey, resource::AssetResourceState};

/// Live lease resources keyed by their self-identifying resource key.
pub(super) type LiveRegistry = DashMap<ResourceKey, Weak<LiveResource>>;
pub(super) type RemoveFn = Arc<dyn Fn(&ResourceKey) + Send + Sync>;

pub(super) struct LiveResource {
    state: Mutex<AssetResourceState>,
    key: ResourceKey,
    registry: Weak<LiveRegistry>,
}

impl LiveResource {
    pub(super) fn new(
        key: ResourceKey,
        registry: Weak<LiveRegistry>,
        state: AssetResourceState,
    ) -> Self {
        Self {
            key,
            registry,
            state: Mutex::new(state),
        }
    }

    pub(super) fn set(&self, state: AssetResourceState) {
        *self.state.lock() = state;
    }

    pub(super) fn snapshot(&self) -> AssetResourceState {
        self.state.lock().clone()
    }

    #[cfg(target_arch = "wasm32")]
    fn retire_on_main(registry: &Arc<LiveRegistry>, key: &ResourceKey) -> Option<JoinHandle<()>> {
        match registry.try_entry(key.clone()) {
            Some(Entry::Occupied(entry)) if entry.get().strong_count() == 0 => {
                entry.remove();
            }
            Some(_) => {}
            None => {
                let key = key.clone();
                let registry = Arc::clone(registry);
                return Some(spawn_blocking(move || {
                    registry.remove_if(&key, |_, weak| weak.strong_count() == 0);
                }));
            }
        }
        None
    }
}

impl Drop for LiveResource {
    fn drop(&mut self) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        #[cfg(target_arch = "wasm32")]
        if thread::is_main_thread() {
            drop(Self::retire_on_main(&registry, &self.key));
            return;
        }
        registry.remove_if(&self.key, |_, weak| weak.strong_count() == 0);
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(tokio, browser, flash(false))]
    async fn deferred_cleanup_preserves_a_replacement_reader() {
        let registry = Arc::new(LiveRegistry::new());
        let key = ResourceKey::relative("asset", "ready");
        registry.insert(key.clone(), Weak::new());
        let mut locked = registry.get_mut(&key).expect("held shard");
        let cleanup = LiveResource::retire_on_main(&registry, &key).expect("deferred cleanup");
        let next = Arc::new(LiveResource::new(
            key.clone(),
            Arc::downgrade(&registry),
            AssetResourceState::Active,
        ));
        *locked = Arc::downgrade(&next);
        drop(locked);
        cleanup.await.expect("cleanup finished");
        let current = registry.get(&key).and_then(|entry| entry.upgrade());
        assert!(Arc::ptr_eq(&current.expect("replacement"), &next));
        drop(next);
        assert!(!registry.contains_key(&key));
    }
}
