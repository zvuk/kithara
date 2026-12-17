use kithara::{
    download::{Downloader, DownloaderConfig},
    host::HostOwned,
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken,
        sync::{Arc, Mutex},
        tokio::{runtime::Handle, sync::watch::Receiver, task::spawn_blocking_on},
    },
    play::{DeckMixerConfig, ResourcePrep, TrackSettings, WarpControls},
    queue::{QueueConfig, QueueSettings, TrackStatus},
    warp::{Pitch, WarpConfig},
};
use kithara_config::Configure;

use super::resource::ResourceFactory;
use crate::{
    EventBridge, Router,
    config::FfiPlayerConfig,
    item::AudioPlayerItem,
    native::{
        linked::PreparedQueue,
        pools::{FfiQueue, factory},
        session,
    },
    observer::{FfiKeyProcessor, ItemLoadCallback, PlayerObserver},
    pools::FfiQueueControl,
    registry::ItemRegistry,
    types::{FfiError, FfiKeyRule},
};

/// The Warp configuration every FFI player starts its tracks on: keylocked on
/// Apple and Android.
fn player_warp() -> WarpConfig {
    let keylock = cfg!(any(
        all(feature = "apple", target_vendor = "apple"),
        feature = "android"
    ));
    WarpConfig::builder()
        .maybe_controls(keylock.then_some(WarpControls::builder().pitch(Pitch::HELD).build()))
        .build()
}

/// Build the default `NetOptions`. The `dev` feature enables the
/// `insecure` flag for local test servers; release builds always
/// validate TLS.
pub(crate) fn default_net_options() -> NetOptions {
    const INSECURE: bool = cfg!(feature = "dev");
    NetOptions::builder().is_insecure(INSECURE).build()
}

/// Native engine behind the [`crate::player::AudioPlayer`] facade.
pub(crate) type Inner = NativeInner;

/// Native (Apple / Android) implementation of the FFI player. Owns the
/// queue lifecycle, item registry, event bridge, and resource factory. The
/// `AudioPlayer` facade delegates every public method here so the
/// `UniFFI` surface stays a thin shell over this engine.
pub(crate) struct NativeInner {
    /// Swift-owned items indexed by `TrackId`. Populated by `insert`,
    /// drained by `remove` / `remove_all_items`. Lets `items` return
    /// the same `AudioPlayerItem` instances that Swift handed in (preserves
    /// identity + active per-item observer wiring).
    pub(super) items: Arc<Mutex<ItemRegistry>>,
    /// Cancellation root for player-owned work; the shared store owns a
    /// separate scope.
    pub(super) shutdown: CancelToken,
    pub(super) queue: FfiQueueControl,
    /// The queue's seat in the process Host; taken only by `Drop`.
    pub(super) queue_owner: Option<HostOwned<PreparedQueue>>,
    pub(super) sync: Receiver<crate::types::FfiSyncSnapshot>,
    pub(super) event_bridge: Mutex<Option<EventBridge>>,
    pub(super) observer: Mutex<Option<Arc<dyn PlayerObserver>>>,
    /// Releases the shared store after queue handles and observers let it go.
    pub(super) resources: ResourceFactory,
}

