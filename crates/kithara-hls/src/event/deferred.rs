use kithara_events::{DeferredBus, EventBus};
use kithara_platform::sync::Arc;
use kithara_stream::ByteMap;

use super::HlsEvent;

/// Retains reader observations until metadata can be resolved outside the decode core.
#[derive(Clone)]
pub(crate) struct HlsEvents {
    pending: Arc<DeferredBus<Observation>>,
}

enum Observation {
    Event(HlsEvent),
    Seek {
        source: Arc<dyn ByteMap>,
        from: u64,
        to: u64,
    },
}

impl HlsEvents {
    pub(crate) fn new(bus: EventBus, capacity: usize) -> Self {
        Self {
            pending: Arc::new(DeferredBus::new(bus, capacity)),
        }
    }

    pub(crate) fn bus(&self) -> &EventBus {
        self.pending.bus()
    }

    pub(crate) fn enqueue(&self, event: HlsEvent) {
        self.pending.enqueue(Observation::Event(event));
    }

    pub(crate) fn flush(&self) {
        self.pending.flush_map(|observation| match observation {
            Observation::Event(event) => event,
            Observation::Seek { source, from, to } => {
                let (variant, segment_index, byte_in_segment) = match source.segment_at_byte(to) {
                    Some(segment) => (
                        Some(segment.variant_index),
                        Some(segment.segment_index as usize),
                        Some(to.saturating_sub(segment.byte_range.start)),
                    ),
                    None => (None, None, None),
                };
                HlsEvent::ReaderSeek {
                    variant,
                    segment_index,
                    byte_in_segment,
                    from_offset: from,
                    to_offset: to,
                }
            }
        });
    }

    pub(crate) fn reader_seek(&self, source: Arc<dyn ByteMap>, from: u64, to: u64) {
        self.pending.enqueue(Observation::Seek { source, from, to });
    }
}
