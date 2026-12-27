#![forbid(unsafe_code)]

use std::path::PathBuf;

use kithara_bufpool::ByteBuffer;
use kithara_platform::sync::Mutex;
use rkyv::rancor::Error;

use super::{core::LruIndex, state::LruState};
use crate::{
    error::AssetsResult,
    index::{
        AvailabilityIndex,
        persistence::{
            IndexFile, hydrate_index_cell, read_archived, schema::LruIndexFile, write_record,
        },
        schema::ArchivedLruIndexFile,
    },
};

impl LruIndex {
    pub(crate) fn is_persisted(&self) -> bool {
        self.inner.is_persisted()
    }

    /// Restore missing roots without changing the order of known roots.
    pub(crate) fn reconcile(&self, availability: &AvailabilityIndex) {
        let mut state = self.inner.state.lock();
        let mut changed = false;
        for root in state.roots() {
            changed |= state.update_bytes(&root, availability.charged_bytes(&root));
        }
        for root in availability.roots() {
            if !state.contains_key(&root) {
                state.touch(&root, Some(availability.charged_bytes(&root)));
                changed = true;
            }
        }
        drop(state);
        if changed {
            self.inner.mark_dirty();
        }
    }

    pub(crate) fn roots(&self) -> Vec<String> {
        self.inner.state.lock().roots()
    }

    /// Construct a disk-backed index rooted at `path`.
    ///
    /// An existing file is read and hydrated synchronously. Otherwise the
    /// disk file is **not** materialised - it appears on the first
    /// [`LruIndex::touch`] or [`LruIndex::remove`].
    pub(crate) fn with_persist_at(path: PathBuf, mut buffer: ByteBuffer) -> Self {
        Self {
            inner: hydrate_index_cell(
                path,
                |file| Ok(Mutex::new(read_state(file, &mut buffer)?)),
                write_state,
            ),
        }
    }
}

fn read_state(file: &IndexFile, buf: &mut ByteBuffer) -> AssetsResult<LruState> {
    let Some(archived) = read_archived::<ArchivedLruIndexFile>(file, buf)? else {
        return Ok(LruState::default());
    };
    let index = rkyv::deserialize::<LruIndexFile, Error>(archived)
        .expect("BUG: LRU archived → owned deserialize");
    Ok(LruState::from(index))
}

fn write_state(state: &Mutex<LruState>, file: &IndexFile, durable: bool) -> AssetsResult<()> {
    let state = state.lock().clone();
    write_record(file, &LruIndexFile::from(&state), durable)
}