impl NativeInner {
    pub(crate) fn new(config: FfiPlayerConfig) -> Result<Self, FfiError> {
        let FfiPlayerConfig {
            key_options,
            store,
            eq_band_count,
            auth_token,
            playing_rate: _,
            playback_order,
            action_at_item_end,
            crossfade_settings,
        } = config;
        let cancel = CancelToken::root();
        let pools = store.pools().clone();
        let queue_store = store.handle()?;
        let playback_order = playback_order.try_into()?;
        let action_at_item_end = action_at_item_end.try_into()?;
        let crossfade = crossfade_settings.try_into()?;
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        let queue_owner = session::insert_with(|worker, host| {
            let warp = player_warp();
            let track = TrackSettings::builder()
                .controls(warp.available_controls(warp.controls()).unwrap_or_default())
                .build();
            let prep = ResourcePrep::builder()
                .worker(worker)
                .warp(warp)
                .cancel(cancel.child())
                .block_on_underrun(host.is_offline())
                .build();
            let queue_config = QueueConfig::with_factory(factory(host.settings()))
                .mixer(
                    DeckMixerConfig::builder()
                        .eq_bands(eq_band_count as usize)
                        .build(),
                )
                .prep(prep)
                .track(track)
                .cancel(cancel.child())
                .runtime(crate::FFI_RUNTIME.clone())
                .store(queue_store)
                .playback_order(playback_order)
                .action_at_item_end(action_at_item_end)
                .settings(QueueSettings::builder().crossfade(crossfade).build())
                .build();
            PreparedQueue::new(FfiQueue::new(queue_config), Arc::clone(&items))
        })?;
        let queue = queue_owner.control().queue.clone();
        let sync = queue_owner.control().sync.clone();
        let net = default_net_options();
        let downloader = Downloader::new(
            DownloaderConfig::for_client(HttpClient::new(net, pools, cancel.child()))
                .runtime(crate::FFI_RUNTIME.clone())
                .build(),
        );
        let resources = ResourceFactory::new(store, downloader, key_options);
        let inner = Self {
            resources,
            queue_owner: Some(queue_owner),
            queue,
            sync,
            shutdown: cancel,
            observer: Mutex::default(),
            event_bridge: Mutex::default(),
            items,
        };
        inner.setup_network(auth_token);
        Ok(inner)
    }

    pub(crate) fn load_item(
        &self,
        item: Arc<AudioPlayerItem>,
        callback: Arc<dyn ItemLoadCallback>,
    ) {
        let queue_loading = self
            .queue
            .track(item.track_id())
            .is_some_and(|entry| matches!(entry.status, TrackStatus::Loading));
        self.resources
            .load_item(item, callback, &self.shutdown, queue_loading);
    }

    pub(crate) fn set_observer(&self, observer: Arc<dyn PlayerObserver>) {
        let rx = self.queue.subscribe();

        let bridge = EventBridge::spawn(
            rx,
            Router::new(Arc::clone(&observer), Arc::clone(&self.items))
                .with_queue(self.queue.clone()),
            self.queue.clone(),
            self.shutdown.child(),
        );
        bridge.observe_sync(self.sync.clone(), Arc::clone(&observer));

        let mut eb = self.event_bridge.lock();
        let mut obs = self.observer.lock();
        *eb = Some(bridge);
        *obs = Some(observer);
        drop(obs);
        drop(eb);
    }

    delegate::delegate! {
        to self.resources {
            pub(crate) fn setup_hls_aes(&self, processor: Arc<dyn FfiKeyProcessor>);
            pub(crate) fn setup_hls_aes_with_rule(&self, rule: FfiKeyRule);
            pub(crate) fn setup_network(&self, auth_token: String);
        }
    }
}

impl Drop for NativeInner {
    /// Leave the process Host, stop the event bridge, then fire the master
    /// cancel pulse. The facade owns `NativeInner` by value, so this runs
    /// exactly when the `AudioPlayer` is dropped. A drop inside a runtime
    /// context (an observer releasing the final player from its callback)
    /// hands that blocking teardown to the runtime's blocking pool instead of
    /// stalling the async task that delivered the event.
    fn drop(&mut self) {
        let drained = self.items.lock().drain_with_generations();
        for (item, generation) in drained {
            if let Some(generation) = generation {
                item.detach_from_queue(generation);
            }
        }
        let owner = self.queue_owner.take();
        let bridge = self.event_bridge.lock().take();
        let shutdown = self.shutdown.clone();
        let teardown = move || {
            if let Some(owner) = owner
                && let Err(error) = session::remove(&owner)
            {
                tracing::error!(?error, "failed to remove FFI Queue from the process Host");
            }
            drop(bridge);
            shutdown.cancel();
        };
        match Handle::try_current() {
            Ok(runtime) => drop(spawn_blocking_on(&runtime, teardown)),
            Err(_) => teardown(),
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn mobile_players_start_with_pitch_holding() {
        let mobile = cfg!(any(
            all(feature = "apple", target_vendor = "apple"),
            feature = "android"
        ));
        assert_eq!(player_warp().controls().pitch().keylock(), mobile);
    }
}
