use std::path::Path;

use super::Opened;

/// The macOS keychain; the configuration overlay plays no part.
pub(super) fn store(_: Option<&Path>) -> Opened {
    Ok(apple_native_keyring_store::keychain::Store::new()?)
}
