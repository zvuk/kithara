use crate::types::{FfiItemEvent, FfiPlayerEvent};

/// Receives player-level state changes from Rust.
///
/// All calls happen on an arbitrary background thread.
/// Platform bindings must dispatch to the UI thread as needed.
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    uniffi::export(with_foreign)
)]
pub trait PlayerObserver: Send + Sync {
    fn on_event(&self, event: FfiPlayerEvent);
}

/// Receives item-level state changes from Rust.
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    uniffi::export(with_foreign)
)]
pub trait ItemObserver: Send + Sync {
    fn on_event(&self, event: FfiItemEvent);
}

/// Callback for seek completion.
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    uniffi::export(with_foreign)
)]
pub trait SeekCallback: Send + Sync {
    fn on_complete(&self, finished: bool);
}

/// Callback fired when [`crate::item::AudioPlayerItem::load`] resolves.
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    uniffi::export(with_foreign)
)]
pub trait ItemLoadCallback: Send + Sync {
    fn on_complete(&self, result: crate::types::FfiItemLoadResult);
}

/// Callback for processing (decrypting) HLS encryption keys.
///
/// Called for each key fetched from the server. `salt` holds the player's
/// [`SALT_HEADER`] value sent with outgoing requests. Implementations deriving
/// a per-session cipher from `salt` must rebuild it per call. Implementations
/// that hold a pre-built cipher (legacy behavior) can ignore the argument.
#[kithara::mock(api = FfiKeyProcessorMock)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    uniffi::export(with_foreign)
)]
pub trait FfiKeyProcessor: Send + Sync {
    fn process_key(&self, key: Vec<u8>, salt: String) -> Vec<u8>;
}

/// HTTP header name carrying the DRM salt. Mirrors the salt a configured
/// key rule writes into the player-wide header map and forwards into
/// [`FfiKeyProcessor::process_key`].
pub const SALT_HEADER: &str = "X-Encrypted-Key";

/// HTTP header name carrying the auth token - set from the player
/// configuration's `auth_token` and replaceable through
/// [`crate::player::AudioPlayer::setup_network`].
pub const AUTH_TOKEN_HEADER: &str = "X-Auth-Token";

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync + ?Sized>() {}

    #[kithara::test]
    fn observer_traits_are_send_sync() {
        assert_send_sync::<dyn PlayerObserver>();
        assert_send_sync::<dyn ItemObserver>();
        assert_send_sync::<dyn SeekCallback>();
    }
}
