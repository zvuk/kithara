#![forbid(unsafe_code)]

use std::{error::Error as StdError, fmt, task::Waker};

use dashmap::mapref::entry::{Entry, OccupiedEntry};
use kithara_bufpool::HasPool;
use kithara_platform::sync::{Arc, MutexGuard};
use kithara_storage::StorageResult;

use super::{PendingResource, SessionPhase, WriterIdentity, state::DemandState};
use crate::{
    error::{AssetsError, AssetsResult},
    layout::ResourceKey,
    resource::{ReadSide, WriteSide},
    store::AssetWriter,
};

/// Result of an epoch-scoped writer operation.
#[derive(Debug)]
#[doc(hidden)]
#[must_use]
#[non_exhaustive]
pub enum WriterOutcome<T> {
    /// The epoch was current and the operation ran.
    Current(T),
    /// The session has moved to another writer or generation.
    Stale,
}

impl<T> WriterOutcome<T> {
    /// Return the operation result only while its writer epoch was current.
    #[must_use]
    pub fn current(self) -> Option<T> {
        self.into()
    }
}

impl<T> From<WriterOutcome<T>> for Option<T> {
    fn from(outcome: WriterOutcome<T>) -> Self {
        match outcome {
            WriterOutcome::Current(value) => Some(value),
            WriterOutcome::Stale => None,
        }
    }
}

type CurrentGuard<'a, S> = (
    OccupiedEntry<'a, ResourceKey, Arc<PendingResource<S>>>,
    MutexGuard<'a, DemandState<S>>,
);

/// Cloneable capability used by one writer epoch's callbacks.
#[doc(hidden)]
#[derive_where::derive_where(Clone)]
pub struct WriterEpoch<S> {
    identity: Arc<WriterIdentity<S>>,
}

