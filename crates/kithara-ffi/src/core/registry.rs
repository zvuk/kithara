use std::collections::{HashMap, HashSet};

use kithara::{events::TrackId, platform::sync::Arc};

use crate::item::AudioPlayerItem;

/// Client identities retained through in-flight queue mutations.
#[derive(Default, derive_more::Deref, derive_more::DerefMut)]
pub(crate) struct ItemRegistry {
    #[deref]
    #[deref_mut]
    entries: HashMap<TrackId, Arc<AudioPlayerItem>>,
    generations: HashMap<TrackId, u64>,
    pub(crate) pending: usize,
    pub(crate) revision: u64,
}

impl ItemRegistry {
    pub(crate) fn drain_with_generations(&mut self) -> Vec<(Arc<AudioPlayerItem>, Option<u64>)> {
        let mut generations = std::mem::take(&mut self.generations);
        self.entries
            .drain()
            .map(|(id, item)| (item, generations.remove(&id)))
            .collect()
    }

    pub(crate) fn record_generation(&mut self, id: TrackId, generation: u64) {
        self.generations
            .entry(id)
            .and_modify(|current| *current = (*current).max(generation))
            .or_insert(generation);
    }

    pub(crate) fn take_retired(
        &mut self,
        live: &HashSet<TrackId>,
    ) -> Vec<(Arc<AudioPlayerItem>, Option<u64>)> {
        self.entries
            .extract_if(|id, _| !live.contains(id))
            .map(|(id, item)| (item, self.generations.remove(&id)))
            .collect()
    }
}
