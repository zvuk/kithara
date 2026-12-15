#![forbid(unsafe_code)]

use std::{collections::BTreeMap, path::PathBuf};

use kithara_bufpool::ByteBuffer;
use kithara_platform::sync::{Arc, Mutex};
use rkyv::rancor::Error as RkyvError;

use super::core::{
    OfflinePinIndex, OfflinePinKey, OfflinePinRecord, OfflinePinState, OfflineState,
};
use crate::{
    error::{AssetsError, AssetsResult},
    index::{
        persistence::{IndexCell, IndexFile, schema::OfflinePinsFile, write_record},
        schema::{ArchivedOfflinePinsFile, OfflinePinEntryFile, OfflinePinStateFile},
    },
    layout::ResourceKey,
};

impl OfflinePinIndex {
    /// Persist invalidation before removing a required payload. Publication
    /// and protected writes cannot race between that invalidation and deletion.
    pub(crate) fn with_resource_removal(
        &self,
        key: &ResourceKey,
        remove: impl FnOnce() -> AssetsResult<()>,
    ) -> AssetsResult<()> {
        let _guard = self.inner.publication_guard();
        self.commit_locked(|state| {
            let mut changed = false;
            for record in state.entries.values_mut() {
                if Some(record.asset_root.as_str()) == key.asset_root()
                    && key.rel_path().is_some_and(|path| {
                        record
                            .required_resources
                            .iter()
                            .any(|required| required == path)
                    })
                    && matches!(record.state, OfflinePinState::AvailableOffline { .. })
                {
                    record.state = OfflinePinState::Failed {
                        reason: "required offline resource removed".to_owned(),
                    };
                    changed = true;
                }
            }
            Ok(changed)
        })?;
        remove()
    }

    /// Hydrate `path` without replacing it. A missing file starts empty. An
    /// existing empty or corrupt file is kept byte-for-byte and remembered
    /// on the index.
    pub(crate) fn with_persist_at(path: PathBuf, mut buffer: ByteBuffer) -> Self {
        let file = IndexFile::new(path);
        let initial = load_state(&file, &mut buffer);
        let inner = IndexCell::new(Mutex::new(initial));
        inner.persist_to(file, write_state);
        Self {
            inner: Arc::new(inner),
        }
    }
}

fn load_state(file: &IndexFile, buf: &mut ByteBuffer) -> OfflineState {
    let existing = match file.read_existing_into(buf) {
        Ok(existing) => existing,
        Err(error) => return corrupt(&error.to_string()),
    };
    if !existing {
        return OfflineState::default();
    }
    if buf.is_empty() {
        return corrupt("offline pin manifest is empty");
    }
    let owned = {
        let archived = match rkyv::access::<ArchivedOfflinePinsFile, RkyvError>(buf) {
            Ok(archived) => archived,
            Err(error) => return corrupt(&error.to_string()),
        };
        let version = archived.version.to_native();
        if version != 1 {
            return corrupt(&format!(
                "unsupported offline pin manifest version {version}"
            ));
        }
        match rkyv::deserialize::<OfflinePinsFile, RkyvError>(archived) {
            Ok(file) => file,
            Err(error) => return corrupt(&error.to_string()),
        }
    };
    let mut entries = BTreeMap::new();
    for entry in owned.entries.into_values() {
        let record = record_from(entry);
        if let Err(error) = super::core::validate_record(&record) {
            return corrupt(&error.to_string());
        }
        entries.insert(record.key.clone(), record);
    }
    OfflineState {
        entries,
        corrupt: None,
    }
}

fn corrupt(reason: &str) -> OfflineState {
    tracing::error!(
        reason,
        "offline pin manifest is corrupt; leaving the file untouched"
    );
    OfflineState {
        entries: BTreeMap::new(),
        corrupt: Some(reason.to_string()),
    }
}

fn write_state(state: &Mutex<OfflineState>, file: &IndexFile, durable: bool) -> AssetsResult<()> {
    let record = {
        let state = state.lock();
        if let Some(reason) = &state.corrupt {
            return Err(AssetsError::CorruptOfflineManifest {
                reason: reason.clone(),
            });
        }
        OfflinePinsFile::from(&*state)
    };
    write_record(file, &record, durable)
}

fn record_from(entry: OfflinePinEntryFile) -> OfflinePinRecord {
    OfflinePinRecord {
        key: OfflinePinKey {
            source_identity: entry.source_identity,
            variant: entry.variant,
        },
        asset_root: entry.asset_root,
        state: match entry.state {
            OfflinePinStateFile::Downloading { bytes, total } => {
                OfflinePinState::Downloading { bytes, total }
            }
            OfflinePinStateFile::AvailableOffline { bytes } => {
                OfflinePinState::AvailableOffline { bytes }
            }
            OfflinePinStateFile::Failed { reason } => OfflinePinState::Failed { reason },
        },
        required_resources: entry.required_resources,
    }
}

fn map_key(key: &OfflinePinKey) -> String {
    let variant = key
        .variant
        .as_ref()
        .map_or("\u{2}", |variant| variant.as_str());
    format!(
        "{:08x}\u{1}{}\u{1}{variant}",
        key.source_identity.len(),
        key.source_identity
    )
}

impl From<&OfflineState> for OfflinePinsFile {
    fn from(state: &OfflineState) -> Self {
        let mut entries = BTreeMap::new();
        for record in state.entries.values() {
            entries.insert(map_key(&record.key), OfflinePinEntryFile::from(record));
        }
        Self {
            entries,
            version: 1,
        }
    }
}

impl From<&OfflinePinRecord> for OfflinePinEntryFile {
    fn from(record: &OfflinePinRecord) -> Self {
        Self {
            source_identity: record.key.source_identity.clone(),
            variant: record.key.variant.clone(),
            asset_root: record.asset_root.clone(),
            state: OfflinePinStateFile::from(&record.state),
            required_resources: record.required_resources.clone(),
        }
    }
}

impl From<&OfflinePinState> for OfflinePinStateFile {
    fn from(state: &OfflinePinState) -> Self {
        match state {
            OfflinePinState::Downloading { bytes, total } => Self::Downloading {
                bytes: *bytes,
                total: *total,
            },
            OfflinePinState::AvailableOffline { bytes } => Self::AvailableOffline { bytes: *bytes },
            OfflinePinState::Failed { reason } => Self::Failed {
                reason: reason.clone(),
            },
        }
    }
}
