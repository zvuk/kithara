use std::collections::HashSet;

use kithara::{platform::sync::Arc, queue::QueueError};

use super::NativeInner;
use crate::{item::AudioPlayerItem, types::FfiError};
struct Mutation<'a>(&'a NativeInner);

impl Drop for Mutation<'_> {
    fn drop(&mut self) {
        let revision = {
            let mut items = self.0.items.lock();
            items.pending -= 1;
            items.revision += 1;
            (items.pending == 0).then_some(items.revision)
        };
        let Some(revision) = revision else { return };
        let live: HashSet<_> = self.0.queue.tracks().iter().map(|track| track.id).collect();
        let retired: Vec<Arc<AudioPlayerItem>> = {
            let mut items = self.0.items.lock();
            if items.pending != 0 || items.revision != revision {
                return;
            }
            for (id, item) in items.iter() {
                *item.inserted.lock() = live.contains(id);
            }
            items
                .extract_if(|id, _| !live.contains(id))
                .map(|(_, item)| item)
                .collect()
        };
        drop(retired);
    }
}

impl NativeInner {
    pub(crate) fn append(&self, item: &Arc<AudioPlayerItem>) -> Result<(), FfiError> {
        let source = self.resources.source(item, self.queue.bus())?;
        let id = item.track_id();
        self.enqueue(item, || {
            self.queue
                .append_with_id(id, source)
                .map(|_| ())
                .map_err(|error| FfiError::Internal {
                    description: error.to_string(),
                })
        })
    }

    /// Registers `item` before `add` puts it into the queue: a load that
    /// fails at once reports its status while `add` is still returning, and
    /// the event bridge drops a status for an item it cannot find.
    fn enqueue(
        &self,
        item: &Arc<AudioPlayerItem>,
        add: impl FnOnce() -> Result<(), FfiError>,
    ) -> Result<(), FfiError> {
        let _mutation = self.mutation(Some(item));
        item.restart_bridge();
        add()?;
        *item.inserted.lock() = true;
        Ok(())
    }

    fn mutation(&self, item: Option<&Arc<AudioPlayerItem>>) -> Mutation<'_> {
        {
            let mut items = self.items.lock();
            items.pending += 1;
            items.revision += 1;
            if let Some(item) = item {
                items
                    .entry(item.track_id())
                    .or_insert_with(|| Arc::clone(item));
            }
        }
        Mutation(self)
    }

    pub(crate) fn current_item(&self) -> Option<Arc<AudioPlayerItem>> {
        let entry = self.queue.current()?;
        self.items.lock().get(&entry.id).cloned()
    }

    pub(crate) fn insert(
        &self,
        item: &Arc<AudioPlayerItem>,
        after: Option<&Arc<AudioPlayerItem>>,
    ) -> Result<(), FfiError> {
        let source = self.resources.source(item, self.queue.bus())?;
        let id = item.track_id();
        let after_id = after.map(|i| i.track_id());

        self.enqueue(item, || {
            self.queue
                .insert_with_id(id, source, after_id)
                .map(|_| ())
                .map_err(|e| FfiError::InvalidArgument {
                    reason: e.to_string(),
                })
        })
    }

    pub(crate) fn item_count(&self) -> u32 {
        let len = self.queue.len();
        u32::try_from(len).unwrap_or_else(|_| {
            tracing::error!(queue_len = len, "BUG: queue length exceeds u32::MAX");
            0
        })
    }

    pub(crate) fn items(&self) -> Vec<Arc<AudioPlayerItem>> {
        let tracks = self.queue.tracks();
        let items = self.items.lock();
        tracks
            .iter()
            .filter_map(|t| items.get(&t.id).cloned())
            .collect()
    }

    pub(crate) fn remove(&self, item: &AudioPlayerItem) -> Result<(), FfiError> {
        let _mutation = self.mutation(None);
        self.queue
            .remove(item.track_id())
            .map_err(|error| FfiError::InvalidArgument {
                reason: error.to_string(),
            })
    }

    pub(crate) fn remove_all_items(&self) {
        let _mutation = self.mutation(None);
        if let Err(error) = self.queue.clear() {
            tracing::warn!(%error, "the queue refused to clear and keeps its items");
        }
    }

    pub(crate) fn replace_item(
        &self,
        index: u32,
        item: &Arc<AudioPlayerItem>,
    ) -> Result<(), FfiError> {
        let source = self.resources.source(item, self.queue.bus())?;
        self.enqueue(item, || {
            self.queue
                .replace_at_with_id(index as usize, item.track_id(), source)
                .map_err(|error| FfiError::InvalidArgument {
                    reason: error.to_string(),
                })
        })
    }

    pub(crate) fn select(
        &self,
        item: &AudioPlayerItem,
        transition: crate::types::FfiTransition,
    ) -> Result<(), FfiError> {
        self.queue
            .select(item.track_id(), transition.try_into()?)
            .map_err(|e| match e {
                QueueError::NotReady(_) => FfiError::NotReady,
                other => FfiError::Internal {
                    description: other.to_string(),
                },
            })
    }
}
