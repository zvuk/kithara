#[cfg(all(
    feature = "all",
    not(target_arch = "wasm32"),
    not(target_os = "android"),
    not(target_os = "ios")
))]
mod app;
#[cfg(not(target_arch = "wasm32"))]
mod disk_queue;
pub mod host;
#[cfg(feature = "link")]
pub mod linked;
mod loader;
#[cfg(all(feature = "all", not(target_arch = "wasm32")))]
mod mix_tap;
mod owner;
pub mod player;
#[cfg(feature = "link")]
mod publication_owner;
mod render_clock;
#[cfg(not(target_arch = "wasm32"))]
mod ticker;
mod window;
mod worker;

#[cfg(all(
    feature = "all",
    not(target_arch = "wasm32"),
    not(target_os = "android"),
    not(target_os = "ios")
))]
pub use app::{
    AppQueueFixture, LazyAppQueueFixture, app_drm, app_queue, app_track_source, live_app_queue,
    prod_document,
};
#[cfg(not(target_arch = "wasm32"))]
pub use disk_queue::{DiskQueue, RenderPacing, open_paced_queue};
#[cfg(not(target_arch = "wasm32"))]
pub use host::OfflineHostRender;
pub use host::{
    OfflineHostHarness, OfflineQueue, OfflineResident, RENDER_PACE, TapProbe,
    assert_playhead_tracks_renderer, audio_clock_pace, fx_slot, fx_slot_with_params,
};
pub use loader::{LOCAL_LOAD_DEADLINE, append_source_loaded};
#[cfg(not(target_arch = "wasm32"))]
pub use loader::{append_loaded, asset_source};
#[cfg(all(feature = "all", not(target_arch = "wasm32")))]
pub use mix_tap::{
    ROOMY_CAPACITY, load_source, play_resource, play_source, playing_harness, render_blocks,
};
#[cfg(not(target_arch = "wasm32"))]
pub use player::OfflinePlayerRender;
pub use player::{
    NotificationKind, OfflinePlayer, OfflinePlayerOptions, offline_queue_fixture,
    offline_queue_fixture_with_options, resource_from_reader, resource_from_reader_with_src,
};
#[cfg(feature = "link")]
pub use publication_owner::{AdmittedTempo, PublicationLog, PublicationOwner};
#[cfg(not(target_arch = "wasm32"))]
pub use ticker::QueueTicker;
pub use window::{TimedPlayerEvent, WindowStats};
pub use worker::OfflineWorker;

#[cfg(all(
    feature = "all",
    not(any(target_arch = "wasm32", target_os = "android"))
))]
pub mod effect_reference;
