mod adapted;
pub use adapted::AdaptedElastic;

#[cfg(all(feature = "stretch-bungee", not(target_arch = "wasm32")))]
mod bungee;
#[cfg(all(feature = "stretch-signalsmith", not(target_arch = "wasm32")))]
mod signalsmith;

#[cfg(all(feature = "stretch-bungee", not(target_arch = "wasm32")))]
pub use bungee::BungeeElastic;
#[cfg(all(feature = "stretch-signalsmith", not(target_arch = "wasm32")))]
pub use signalsmith::SignalsmithElastic;

#[cfg(feature = "stretch-identity")]
mod identity;
#[cfg(feature = "stretch-identity")]
pub use identity::IdentityElastic;
