use std::path::PathBuf;

use kithara_app_library::{Cause, RegisterError};

use super::FACTORIES;
use crate::document::Config;

/// Where the plugins `document` configures keep their settings; `None` when it
/// configures none.
pub(super) fn settings_root(document: &Config) -> Option<Result<PathBuf, RegisterError>> {
    let factory = FACTORIES.iter().find(|factory| {
        document
            .sources()
            .get(factory.id)
            .is_some_and(|section| !section.is_null())
    })?;
    Some(
        dirs_next::config_dir()
            .map(|config| config.join("kithara"))
            .ok_or_else(|| RegisterError::new(factory.id, Cause::SettingsUnavailable)),
    )
}
