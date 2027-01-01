mod app;
#[cfg(all(test, feature = "masonry"))]
mod capture;
mod deck;
#[cfg(not(target_arch = "wasm32"))]
mod desktop;
mod drop;
mod frontend;
mod library;
#[cfg(not(target_arch = "wasm32"))]
mod media;
mod menu;
pub(crate) mod message;
mod open_url;
mod overlay;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod quality_tests;
mod reads;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod reload_tests;
#[cfg(feature = "masonry")]
pub(crate) mod retained;
#[cfg(test)]
pub(crate) mod rig;
mod settings;
mod subscription;
#[cfg(test)]
mod test_fixture;
mod theme;
mod ui;
mod update;
mod view;
pub(crate) mod wake;
#[cfg(all(test, feature = "zvuk", not(target_arch = "wasm32")))]
mod zvuk_tests;

#[cfg(not(target_arch = "wasm32"))]
pub use desktop::{Host, LoopJob, LoopSpawner, run};
pub use frontend::FrontendError;
#[cfg(target_arch = "wasm32")]
pub(crate) use frontend::{Boot, immediate};
#[cfg(target_arch = "wasm32")]
pub(crate) use settings::{Settings, Writer};
