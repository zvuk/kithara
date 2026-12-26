#![forbid(unsafe_code)]

use std::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

use kithara_assets::{
    AcquisitionResult, AssetReader, AssetStore, AssetsResult, ResourceAttachment, ResourceKey,
};
use kithara_bufpool::HasPool;
use kithara_platform::sync::{Arc, Mutex, Notify};
use kithara_stream::{
    Activity, ActivityWriter, CachedSpan, PlayheadRead, PlayheadState, PlayheadWrite,
};
use kithara_test_utils::kithara;

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct FileCoord {
    /// Narrow activity handle (`is_playing`) read by the downloader peer.
    #[field(get, vis = "pub(crate)", deref = false)]
    activity: Activity,
    /// Backing playhead state - the coord owns the `Arc` directly and
    /// vends narrow trait-object handles from it.
    playhead: Arc<PlayheadState>,
    /// Authoritative byte cursor exposed through
    /// [`Source::position`](kithara_stream::Source::position) - File owns
    /// its own atomic, lock-free for both reader and downloader threads.
    position: AtomicU64,
    read_pos: Arc<AtomicU64>,
    activity_writer: Mutex<Option<ActivityWriter>>,
    total_bytes: AtomicU64,
    /// Whether the origin has shown it serves byte ranges; until it has, a
    /// seek waits for the sequential body instead of asking for a range.
    accepts_ranges: AtomicBool,
    cached_publish: AtomicU8,
    reader_advanced: Notify,
}

impl FileCoord {
    const CACHED_DIRTY: u8 = 1 << 1;
    const CACHED_PUBLISHING: u8 = 1 << 0;
    /// Sentinel for "total length unknown" stored in `total_bytes`
    /// (atomic). `set_total_bytes` replaces it once the HEAD/Range
    /// response settles; `total_bytes()` filters it back to `None`.
    const NO_TOTAL_BYTES: u64 = u64::MAX;

    #[must_use]
    pub(crate) fn new(playhead: Arc<PlayheadState>) -> Self {
        let writer = ActivityWriter::new();
        let activity = writer.reader();
        Self {
            playhead,
            activity_writer: Mutex::new(Some(writer)),
            activity,
            position: AtomicU64::new(0),
            read_pos: Arc::new(AtomicU64::new(0)),
            reader_advanced: Notify::default(),
            total_bytes: AtomicU64::new(Self::NO_TOTAL_BYTES),
            accepts_ranges: AtomicBool::new(false),
            cached_publish: AtomicU8::new(0),
        }
    }

    #[must_use]
    pub(crate) fn accepts_ranges(&self) -> bool {
        self.accepts_ranges.load(Ordering::Acquire)
    }

    #[must_use]
    pub(crate) fn activity_handle(&self) -> Activity {
        self.activity.clone()
    }

    pub(crate) fn advance_position(&self, n: u64) {
        self.position.fetch_add(n, Ordering::AcqRel);
    }

    pub(crate) fn note_accepts_ranges(&self) {
        self.accepts_ranges.store(true, Ordering::Release);
    }

    #[must_use]
    pub(crate) fn playhead_read(&self) -> Arc<dyn PlayheadRead> {
        Arc::clone(&self.playhead) as Arc<dyn PlayheadRead>
    }

    #[must_use]
    pub(crate) fn playhead_write(&self) -> Arc<dyn PlayheadWrite> {
        Arc::clone(&self.playhead) as Arc<dyn PlayheadWrite>
    }

    #[must_use]
    pub(crate) fn position(&self) -> u64 {
        self.position.load(Ordering::Acquire)
    }

    /// Recompute and publish contiguous cached coverage on one serializer.
    pub(crate) fn publish_cached<F>(&self, mut compute_end: F)
    where
        F: FnMut(u64, u64) -> u64,
    {
        let prev = self.cached_publish.fetch_or(
            Self::CACHED_PUBLISHING | Self::CACHED_DIRTY,
            Ordering::AcqRel,
        );
        if prev & Self::CACHED_PUBLISHING != 0 {
            return;
        }
        loop {
            self.cached_publish
                .swap(Self::CACHED_PUBLISHING, Ordering::AcqRel);
            if let Some(total) = self.total_bytes() {
                let cursor = self.position().min(total);
                let end = compute_end(cursor, total);
                if self.cached_publish.load(Ordering::Acquire) == Self::CACHED_PUBLISHING {
                    self.set_download_pos(end);
                }
            }
            if self
                .cached_publish
                .compare_exchange(
                    Self::CACHED_PUBLISHING,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return;
            }
        }
    }

    pub(crate) fn read_pos(&self) -> u64 {
        self.read_pos.load(Ordering::Acquire)
    }

    /// Only this coordinator writes the cursor. The asset index reads it for look-ahead.
    pub(crate) fn attach<S: HasPool<u8> + Send + Sync + 'static>(
        &self,
        store: &AssetStore<S>,
        key: &ResourceKey,
        look_ahead: Option<u64>,
        context: Option<Arc<dyn Any + Send + Sync>>,
    ) -> AssetsResult<AcquisitionResult<ResourceAttachment<S>, AssetReader<S>>> {
        let read_pos = Arc::clone(&self.read_pos);
        if context.is_some() {
            store.attach_pending_resource_with_context(key, read_pos, look_ahead, context)
        } else {
            store.attach_pending_resource(key, read_pos, look_ahead)
        }
    }

    /// Publish the end of contiguous cached coverage from the active reader cursor.
    #[kithara::probe(value)]
    pub(crate) fn set_download_pos(&self, value: u64) {
        if let Some(total) = self.total_bytes() {
            self.playhead.set_cached(CachedSpan::BytePrefix {
                cached: value,
                total,
            });
        }
    }

    pub(crate) fn set_position(&self, pos: u64) {
        self.position.store(pos, Ordering::Release);
    }

    pub(crate) fn set_read_pos(&self, value: u64) {
        self.read_pos.store(value, Ordering::Release);
        self.reader_advanced.notify_one();
    }

    pub(crate) fn set_total_bytes(&self, total: Option<u64>) {
        self.total_bytes
            .store(total.unwrap_or(Self::NO_TOTAL_BYTES), Ordering::Release);
    }

    pub(crate) fn take_activity_writer(&self) -> Option<ActivityWriter> {
        self.activity_writer.lock().take()
    }

    #[must_use]
    pub(crate) fn total_bytes(&self) -> Option<u64> {
        let total = self.total_bytes.load(Ordering::Acquire);
        if total == Self::NO_TOTAL_BYTES {
            None
        } else {
            Some(total)
        }
    }
}

impl Default for FileCoord {
    fn default() -> Self {
        Self::new(Arc::new(PlayheadState::new()))
    }
}
