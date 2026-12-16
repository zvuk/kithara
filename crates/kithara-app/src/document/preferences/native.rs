use std::{io::Write, path::PathBuf};

use kithara::platform::time::SystemTime;
use serde_yaml_ng::{Mapping, Value};

use super::{
    super::{Config, LoadError},
    ApplyClass,
};

mod consts {
    use super::ApplyClass;

    /// The admitted document keys and their application contract.
    pub(super) const KEYS: &[(&str, ApplyClass)] = &[("app.eq_bands", ApplyClass::Now)];
}

/// The user layer, validated against the same schema as the lower layers.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, vis = "pub(in crate::document)")]
pub(crate) struct Preferences {
    #[field(get)]
    path: PathBuf,
    base: Value,
    #[field(get)]
    patch: Value,
}

impl Preferences {
    pub(in crate::document) fn default_path() -> Option<PathBuf> {
        dirs_next::config_dir().map(|root| root.join("kithara/preferences.yaml"))
    }

    fn class(key: &str) -> Result<ApplyClass, LoadError> {
        consts::KEYS
            .iter()
            .find_map(|(admitted, class)| (*admitted == key).then_some(*class))
            .ok_or_else(|| LoadError::Schema {
                resource: "preferences".to_string(),
                detail: format!("preference key is not admitted: {key}"),
            })
    }

