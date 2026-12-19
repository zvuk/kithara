mod bound;
pub(crate) mod qr;
mod state;

#[cfg_attr(
    all(feature = "broadcast", not(target_arch = "wasm32")),
    path = "live.rs"
)]
#[cfg_attr(
    not(all(feature = "broadcast", not(target_arch = "wasm32"))),
    path = "off.rs"
)]
mod engine;

pub(crate) use bound::Broadcaster;
pub use state::BroadcastBindMode;
