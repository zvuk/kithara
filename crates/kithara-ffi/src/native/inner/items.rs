use std::collections::HashSet;

use kithara::{events::ScopeLabel, platform::sync::Arc, queue::QueueError};

use super::NativeInner;
use crate::{item::AudioPlayerItem, pools::FfiTrackSource, types::FfiError};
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
        let retired = {
            let mut items = self.0.items.lock();
            if items.pending != 0 || items.revision != revision {
                return;
            }
            items.take_retired(&live)
        };
        for (item, generation) in &retired {
            if let Some(generation) = *generation {
                item.detach_from_queue(generation);
            }
        }
        drop(retired);
    }
}

impl NativeInner {
    pub(crate) fn append(&self, item: &Arc<AudioPlayerItem>) -> Result<(), FfiError> {
        let id = item.track_id();
        self.enqueue(item, |source| {
            self.queue
                .append_with_id(id, source)
                .map(|_| ())
                .map_err(|error| FfiError::Internal {
                    description: error.to_string(),
                })
        })
    }

    pub(crate) fn current_item(&self) -> Option<Arc<AudioPlayerItem>> {
        let entry = self.queue.current()?;
        self.items.lock().get(&entry.id).cloned()
    }

    /// Registers `item` before `add` puts it into the queue: a load that
    /// fails at once reports its status while `add` is still returning, and
    /// the event bridge drops a status for an item it cannot find.
    fn enqueue(
        &self,
        item: &Arc<AudioPlayerItem>,
        add: impl FnOnce(FfiTrackSource) -> Result<(), FfiError>,
    ) -> Result<(), FfiError> {
        let bus = self.queue.bus().scoped_labeled(ScopeLabel {
            track: Some(item.track_id()),
            ..ScopeLabel::default()
        });
        let source = self.resources.source(item, &bus)?;
        let initial_load = self.queue.is_empty();
        let _mutation = self.mutation(Some(item));
        let generation = item.admit_bridge(bus, initial_load, || add(source))?;
        self.items
            .lock()
            .record_generation(item.track_id(), generation);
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

    pub(crate) fn insert(
        &self,
        item: &Arc<AudioPlayerItem>,
        after: Option<&Arc<AudioPlayerItem>>,
    ) -> Result<(), FfiError> {
        let id = item.track_id();
        let after_id = after.map(|i| i.track_id());

        self.enqueue(item, |source| {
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
        self.enqueue(item, |source| {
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

#[cfg(test)]
mod tests {
    use ::kithara::platform::{sync::Mutex, time::Duration};
    use kithara_audio::AudioEvent;
    use kithara_test_utils::{kithara, wait_until_blocking};

    use super::*;
    use crate::{
        config::FfiPlayerConfig,
        core::event_set::ItemBusEvent,
        observer::ItemObserver,
        types::{FfiItemConfig, FfiItemEvent},
    };

    #[derive(Default)]
    struct Durations(Mutex<Vec<f64>>);

    impl ItemObserver for Durations {
        fn on_event(&self, event: FfiItemEvent) {
            if let FfiItemEvent::DurationChanged { seconds } = event {
                self.0.lock().push(seconds);
            }
        }
    }

    #[kithara::test]
    #[case::append(0)]
    #[case::insert(1)]
    #[case::replace(2)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(2))]
    fn refused_duplicate_keeps_accepted_resource_events(#[case] operation: u8) {
        crate::mock::offline();
        let inner = NativeInner::new(FfiPlayerConfig::for_test()).expect("player");
        let file = kithara_test_fixtures::assets::fixed_constant_wav_cd_half_4096()
            .path()
            .expect("WAV fixture");
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(&file.to_string_lossy()));
        let observed = Arc::new(Durations::default());
        item.add_observer(Arc::clone(&observed) as Arc<dyn ItemObserver>);
        inner.append(&item).expect("accepted item");
        let accepted = item
            .event_bridge
            .lock()
            .bus
            .clone()
            .expect("accepted resource bus");
        let publish = |seconds: u64| {
            accepted.publish(ItemBusEvent::Audio(AudioEvent::PlaybackProgress {
                position_ms: 0,
                total_ms: Some(seconds * 1000),
                buffered_ms: None,
            }));
        };
        publish(17);
        hang_park!(|budget| {
            wait_until_blocking(budget, "accepted resource event", || {
                observed.0.lock().contains(&17.0)
            })
            .expect("the accepted bridge delivers events");
        });
        let refused = match operation {
            0 => inner.append(&item),
            1 => inner.insert(&item, None),
            2 => inner.replace_item(0, &item),
            _ => unreachable!("declared cases"),
        };
        assert!(refused.is_err());
        assert!(Arc::ptr_eq(&inner.items()[0], &item));
        publish(43);
        hang_park!(|budget| {
            wait_until_blocking(budget, "resource event after refusal", || {
                observed.0.lock().contains(&43.0)
            })
            .expect("refusal preserves the accepted event wiring");
        });
        hang_reset!();
    }

    #[kithara::test]
    fn refused_insert_does_not_cancel_detached_load_waiter() {
        struct CaptureWaiter(Arc<Mutex<Option<crate::types::FfiItemLoadResult>>>);

        impl crate::observer::ItemLoadCallback for CaptureWaiter {
            fn on_complete(&self, result: crate::types::FfiItemLoadResult) {
                *self.0.lock() = Some(result);
            }
        }

        crate::mock::offline();
        let inner = NativeInner::new(FfiPlayerConfig::for_test()).expect("player");
        let detached =
            AudioPlayerItem::new(FfiItemConfig::for_test("https://example.test/detached.wav"));
        let missing_after =
            AudioPlayerItem::new(FfiItemConfig::for_test("https://example.test/missing.wav"));
        let completion = Arc::new(Mutex::new(None));
        let callback = Arc::new(CaptureWaiter(Arc::clone(&completion)));
        detached.state.lock().push_waiter(callback);

        let refused = inner.insert(&detached, Some(&missing_after));
        assert!(refused.is_err());
        assert!(!*detached.inserted.lock());
        assert!(completion.lock().is_none());
        assert_eq!(detached.state.lock().take_load_waiters().len(), 1);
    }
}
