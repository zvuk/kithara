use crossbeam_queue::ArrayQueue;
use portable_atomic::{AtomicU64, Ordering};

use crate::EventMeta;

/// One observation at publication time. Consumers must redact the payload before output.
#[non_exhaustive]
pub struct EventRecord {
    pub meta: EventMeta,
    pub topic: &'static str,
    pub kind: &'static str,
    pub payload: String,
}

/// A sink shared by all scopes of a root bus.
pub trait EventTap: Send + Sync {
    /// Accept one record without I/O or a wait for consumers.
    fn record(&self, record: EventRecord);
}

/// A bounded FIFO. A full queue discards its oldest record on each push.
#[non_exhaustive]
pub struct BufferedEventTap {
    records: ArrayQueue<EventRecord>,
    dropped: AtomicU64,
}

impl BufferedEventTap {
    /// Reserve at least one record slot.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            records: ArrayQueue::new(capacity.max(1)),
            dropped: AtomicU64::new(0),
        }
    }

    /// Total records displaced since creation.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Take the oldest available record without waiting.
    #[must_use]
    pub fn try_recv(&self) -> Option<EventRecord> {
        self.records.pop()
    }
}

impl EventTap for BufferedEventTap {
    fn record(&self, record: EventRecord) {
        if self.records.force_push(record).is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}
