mod facade;
#[cfg(not(target_arch = "wasm32"))]
mod render;

pub use facade::{
    NotificationKind, OfflinePlayer, OfflinePlayerOptions, offline_queue_fixture,
    offline_queue_fixture_with_options, resource_from_reader, resource_from_reader_with_src,
};
#[cfg(not(target_arch = "wasm32"))]
pub use render::OfflinePlayerRender;
