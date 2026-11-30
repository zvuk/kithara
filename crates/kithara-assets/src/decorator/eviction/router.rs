use std::collections::{HashMap, hash_map::Entry};

use kithara_platform::{
    sync::{Arc, Mutex},
    tokio::sync::mpsc,
};

use crate::layout::ResourceKey;

type SubscriptionId = u64;
type RootSubscribers = HashMap<SubscriptionId, mpsc::UnboundedSender<ResourceKey>>;

#[derive(Default)]
struct RouterState {
    subscribers: HashMap<Arc<str>, RootSubscribers>,
    next_id: SubscriptionId,
}

impl RouterState {
    fn allocate_id(&mut self) -> SubscriptionId {
        loop {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1);
            if self
                .subscribers
                .values()
                .all(|subscribers| !subscribers.contains_key(&id))
            {
                return id;
            }
        }
    }

    fn remove(&mut self, asset_root: &Arc<str>, id: SubscriptionId) {
        let Entry::Occupied(mut subscribers) = self.subscribers.entry(Arc::clone(asset_root))
        else {
            return;
        };
        subscribers.get_mut().remove(&id);
        if subscribers.get().is_empty() {
            subscribers.remove();
        }
    }
}

/// Per-`asset_root` eviction fanout.
#[derive(Clone, Default, derive_more::Debug)]
pub(crate) struct EvictionRouter {
    #[debug(skip)]
    state: Arc<Mutex<RouterState>>,
}

impl EvictionRouter {
    /// Route an evicted key to every subscriber for its `asset_root`.
    /// No-op for absolute keys (no `asset_root`) or unsubscribed roots.
    pub(crate) fn route(&self, key: &ResourceKey) {
        let Some(root) = key.asset_root() else {
            return;
        };
        let subscribers =
            self.state
                .lock()
                .subscribers
                .get(root)
                .map_or_else(Default::default, |subscribers| {
                    subscribers
                        .values()
                        .cloned()
                        .collect::<Vec<mpsc::UnboundedSender<ResourceKey>>>()
                });
        for tx in subscribers {
            tx.send(key.clone()).ok();
        }
    }

    /// Register `tx` to receive evictions under `asset_root`, returning an
    /// RAII guard that deregisters only this subscription on drop.
    pub(crate) fn subscribe(
        &self,
        asset_root: Arc<str>,
        tx: mpsc::UnboundedSender<ResourceKey>,
    ) -> EvictionSubscription {
        let id = {
            let mut state = self.state.lock();
            let id = state.allocate_id();
            state
                .subscribers
                .entry(Arc::clone(&asset_root))
                .or_default()
                .insert(id, tx);
            id
        };
        EvictionSubscription {
            asset_root,
            id,
            state: Arc::clone(&self.state),
        }
    }
}

/// RAII guard from
/// [`AssetStore::subscribe_eviction`](crate::AssetStore::subscribe_eviction);
/// deregisters the subscription on drop.
#[must_use = "drop the guard to deregister the eviction subscription"]
pub struct EvictionSubscription {
    asset_root: Arc<str>,
    state: Arc<Mutex<RouterState>>,
    id: SubscriptionId,
}

impl Drop for EvictionSubscription {
    fn drop(&mut self) {
        self.state.lock().remove(&self.asset_root, self.id);
    }
}