impl<S> WriterEpoch<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) const fn new(identity: Arc<WriterIdentity<S>>) -> Self {
        Self { identity }
    }

    /// Commit the canonical writer when this epoch is current.
    ///
    /// # Panics
    ///
    /// Panics if the active session has lost its canonical writer. That state
    /// violates the pending-resource acquisition ownership invariant.
    pub fn commit(&self, final_len: Option<u64>) -> WriterOutcome<AssetsResult<()>> {
        let session = &self.identity.session;
        let Some((occupied, mut state)) = self.current_guard() else {
            return WriterOutcome::Stale;
        };
        state.phase = SessionPhase::Finishing;
        state.writer_claim = None;
        let Some(writer) = state.writer.take() else {
            panic!("BUG: active pending resource lost its writer");
        };
        drop(state);

        let committed = self
            .commit_writer(occupied, writer, final_len)
            .map(|wakers| {
                session.slot.writer_cancel.cancel();
                wake(wakers);
            });
        WriterOutcome::Current(committed.map_err(AssetsError::from))
    }

    fn commit_writer(
        &self,
        occupied: OccupiedEntry<'_, ResourceKey, Arc<PendingResource<S>>>,
        writer: AssetWriter<S>,
        final_len: Option<u64>,
    ) -> StorageResult<Vec<Waker>> {
        let session = &self.identity.session;
        match writer.commit(final_len) {
            Ok(reader) => {
                let (old_reader, wakers) = {
                    let mut state = session.slot.state.lock();
                    let old_reader = state.reader.replace(reader);
                    state.phase = SessionPhase::Committed;
                    (old_reader, state.terminal_wakers())
                };
                drop(old_reader);
                occupied.remove();
                Ok(wakers)
            }
            Err(error) => {
                let primary = error;
                let (old_reader, wakers) = {
                    let mut state = session.slot.state.lock();
                    (state.reader.take(), state.terminal_wakers())
                };
                drop(old_reader);
                match (session.slot.remove)(&session.key) {
                    Ok(()) => {
                        occupied.remove();
                    }
                    Err(source) => {
                        let cleanup = session.slot.record_cleanup_failure(&session.key, source);
                        drop(occupied);
                        tracing::warn!(
                            error = %cleanup,
                            primary = %primary,
                            key = ?session.key,
                            "pending resource cleanup failed after commit error"
                        );
                    }
                }
                session.slot.writer_cancel.cancel();
                wake(wakers);
                Err(primary)
            }
        }
    }

    fn current_entry(&self) -> bool {
        let session = &self.identity.session;
        session
            .inner
            .slots
            .get(&session.key)
            .is_some_and(|slot| Arc::ptr_eq(slot.value(), &session.slot))
    }

    fn current_guard(&self) -> Option<CurrentGuard<'_, S>> {
        let session = &self.identity.session;
        let Entry::Occupied(occupied) = session.inner.slots.entry(session.key.clone()) else {
            return None;
        };
        if !Arc::ptr_eq(occupied.get(), &session.slot) {
            return None;
        }
        let state = session.slot.state.lock();
        if !state.is_current_writer(&self.identity.claim) {
            return None;
        }
        Some((occupied, state))
    }

    /// Announce the immutable reader-visible extent while this epoch is current.
    /// Returns false if an earlier announcement for this resource disagrees.
    pub fn declare_len(&self, len: u64) -> WriterOutcome<bool> {
        if !self.current_entry() {
            return WriterOutcome::Stale;
        }
        let slot = &self.identity.session.slot;
        let state = slot.state.lock();
        if !state.is_current_writer(&self.identity.claim) {
            return WriterOutcome::Stale;
        }
        let accepted = *slot.declared_len.get_or_init(|| len) == len;
        drop(state);
        WriterOutcome::Current(accepted)
    }

    /// Fail and remove the canonical writer when this epoch is current.
    pub fn fail(&self, reason: String) -> WriterOutcome<AssetsResult<()>> {
        self.fail_with_cause(reason, None)
    }

    /// Fail and remove the canonical writer when this epoch is current.
    /// Records the typed failure cause so shared leases classify it. Only the
    /// current writer records: stale handoff epochs cannot overwrite the real
    /// cause.
    pub fn fail_with_cause(
        &self,
        reason: String,
        cause: Option<Arc<dyn StdError + Send + Sync>>,
    ) -> WriterOutcome<AssetsResult<()>> {
        self.retire(reason, cause)
    }

    /// Whether this epoch still owns the active writer role.
    #[must_use]
    pub fn is_current(&self) -> bool {
        if !self.current_entry() {
            return false;
        }
        let state = self.identity.session.slot.state.lock();
        state.is_current_writer(&self.identity.claim)
    }

    /// Require explicit completion of a full write across writer handoffs.
    /// Coverage alone cannot commit this session after this call.
    pub fn require_full_write(&self) -> WriterOutcome<()> {
        let Some((_occupied, mut state)) = self.current_guard() else {
            return WriterOutcome::Stale;
        };
        state.requires_full_write = true;
        WriterOutcome::Current(())
    }

    /// Whether this session needs a full write and explicit commit.
    #[must_use]
    pub fn requires_full_write(&self) -> bool {
        self.identity.session.slot.state.lock().requires_full_write
    }

    /// Keep the prefix `[0, written_offset)` for the successor unless the
    /// session requires a full write. A full write must start with no coverage.
    ///
    /// The session keeps its writer until a consumer attaches, keeping the
    /// prefix in storage and availability. A store keeps one such session at a
    /// time: leaving another discards the unclaimed prefix. The prefix stays
    /// locked until release so the successor's first write is never truncated.
    pub fn leave(&self, written_offset: u64) -> WriterOutcome<()> {
        let session = &self.identity.session;
        let slot = &session.slot;
        if !self.is_current() || slot.writer_cancel.is_cancelled() {
            return WriterOutcome::Stale;
        }
        session.inner.discard_retained(&session.key);
        let Some((occupied, mut state)) = self.current_guard() else {
            return WriterOutcome::Stale;
        };
        state.retained = true;
        state.release_writer();
        let wakers = state.peer_wakers();
        if !state.requires_full_write {
            session
                .inner
                .availability
                .retain_prefix(&session.key, written_offset);
        }
        drop(state);
        drop(occupied);

        wake(wakers);
        WriterOutcome::Current(())
    }

    /// Relinquish writer ownership without abandoning the shared writer.
    pub fn relinquish(&self) -> WriterOutcome<()> {
        let Some((occupied, mut state)) = self.current_guard() else {
            return WriterOutcome::Stale;
        };
        state.release_writer();
        let wakers = state.peer_wakers();
        drop(state);
        drop(occupied);
        wake(wakers);
        WriterOutcome::Current(())
    }

    fn retire(
        &self,
        reason: String,
        cause: Option<Arc<dyn StdError + Send + Sync>>,
    ) -> WriterOutcome<AssetsResult<()>> {
        let session = &self.identity.session;
        let Some((occupied, mut state)) = self.current_guard() else {
            return WriterOutcome::Stale;
        };
        state.phase = SessionPhase::Finishing;
        state.writer_claim = None;
        if let Some(cause) = cause {
            let _ = session.slot.failure_cause.set(cause);
        }
        let Some(writer) = state.writer.take() else {
            panic!("BUG: active pending resource lost its writer");
        };
        let reader = state.reader.take();
        let wakers = state.terminal_wakers();
        drop(state);

        writer.fail(reason);
        drop(reader);
        let cleanup = match (session.slot.remove)(&session.key) {
            Ok(()) => {
                occupied.remove();
                Ok(())
            }
            Err(source) => {
                let error = session.slot.record_cleanup_failure(&session.key, source);
                drop(occupied);
                Err(error)
            }
        };
        session.slot.writer_cancel.cancel();
        wake(wakers);
        WriterOutcome::Current(cleanup)
    }

    /// Write through the current epoch and commit complete extents before notifying readers.
    ///
    /// `final_len` is the validated resource extent. For `None` or after
    /// [`Self::require_full_write`], the producer must commit explicitly.
    /// Otherwise, full coverage commits without cancelling the producer.
    ///
    /// # Panics
    /// Panics if an active session loses its canonical writer.
    pub fn write_at(
        &self,
        offset: u64,
        data: &[u8],
        final_len: Option<u64>,
    ) -> WriterOutcome<StorageResult<()>> {
        let Some((occupied, mut state)) = self.current_guard() else {
            return WriterOutcome::Stale;
        };
        let Some(writer) = state.writer.as_ref() else {
            return WriterOutcome::Stale;
        };
        let result = writer.write_at(offset, data);
        if result.is_ok()
            && !state.requires_full_write
            && final_len.is_some_and(|len| {
                state
                    .reader
                    .as_ref()
                    .is_some_and(|reader| reader.contains_range(0..len))
            })
        {
            state.phase = SessionPhase::Finishing;
            state.writer_claim = None;
            let Some(writer) = state.writer.take() else {
                panic!("BUG: active pending resource lost its writer");
            };
            drop(state);
            return WriterOutcome::Current(
                self.commit_writer(occupied, writer, final_len).map(wake),
            );
        }
        let wakers = result
            .as_ref()
            .ok()
            .map_or_else(Default::default, |()| state.reader_wakers());
        drop(state);
        drop(occupied);
        wake(wakers);
        WriterOutcome::Current(result)
    }
}

fn wake(wakers: Vec<Waker>) {
    for waker in wakers {
        waker.wake();
    }
}

impl<S> fmt::Debug for WriterEpoch<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriterEpoch")
            .field("key", &self.identity.session.key)
            .finish_non_exhaustive()
    }
}
