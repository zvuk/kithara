//! Resumable offline downloads over the shared asset store and downloader.
//!
//! [`OfflinePinEntry`] is [`OfflinePinRecord`]: the assets manifest row, not a
//! second pin map. [`OfflineDownloadManager::pin`] writes that row and spawns
//! the worker before it returns, so the next command on the calling thread sees
//! the pin. Workers publish only while their generation still owns the key.

use std::{collections::HashMap, future::Future};

use futures::channel::oneshot;
use kithara_assets::{AssetStore, OfflinePinKey, OfflinePinRecord, OfflinePinState};
use kithara_bufpool::HasPool;
use kithara_download::Downloader;
use kithara_events::EventBus;
use kithara_platform::{
    CancelToken,
    maybe_send::MaybeSend,
    sync::{Arc, Mutex},
    tokio::{runtime::Handle, task},
};
use url::Url;

use super::fetch::{self, Identity, Launch, WriterSlot};
use crate::PlayError;

/// Source to admit into the offline manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfflinePinRequest {
    /// Remote media URL. Transport query tokens are not part of the pin identity.
    pub source: Url,
    /// Quality label stored on the pin key. It does not change the asset root,
    /// so playback of the same canonical URL still finds the bytes.
    pub variant: Option<String>,
}

/// Observable offline state for one pin key.
///
/// `Downloading` byte counts are the manifest's reserved or committed totals.
/// `AvailableOffline` does not repeat the byte count; that stays on the record.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OfflineDownloadStatus {
    /// No durable row exists for this key.
    NotPinned,
    /// Bytes reserved or committed, with the full size when it is known.
    Downloading {
        /// Committed or reserved payload bytes.
        bytes: u64,
        /// Full payload size once the transfer knows it.
        total: Option<u64>,
    },
    /// Every required resource is committed in the shared store.
    AvailableOffline,
    /// The transfer stopped with a reason and left committed bytes in place.
    Failed {
        /// Why the transfer stopped.
        reason: String,
    },
}

/// Manifest row returned by [`OfflineDownloadManager::list`].
pub type OfflinePinEntry = OfflinePinRecord;

type DownloadTask = oneshot::Receiver<Result<(), PlayError>>;

struct Slot<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    generation: u64,
    cancel: CancelToken,
    task: Option<DownloadTask>,
    writer: WriterSlot<S>,
}

struct Jobs<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    next_generation: u64,
    slots: HashMap<OfflinePinKey, Slot<S>>,
}

pub(super) struct Inner<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) store: AssetStore<S>,
    pub(super) downloader: Downloader,
    pub(super) event_bus: EventBus,
    cancel: CancelToken,
    jobs: Mutex<Jobs<S>>,
}

/// Shared offline download owner.
///
/// Clone is cheap. Clones share the job table and the generation counter, which
/// is what an app moves into `task::spawn`.
#[derive_where::derive_where(Clone)]
pub struct OfflineDownloadManager<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    inner: Arc<Inner<S>>,
}

impl<S> OfflineDownloadManager<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Admit downloads against the process-wide store and downloader.
    ///
    /// `cancel` is the parent of every download. `pin` spawns work on the
    /// runtime that is current when it is called — the runtime installed on
    /// `downloader`.
    #[must_use]
    pub fn new(
        store: AssetStore<S>,
        downloader: Downloader,
        event_bus: EventBus,
        cancel: &CancelToken,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                downloader,
                event_bus,
                cancel: cancel.child(),
                jobs: Mutex::new(Jobs {
                    next_generation: 1,
                    slots: HashMap::new(),
                }),
            }),
        }
    }

    /// Write the durable row and spawn the worker.
    ///
    /// The insert finishes before this returns, so the next command on the
    /// calling thread observes the pin. The download itself runs in the
    /// background. `pin` is synchronous because admission does not wait on the
    /// network; awaiting it would let another task unpin the key before the
    /// row existed and then lose that unpin to a late insert.
    ///
    /// # Errors
    ///
    /// Returns [`PlayError::Offline`] when the parent is cancelled, this thread
    /// has no runtime, the URL has no layout root, or the store refuses the row.
    pub fn pin(&self, request: OfflinePinRequest) -> Result<OfflinePinKey, PlayError> {
        self.inner.admit(request)
    }

    /// Cancel the worker, drop its generation, and remove the durable row.
    ///
    /// The row is removed before this waits for the worker. A late progress
    /// update no longer owns the key, so it does not write the row back.
    ///
    /// # Errors
    ///
    /// Returns [`PlayError::Offline`] when the store cannot remove the row.
    pub fn unpin(
        &self,
        key: &OfflinePinKey,
    ) -> impl Future<Output = Result<(), PlayError>> + Send + 'static {
        let retired = self.inner.retire(key);
        async move {
            if let Some(task) = retired? {
                drop(task.await);
            }
            Ok(())
        }
    }

    /// Read the manifest row for `key`.
    #[must_use]
    pub fn status(&self, key: &OfflinePinKey) -> OfflineDownloadStatus {
        self.inner
            .store
            .offline_pin(key)
            .map_or(OfflineDownloadStatus::NotPinned, |record| {
                status_of(record.state)
            })
    }

    /// Snapshot every durable row.
    #[must_use]
    pub fn list(&self) -> Vec<OfflinePinEntry> {
        self.inner.store.offline_pins()
    }

    /// Stop background transfers and release their store handles without unpinning.
    pub async fn shutdown(&self) {
        self.inner.cancel.cancel();
        let slots = std::mem::take(&mut self.inner.jobs.lock().slots);
        for (_, slot) in slots {
            slot.cancel.cancel();
            if let Some(task) = slot.task {
                drop(task.await);
            }
        }
    }
}

