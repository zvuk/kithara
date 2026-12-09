use std::path::Path;

use super::Opened;

/// The D-Bus Secret Service; the configuration overlay plays no part.
pub(super) fn store(_: Option<&Path>) -> Opened {
    Ok(dbus_secret_service_keyring_store::Store::new()?)
}
