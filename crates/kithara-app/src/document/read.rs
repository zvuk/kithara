use std::{
    fs, mem,
    path::{Path, PathBuf},
};

use kithara_app_document::merge;
use kithara_app_library::Secrets;
use serde_yaml_ng::Value;

use super::{
    env::expand,
    load::{Config, DisabledProvider, LoadError},
    preferences::Preferences,
    schema::Document,
};
use crate::baked::{BAKED_DOCUMENT, secret};

mod consts {
    /// Path the baked document is reported under in parse errors.
    pub(super) const BAKED_PATH: &str = "<baked app.yaml>";
}

impl Config {
    fn decode(
        source: &Value,
        lookup: &dyn Fn(&str) -> Option<String>,
        resource: &str,
    ) -> Result<(Document, Vec<DisabledProvider>), LoadError> {
        let mut expanded = source.clone();
        let mut providers =
            Self::providers_mut(&mut expanded).map_or_else(Default::default, mem::take);
        expand(&mut expanded, "", lookup).map_err(LoadError::Env)?;
        let disabled = Self::expand_providers(&mut providers, lookup);
        if let Some(slot) = Self::providers_mut(&mut expanded) {
            *slot = providers;
        }
        let document = serde_yaml_ng::from_value(expanded).map_err(|_| LoadError::Schema {
            resource: resource.to_string(),
            detail: schema_detail(source),
        })?;
        Ok((document, disabled))
    }

    /// Expands each DRM provider on its own. A provider is credentials for one
    /// key server, so one whose references resolve nowhere is left out rather
    /// than stopping a build that has none of them; every other reference in
    /// the document stays required.
    fn expand_providers(
        providers: &mut Vec<Value>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Vec<DisabledProvider> {
        let mut disabled: Vec<DisabledProvider> = Vec::new();
        let mut index = 0;
        providers.retain_mut(|provider| {
            let path = format!("drm.providers[{index}]");
            index += 1;
            match expand(provider, &path, lookup) {
                Ok(()) => true,
                Err(missing) => {
                    let name = provider
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&path);
                    disabled.push(DisabledProvider {
                        name: name.to_string(),
                        missing,
                    });
                    false
                }
            }
        });
        disabled
    }

    /// Read the configuration: the baked document, an overlay laid on top, then
    /// environment references expanded over the result.
    ///
    /// `explicit` is a path the operator named and must exist; `beside` is the
    /// conventional file next to the executable and may be absent.
    ///
    /// # Errors
    /// Returns [`LoadError`] when a named file is missing or unreadable, a
    /// document does not match the schema, or a reference resolves nowhere.
    pub fn load(explicit: Option<&Path>, beside: Option<&Path>) -> Result<Self, LoadError> {
        Self::load_with_preferences(
            explicit,
            beside,
            Preferences::default_path().as_deref(),
            &secret,
        )
    }

    /// Loads desktop preferences from an explicit path instead of the system path.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::load`].
    #[cfg(test)]
    pub(crate) fn load_at(
        explicit: Option<&Path>,
        beside: Option<&Path>,
        preferences: &Path,
    ) -> Result<Self, LoadError> {
        Self::load_with_preferences(explicit, beside, Some(preferences), &secret)
    }

    /// An explicit `null` for a named key blanks that key, but an empty file at the root is treated
    /// as one left to fill in later rather than an override that wipes the document.
    #[cfg(test)]
    pub(super) fn load_with(
        explicit: Option<&Path>,
        beside: Option<&Path>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, LoadError> {
        Self::load_with_preferences(explicit, beside, None, lookup)
    }

    pub(super) fn load_with_preferences(
        explicit: Option<&Path>,
        beside: Option<&Path>,
        preferences_path: Option<&Path>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, LoadError> {
        let mut source: Value =
            serde_yaml_ng::from_str(BAKED_DOCUMENT).map_err(|source| LoadError::Parse {
                source,
                path: PathBuf::from(consts::BAKED_PATH),
            })?;

        let overlay_path = Self::overlay_path(explicit, beside)?;
        if let Some(path) = overlay_path.as_deref() {
            match Self::read(path)? {
                Value::Null => {}
                Value::Mapping(mut over) => {
                    over.remove(Secrets::SECTION);
                    merge(&mut source, Value::Mapping(over));
                }
                _ => {
                    return Err(LoadError::Schema {
                        resource: path.display().to_string(),
                        detail: "the root of a configuration document must be a mapping"
                            .to_string(),
                    });
                }
            }
        }

        let resource = overlay_path.as_deref().map_or_else(
            || consts::BAKED_PATH.to_string(),
            |path| format!("{} merged with {}", consts::BAKED_PATH, path.display()),
        );
        let preferences_path = if cfg!(target_arch = "wasm32") {
            None
        } else {
            preferences_path
        };
        let (preferences, preference_warnings) = match preferences_path {
            Some(path) => {
                let (preferences, warnings) =
                    Preferences::read(path.to_path_buf(), source.clone(), lookup).map_err(
                        |error| match error {
                            LoadError::Schema { detail, .. } => LoadError::Schema {
                                detail,
                                resource: resource.clone(),
                            },
                            error => error,
                        },
                    )?;
                (Some(preferences), warnings)
            }
            None => (None, Vec::new()),
        };
        if let Some(preferences) = &preferences {
            merge(&mut source, preferences.patch().clone());
        }
        let (document, disabled_providers) = Self::decode(&source, lookup, &resource)?;
        let overlay = overlay_path.or_else(|| beside.map(Path::to_path_buf));
        Ok(Self {
            document,
            overlay,
            source,
            disabled_providers,
            preferences,
            preference_warnings,
        })
    }

    fn overlay_path(
        explicit: Option<&Path>,
        beside: Option<&Path>,
    ) -> Result<Option<PathBuf>, LoadError> {
        if let Some(path) = explicit {
            return if path.exists() {
                Ok(Some(path.to_path_buf()))
            } else {
                Err(LoadError::Missing(path.to_path_buf()))
            };
        }
        Ok(beside.filter(|path| path.exists()).map(Path::to_path_buf))
    }

    fn providers_mut(tree: &mut Value) -> Option<&mut Vec<Value>> {
        match tree.get_mut("drm")?.get_mut("providers")? {
            Value::Sequence(providers) => Some(providers),
            _ => None,
        }
    }

    fn read(path: &Path) -> Result<Value, LoadError> {
        let text = fs::read_to_string(path).map_err(|source| LoadError::Read {
            source,
            path: path.to_path_buf(),
        })?;
        serde_yaml_ng::from_str(&text).map_err(|source| LoadError::Parse {
            source,
            path: path.to_path_buf(),
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn validate_preferences(
        base: &Value,
        patch: &Value,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<(), LoadError> {
        let mut candidate = base.clone();
        merge(&mut candidate, patch.clone());
        Self::decode(&candidate, lookup, "preferences").map(|_| ())
    }
}

/// The message for a schema failure, taken from the pre-expansion tree: the
/// offending position still names its `$KITHARA_...` reference there, which is
/// both what the operator has to fix and safe to log. A failure the expanded
/// tree alone has is reported without the value that caused it.
///
/// This is an error-*reporting* rule, not a state-resolution fallback chain:
/// the loader's value path stays single and unchanged -- `document` above is
/// always built from `expanded`. This second, throwaway deserialization only
/// runs on the error path, to find a safe-to-log message.
fn schema_detail(source: &Value) -> String {
    serde_yaml_ng::from_value::<Document>(source.clone()).map_or_else(
        |error| error.to_string(),
        |_| "a resolved environment value does not match the schema".to_string(),
    )
}