impl<S> Inner<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn admit(self: &Arc<Self>, request: OfflinePinRequest) -> Result<OfflinePinKey, PlayError> {
        if self.cancel.is_cancelled() {
            return Err(offline("offline downloads are cancelled"));
        }
        if let Some(reason) = self.store.offline_manifest_error() {
            return Err(offline(&reason));
        }
        Handle::try_current().map_err(|_| offline("offline pin needs the downloader runtime"))?;
        let identity = fetch::identify(&self.store, &request.source, request.variant)?;
        let mut jobs = self.jobs.lock();
        if self
            .store
            .offline_pin(&identity.key)
            .is_some_and(|record| matches!(record.state, OfflinePinState::AvailableOffline { .. }))
            && jobs.slots.get_mut(&identity.key).is_none_or(slot_finished)
        {
            return Ok(identity.key);
        }
        if jobs
            .slots
            .get_mut(&identity.key)
            .is_some_and(|slot| !slot_finished(slot))
            && self
                .store
                .offline_pin(&identity.key)
                .is_some_and(|record| !matches!(record.state, OfflinePinState::Failed { .. }))
        {
            return Ok(identity.key.clone());
        }

        let generation = jobs.next_generation;
        jobs.next_generation = jobs.next_generation.saturating_add(1);
        let cancel = self.cancel.child();
        let writer = jobs.slots.get(&identity.key).map_or_else(
            || Arc::new(Mutex::new(None)),
            |slot| Arc::clone(&slot.writer),
        );
        let mut record = opening_record(&identity);
        if let Some(previous) = self.store.offline_pin(&identity.key) {
            record.required_resources = previous.required_resources;
        }
        write_row(&self.store, record.clone())?;
        let key = identity.key.clone();
        jobs.slots.insert(
            key.clone(),
            Slot {
                generation,
                cancel: cancel.clone(),
                task: None,
                writer: Arc::clone(&writer),
            },
        );
        drop(jobs);

        let launch = Launch {
            generation,
            cancel,
            identity,
            record,
            writer,
            inner: Arc::clone(self),
        };
        let task = match spawn_job(fetch::run(launch)) {
            Ok(task) => task,
            Err(error) => {
                self.jobs.lock().slots.remove(&key);
                return Err(error);
            }
        };

        let mut jobs = self.jobs.lock();
        if let Some(slot) = jobs.slots.get_mut(&key)
            && slot.generation == generation
        {
            slot.task = Some(task);
        } else {
            drop(task);
        }
        drop(jobs);
        Ok(key)
    }

    fn retire(&self, key: &OfflinePinKey) -> Result<Option<DownloadTask>, PlayError> {
        let mut jobs = self.jobs.lock();
        self.store
            .unpin_offline(key)
            .map_err(|error| offline(&error))?;
        let slot = jobs.slots.remove(key);
        drop(jobs);
        if let Some(slot) = slot.as_ref() {
            slot.cancel.cancel();
        }
        Ok(slot.and_then(|mut slot| slot.task.take()))
    }

    /// Publish `record` only when `generation` still owns its key.
    ///
    /// Returns `Ok(false)` when unpin already retired the generation. Callers
    /// must not insert a replacement row in that case.
    pub(super) fn publish(
        &self,
        generation: u64,
        record: OfflinePinRecord,
    ) -> Result<bool, PlayError> {
        let jobs = self.jobs.lock();
        let owns = jobs
            .slots
            .get(&record.key)
            .is_some_and(|slot| slot.generation == generation);
        if !owns {
            return Ok(false);
        }
        let result = self
            .store
            .update_offline(record)
            .map(|_| true)
            .map_err(|error| offline(&error));
        drop(jobs);
        result
    }

    pub(super) fn owns(&self, generation: u64, key: &OfflinePinKey) -> bool {
        self.jobs
            .lock()
            .slots
            .get(key)
            .is_some_and(|slot| slot.generation == generation)
    }
}

/// A consumed or closed completion receipt remains finished on later checks.
fn slot_finished<S>(slot: &mut Slot<S>) -> bool
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    slot.task
        .as_mut()
        .is_some_and(|task| !matches!(task.try_recv(), Ok(None)))
}

fn opening_record(identity: &Identity) -> OfflinePinRecord {
    OfflinePinRecord {
        key: identity.key.clone(),
        asset_root: identity.asset_root.clone(),
        state: OfflinePinState::Downloading {
            bytes: 0,
            total: None,
        },
        required_resources: identity.resources.clone(),
    }
}

fn write_row<S>(store: &AssetStore<S>, record: OfflinePinRecord) -> Result<(), PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let result = if store.offline_pin(&record.key).is_some() {
        store.update_offline(record)
    } else {
        store.pin_offline(record)
    };
    result.map_err(|error| offline(&error))
}

fn spawn_job<F>(future: F) -> Result<DownloadTask, PlayError>
where
    F: Future<Output = Result<(), PlayError>> + MaybeSend + 'static,
{
    let handle =
        Handle::try_current().map_err(|_| offline("offline pin needs the downloader runtime"))?;
    let (completed, completion) = oneshot::channel();
    drop(task::spawn_on(&handle, async move {
        drop(completed.send(future.await));
    }));
    Ok(completion)
}

fn status_of(state: OfflinePinState) -> OfflineDownloadStatus {
    match state {
        OfflinePinState::Downloading { bytes, total } => {
            OfflineDownloadStatus::Downloading { bytes, total }
        }
        OfflinePinState::AvailableOffline { .. } => OfflineDownloadStatus::AvailableOffline,
        OfflinePinState::Failed { reason } => OfflineDownloadStatus::Failed { reason },
    }
}

pub(super) fn offline(reason: &(impl ToString + ?Sized)) -> PlayError {
    PlayError::Offline {
        reason: reason.to_string(),
    }
}
