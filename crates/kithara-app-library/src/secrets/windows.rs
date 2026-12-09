use std::path::Path;

use super::Opened;

/// The Windows Credential Manager; the configuration overlay plays no part.
pub(super) fn store(_: Option<&Path>) -> Opened {
    Ok(windows_native_keyring_store::Store::new()?)
}
