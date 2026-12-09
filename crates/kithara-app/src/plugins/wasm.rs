use std::path::PathBuf;

use kithara_app_library::RegisterError;

use crate::document::Config;

/// The browser build keeps no plugin settings.
pub(super) fn settings_root(_: &Config) -> Option<Result<PathBuf, RegisterError>> {
    None
}