    fn filter(value: Value, prefix: &str, warnings: &mut Vec<String>) -> Value {
        let Value::Mapping(mapping) = value else {
            return value;
        };
        let mut admitted = Mapping::new();
        for (key, value) in mapping {
            let name = key.as_str().unwrap_or("<non-string key>");
            let path = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}.{name}")
            };
            if consts::KEYS.iter().any(|(key, _)| *key == path) {
                admitted.insert(key, value);
            } else if consts::KEYS
                .iter()
                .any(|(key, _)| key.starts_with(&format!("{path}.")))
            {
                admitted.insert(key, Self::filter(value, &path, warnings));
            } else {
                warnings.push(format!("ignoring unlisted preference: {path}"));
            }
        }
        Value::Mapping(admitted)
    }

    pub(in crate::document) fn read(
        path: PathBuf,
        base: Value,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<(Self, Vec<String>), LoadError> {
        let mut warnings: Vec<String> = Vec::new();
        let patch = match std::fs::read(&path) {
            Ok(bytes) => {
                let parsed = String::from_utf8(bytes)
                    .map_err(|error| error.to_string())
                    .and_then(|text| {
                        serde_yaml_ng::from_str::<Value>(&text).map_err(|error| error.to_string())
                    })
                    .and_then(|value| {
                        if value.is_mapping() {
                            Ok(Self::filter(value, "", &mut warnings))
                        } else {
                            Err("preferences root must be a mapping".to_string())
                        }
                    })
                    .and_then(|patch| {
                        Config::validate_preferences(&base, &patch, lookup)
                            .map_err(|error| error.to_string())?;
                        Ok(patch)
                    });
                match parsed {
                    Ok(patch) => patch,
                    Err(reason) => {
                        Config::validate_preferences(
                            &base,
                            &Value::Mapping(Mapping::new()),
                            lookup,
                        )?;
                        let timestamp = SystemTime::now()
                            .duration_since(SystemTime::UNIX_EPOCH)
                            .map_err(|error| LoadError::Schema {
                                resource: "preferences quarantine timestamp".to_string(),
                                detail: error.to_string(),
                            })?
                            .as_nanos();
                        let mut quarantine = path.as_os_str().to_os_string();
                        quarantine.push(format!(".corrupt-{timestamp}"));
                        match std::fs::rename(&path, &quarantine) {
                            Ok(()) => warnings.push(format!(
                                "quarantined broken preferences {}: {reason}",
                                path.display()
                            )),
                            Err(source) => {
                                tracing::warn!(
                                    path = %path.display(),
                                    error = %source,
                                    %reason,
                                    "could not quarantine broken preferences"
                                );
                                warnings.push(format!(
                                    "could not quarantine broken preferences {}: {source} ({reason})",
                                    path.display()
                                ));
                            }
                        }
                        Value::Mapping(Mapping::new())
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Value::Mapping(Mapping::new())
            }
            Err(source) => return Err(LoadError::Read { path, source }),
        };
        Ok((Self { path, base, patch }, warnings))
    }

    /// Sets one admitted key; validation failure leaves the patch and file intact.
    ///
    /// # Errors
    /// Returns the schema or filesystem error that prevented persistence.
    pub(crate) fn set(&mut self, key: &str, value: Value) -> Result<ApplyClass, LoadError> {
        self.edit(key, Some(value))
    }

    /// Removes one preference so the lower configuration layer applies again.
    ///
    /// # Errors
    /// Returns the schema or filesystem error that prevented persistence.
    pub(crate) fn clear(&mut self, key: &str) -> Result<ApplyClass, LoadError> {
        self.edit(key, None)
    }

    fn edit(&mut self, key: &str, value: Option<Value>) -> Result<ApplyClass, LoadError> {
        #[cfg(unix)]
        {
            self.persist_edit(key, value, std::fs::File::sync_all)
        }
        #[cfg(not(unix))]
        {
            self.persist_edit(key, value)
        }
    }

    fn persist_edit(
        &mut self,
        key: &str,
        value: Option<Value>,
        #[cfg(unix)] sync_dir: fn(&std::fs::File) -> std::io::Result<()>,
    ) -> Result<ApplyClass, LoadError> {
        let class = Self::class(key)?;
        let mut candidate = self.patch.clone();
        Self::edit_path(&mut candidate, key, value);
        Config::validate_preferences(&self.base, &candidate, &crate::baked::secret)?;
        let text = serde_yaml_ng::to_string(&candidate).map_err(|source| LoadError::Parse {
            path: self.path.clone(),
            source,
        })?;
        let parent = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let persist = || -> std::io::Result<_> {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            let directory = std::fs::File::open(parent)?;
            #[cfg(not(unix))]
            let directory = ();
            let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
            temporary.write_all(text.as_bytes())?;
            temporary.as_file().sync_all()?;
            temporary.persist(&self.path).map_err(|error| error.error)?;
            Ok(directory)
        };
        let directory = persist().map_err(|source| LoadError::Read {
            path: self.path.clone(),
            source,
        })?;
        self.patch = candidate;
        #[cfg(unix)]
        sync_dir(&directory).map_err(|source| LoadError::Durability {
            path: self.path.clone(),
            source,
        })?;
        #[cfg(not(unix))]
        let () = directory;
        Ok(class)
    }

    fn edit_path(tree: &mut Value, path: &str, value: Option<Value>) {
        let (head, tail) = path.split_once('.').unwrap_or((path, ""));
        if !tree.is_mapping() {
            *tree = Value::Mapping(Mapping::new());
        }
        let Value::Mapping(mapping) = tree else {
            return;
        };
        let key = Value::String(head.to_string());
        if tail.is_empty() {
            if let Some(value) = value {
                mapping.insert(key, value);
            } else {
                mapping.remove(&key);
            }
        } else {
            let child = mapping
                .entry(key.clone())
                .or_insert(Value::Mapping(Mapping::new()));
            Self::edit_path(child, tail, value);
            if child.as_mapping().is_some_and(Mapping::is_empty) {
                mapping.remove(&key);
            }
        }
    }
}

mod writer {
    use kithara::platform::tokio::{
        runtime::Handle,
        sync::{mpsc, oneshot},
        task,
    };
    use serde_yaml_ng::Value;

    use super::{ApplyClass, LoadError, Preferences};

    enum Edit {
        Set {
            key: String,
            value: Value,
            reply: oneshot::Sender<Result<ApplyClass, LoadError>>,
        },
        Clear {
            key: String,
            reply: oneshot::Sender<Result<ApplyClass, LoadError>>,
        },
        Flush(oneshot::Sender<()>),
    }

    /// Command endpoint to the sole owner of the writable preference patch.
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct PreferenceWriter {
        edits: mpsc::UnboundedSender<Edit>,
    }

    impl Preferences {
        pub(crate) fn writer(self, runtime: &Handle) -> PreferenceWriter {
            let (edits, mut received) = mpsc::unbounded_channel::<Edit>();
            let blocking = runtime.clone();
            drop(task::spawn_on(runtime, async move {
                let mut preferences = self;
                while let Some(edit) = received.recv().await {
                    let (key, value, reply) = match edit {
                        Edit::Set { key, value, reply } => (key, Some(value), reply),
                        Edit::Clear { key, reply } => (key, None, reply),
                        Edit::Flush(reply) => {
                            let _ = reply.send(());
                            continue;
                        }
                    };
                    let written = task::spawn_blocking_on(&blocking, move || {
                        let result = if let Some(value) = value {
                            preferences.set(&key, value)
                        } else {
                            preferences.clear(&key)
                        };
                        let _ = reply.send(result);
                        preferences
                    })
                    .await;
                    match written {
                        Ok(returned) => preferences = returned,
                        Err(error) => {
                            tracing::error!(%error, "preferences writer stopped");
                            break;
                        }
                    }
                }
            }));
            PreferenceWriter { edits }
        }
    }

    impl PreferenceWriter {
        pub(crate) async fn flush(&self) {
            let (reply, result) = oneshot::channel();
            if self.edits.send(Edit::Flush(reply)).is_ok() {
                let _ = result.await;
            }
        }

        /// Clears an admitted preference on the blocking runtime.
        ///
        /// # Errors
        /// Returns an error if the writer has stopped accepting commands.
        pub fn clear(
            &self,
            key: &str,
        ) -> Result<oneshot::Receiver<Result<ApplyClass, LoadError>>, LoadError> {
            let (reply, result) = oneshot::channel();
            self.edits
                .send(Edit::Clear {
                    key: key.to_string(),
                    reply,
                })
                .map_err(|_| LoadError::Schema {
                    resource: "preferences writer".to_string(),
                    detail: "writer is closed".to_string(),
                })?;
            Ok(result)
        }

        /// Queues a validated write and reports its persistence result.
        ///
        /// # Errors
        /// Returns an error if the writer has stopped accepting commands.
        pub fn set(
            &self,
            key: &str,
            value: Value,
        ) -> Result<oneshot::Receiver<Result<ApplyClass, LoadError>>, LoadError> {
            let (reply, result) = oneshot::channel();
            self.edits
                .send(Edit::Set {
                    key: key.to_string(),
                    value,
                    reply,
                })
                .map_err(|_| LoadError::Schema {
                    resource: "preferences writer".to_string(),
                    detail: "writer is closed".to_string(),
                })?;
            Ok(result)
        }
    }
}

pub use writer::PreferenceWriter;

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use serde_yaml_ng::Value;
    use tempfile::TempDir;

    #[cfg(unix)]
    use super::LoadError;
    use super::{ApplyClass, Config, Preferences};

    fn load(overlay: Option<&Path>, path: &Path) -> Config {
        Config::load_with_preferences(overlay, None, Some(path), &|_| {
            Some("test-value".to_string())
        })
        .expect("the lower document and filtered preferences load")
    }

    fn fixture() -> (TempDir, Config) {
        let dir = tempfile::tempdir().expect("temporary directory");
        let overlay = dir.path().join("operator.yaml");
        fs::write(&overlay, "app:\n  eq_bands: 3\n  log_directives: [debug]\n")
            .expect("operator overlay");
        let config = load(Some(&overlay), &dir.path().join("preferences.yaml"));
        (dir, config)
    }

    #[kithara::test(native)]
    fn preferences_win_and_unnamed_keys_keep_the_operator_value() {
        let (dir, _) = fixture();
        let path = dir.path().join("preferences.yaml");
        fs::write(&path, "app:\n  eq_bands: 4\n").expect("preferences");
        let config = load(Some(&dir.path().join("operator.yaml")), &path);
        assert_eq!(config.app().eq_bands, Some(4));
        assert_eq!(config.app().log_directives, Some(vec!["debug".to_string()]));
    }

    #[kithara::test(native)]
    fn a_valid_preference_can_replace_an_invalid_lower_value() {
        let (dir, _) = fixture();
        let overlay = dir.path().join("operator.yaml");
        fs::write(&overlay, "app:\n  eq_bands: -1\n").expect("overridden lower value");
        let path = dir.path().join("preferences.yaml");
        fs::write(&path, "app:\n  eq_bands: 4\n").expect("valid preference");
        assert_eq!(load(Some(&overlay), &path).app().eq_bands, Some(4));
        assert!(path.exists());
    }

    #[kithara::test(native, tokio)]
    async fn the_writer_serializes_edits_and_reports_schema_failure() {
        use kithara::platform::tokio::{runtime::Handle, task};

        let (dir, config) = task::spawn_sync(fixture).await.expect("fixture");
        let preferences = config.preferences().expect("preferences");
        let writer = preferences.writer(&Handle::current());
        let first = writer
            .set("app.eq_bands", Value::from(4))
            .expect("first command");
        let second = writer
            .set("app.eq_bands", Value::from(3))
            .expect("second command");
        let invalid = writer
            .set("app.eq_bands", Value::from(-1))
            .expect("invalid command queued");
        assert_eq!(
            first.await.expect("first reply").expect("first write"),
            ApplyClass::Now
        );
        assert_eq!(
            second.await.expect("second reply").expect("second write"),
            ApplyClass::Now
        );
        assert!(invalid.await.expect("validation reply").is_err());
        writer.flush().await;
        let path = dir.path().join("preferences.yaml");
        let read_path = path.clone();
        let overlay = dir.path().join("operator.yaml");
        let bands = task::spawn_sync(move || load(Some(&overlay), &read_path).app().eq_bands)
            .await
            .expect("read persisted value");
        assert_eq!(bands, Some(3));
        assert_eq!(
            writer
                .clear("app.eq_bands")
                .expect("clear command")
                .await
                .expect("clear reply")
                .expect("clear write"),
            ApplyClass::Now
        );
        writer.flush().await;
        let empty = task::spawn_sync(move || {
            let patch: Value =
                serde_yaml_ng::from_str(&fs::read_to_string(path).expect("file")).expect("YAML");
            patch.get("app").is_none()
        })
        .await
        .expect("read cleared file");
        assert!(empty);
    }

    #[kithara::test(native)]
    fn a_missing_file_is_an_empty_layer_and_creates_nothing() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("absent/preferences.yaml");
        let config = load(None, &path);
        let baked =
            Config::load_with_preferences(None, None, None, &|_| Some("test-value".to_string()))
                .expect("baked document");
        assert_eq!(config.dump(), baked.dump());
        assert!(!path.parent().expect("parent").exists());
        assert_eq!(config.preferences_path(), Some(path.as_path()));
    }

    #[kithara::test(native)]
    fn unlisted_keys_and_invalid_values_leave_the_file_and_patch_unchanged() {
        let (dir, config) = fixture();
        let path = dir.path().join("preferences.yaml");
        let mut preferences = config.preferences().expect("desktop preferences");
        assert_eq!(
            preferences
                .set("app.eq_bands", Value::from(4))
                .expect("valid count"),
            ApplyClass::Now
        );
        let before = fs::read(&path).expect("persisted file");
        let patch = preferences.patch().clone();
        for (key, value) in [
            ("sources", Value::Null),
            ("secrets", Value::Null),
            ("drm", Value::Null),
            ("playlist", Value::Null),
            ("assets.cache_identity", Value::Null),
            ("app.eq_bands", Value::from(-1)),
            ("app.eq_bands", Value::from(0)),
            ("app.eq_bands", Value::from(2)),
            ("app.eq_bands", Value::from(5)),
            ("app.eq_bands", Value::from(usize::MAX)),
        ] {
            assert!(preferences.set(key, value).is_err(), "{key}");
            assert_eq!(fs::read(&path).expect("previous file"), before);
            assert_eq!(preferences.patch(), &patch);
        }
        assert!(preferences.clear("sources").is_err());
        assert_eq!(fs::read(&path).expect("previous file"), before);
    }

    #[kithara::test(native)]
    fn clearing_removes_the_key_and_restores_the_lower_layer() {
        let (dir, config) = fixture();
        let path = dir.path().join("preferences.yaml");
        let mut preferences = config.preferences().expect("preferences");
        preferences
            .set("app.eq_bands", Value::from(4))
            .expect("write");
        preferences.clear("app.eq_bands").expect("clear");
        let patch: Value =
            serde_yaml_ng::from_str(&fs::read_to_string(&path).expect("file")).expect("YAML");
        assert!(patch.get("app").is_none());
        assert_eq!(
            load(Some(&dir.path().join("operator.yaml")), &path)
                .app()
                .eq_bands,
            Some(3)
        );
    }

    #[kithara::test(native)]
    fn broken_files_are_preserved_in_quarantine_and_lower_layers_start() {
        let max_bands = format!("app:\n  eq_bands: {}\n", usize::MAX);
        for contents in [
            "app: [",
            "[three, four]",
            "app:\n  eq_bands: -1\n",
            "app:\n  eq_bands: 0\n",
            "app:\n  eq_bands: 2\n",
            "app:\n  eq_bands: 5\n",
            max_bands.as_str(),
        ] {
            let (dir, _) = fixture();
            let path = dir.path().join("preferences.yaml");
            fs::write(&path, contents).expect("broken file");
            let config = load(Some(&dir.path().join("operator.yaml")), &path);
            assert_eq!(config.app().eq_bands, Some(3));
            assert_eq!(config.preference_warnings().len(), 1);
            let warning = &config.preference_warnings()[0];
            assert!(warning.contains("quarantined broken preferences"));
            assert!(warning.contains(&path.display().to_string()));
            assert!(!path.exists());
            let quarantined = fs::read_dir(dir.path())
                .expect("directory")
                .map(|entry| entry.expect("entry").path())
                .find(|path| {
                    path.file_name()
                        .expect("name")
                        .to_string_lossy()
                        .starts_with("preferences.yaml.corrupt-")
                })
                .expect("quarantine file");
            assert_eq!(
                fs::read_to_string(quarantined).expect("preserved file"),
                contents
            );
        }
    }

    #[kithara::test(native)]
    fn invalid_utf8_preferences_are_quarantined_and_lower_layers_start() {
        let (dir, _) = fixture();
        let path = dir.path().join("preferences.yaml");
        let broken = [0xff, 0xfe, 0xfd];
        fs::write(&path, broken).expect("invalid UTF-8 file");
        let config = load(Some(&dir.path().join("operator.yaml")), &path);
        assert_eq!(config.app().eq_bands, Some(3));
        assert_eq!(config.preference_warnings().len(), 1);
        let warning = &config.preference_warnings()[0];
        assert!(warning.contains("quarantined broken preferences"));
        assert!(warning.contains(&path.display().to_string()));
        assert!(!path.exists());
        let quarantined = fs::read_dir(dir.path())
            .expect("directory")
            .map(|entry| entry.expect("entry").path())
            .find(|path| {
                path.file_name()
                    .expect("name")
                    .to_string_lossy()
                    .starts_with("preferences.yaml.corrupt-")
            })
            .expect("quarantine file");
        assert_eq!(fs::read(quarantined).expect("preserved bytes"), broken);
    }

    #[cfg(unix)]
    #[kithara::test(native)]
    fn corrupt_preferences_in_a_read_only_directory_do_not_block_startup() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, _) = fixture();
        let overlay = dir.path().join("operator.yaml");
        let path = dir.path().join("preferences.yaml");
        fs::write(&path, "app: [").expect("broken file");
        let original = fs::metadata(dir.path())
            .expect("directory metadata")
            .permissions();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500))
            .expect("read-only directory");
        let result = Config::load_with_preferences(Some(&overlay), None, Some(&path), &|_| {
            Some("test-value".to_string())
        });
        fs::set_permissions(dir.path(), original).expect("restore directory permissions");
        let config = result.expect("startup continues with validated lower layers");
        assert_eq!(config.app().eq_bands, Some(3));
        assert_eq!(
            fs::read_to_string(&path).expect("original file preserved"),
            "app: ["
        );
        assert_eq!(config.preference_warnings().len(), 1);
        let warning = &config.preference_warnings()[0];
        assert!(
            warning.contains("could not quarantine broken preferences"),
            "CI must run this test as an unprivileged user: {warning}"
        );
        assert!(warning.contains(&path.display().to_string()));
    }

    #[kithara::test(native)]
    fn unlisted_sections_and_nested_keys_reach_no_configuration_consumer() {
        let (dir, config) = fixture();
        let path = dir.path().join("preferences.yaml");
        fs::write(&path, "sources:\n  injected: {token: private}\nsecrets: {key: private}\ndrm: {}\nplaylist: {tracks: [private]}\napp:\n  eq_bands: 4\n  log_directives: [private]\n").expect("hand-edited preferences");
        let loaded = load(Some(&dir.path().join("operator.yaml")), &path);
        assert_eq!(loaded.sources(), config.sources());
        assert_eq!(loaded.tracks(), config.tracks());
        assert_eq!(loaded.app().log_directives, config.app().log_directives);
        assert_eq!(loaded.app().eq_bands, Some(4));
        assert!(!loaded.dump().contains("private"));
        assert_eq!(loaded.preference_warnings().len(), 5);
        for key in [
            "sources",
            "secrets",
            "drm",
            "playlist",
            "app.log_directives",
        ] {
            assert!(
                loaded
                    .preference_warnings()
                    .iter()
                    .any(|warning| warning == &format!("ignoring unlisted preference: {key}"))
            );
        }
        assert!(
            !loaded
                .preference_warnings()
                .iter()
                .any(|warning| warning.contains("private"))
        );
        let mut preferences = loaded.preferences().expect("preferences");
        preferences
            .set("app.eq_bands", Value::from(3))
            .expect("write filtered patch");
        assert!(!fs::read_to_string(path).expect("file").contains("private"));
    }

    #[cfg(unix)]
    #[kithara::test(native)]
    fn a_read_only_directory_preserves_the_previous_file_and_returns_an_error() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, config) = fixture();
        let path = dir.path().join("preferences.yaml");
        let mut preferences = config.preferences().expect("preferences");
        preferences
            .set("app.eq_bands", Value::from(3))
            .expect("initial write");
        let before = fs::read(&path).expect("previous file");
        let before_patch = preferences.patch().clone();
        let original = fs::metadata(dir.path())
            .expect("directory metadata")
            .permissions();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500))
            .expect("read-only directory");
        let result = preferences.set("app.eq_bands", Value::from(4));
        fs::set_permissions(dir.path(), original).expect("restore directory permissions");
        assert!(
            matches!(result, Err(LoadError::Read { .. })),
            "CI must run this test as an unprivileged user: {result:?}"
        );
        assert_eq!(fs::read(path).expect("previous file"), before);
        assert_eq!(preferences.patch(), &before_patch);
    }

    #[cfg(unix)]
    #[kithara::test(native)]
    fn directory_sync_failure_after_commit_reports_durability_error() {
        let (dir, config) = fixture();
        let path = dir.path().join("preferences.yaml");
        let mut preferences = config.preferences().expect("preferences");
        preferences
            .set("app.eq_bands", Value::from(3))
            .expect("initial write");
        let result = preferences.persist_edit("app.eq_bands", Some(Value::from(4)), |_| {
            Err(std::io::Error::other("simulated directory sync failure"))
        });
        assert!(
            matches!(result, Err(LoadError::Durability { .. })),
            "expected post-commit durability error, got {result:?}"
        );
        assert_eq!(
            load(Some(&dir.path().join("operator.yaml")), &path)
                .app()
                .eq_bands,
            Some(4)
        );
        assert_eq!(preferences.patch()["app"]["eq_bands"], Value::from(4));
    }

    #[kithara::test(native)]
    fn the_default_path_is_beside_plugin_preferences() {
        assert_eq!(
            Preferences::default_path(),
            dirs_next::config_dir().map(|root| root.join("kithara/preferences.yaml"))
        );
    }
}
