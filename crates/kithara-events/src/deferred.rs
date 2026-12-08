use crossbeam_queue::ArrayQueue;
use kithara_platform::sync::Arc;
use portable_atomic::{AtomicU64, Ordering};

use crate::{BusEvent, EventBus, EventSet, bus::ts_micros};

/// Decode-core → shell hand-off for reader-hook events.
///
/// Reader hooks record observations on the worker's forbid-blocking decode core,
/// where `tokio::broadcast::Sender::send` cannot run: it takes an internal
/// lock. [`enqueue`](Self::enqueue) pushes into a fixed lock-free ring;
/// [`flush`](Self::flush) drains it FIFO, stamping each envelope, from the
/// scheduler's unchecked shell once per pass.
///
/// Queued observations resolve into a consumer event set before publication.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct DeferredBus<E> {
    next_seq: Arc<AtomicU64>,
    pending: ArrayQueue<DeferredEvent<E>>,
    dropped: AtomicU64,
    #[field(get)]
    bus: EventBus,
}

struct DeferredEvent<E> {
    event: E,
    seq: u64,
}

impl<E> DeferredBus<E> {
    /// Build a deferred sink over `bus` with a fixed ring of `capacity`
    /// slots. `capacity` is clamped to at least one.
    #[must_use]
    pub fn new(bus: EventBus, capacity: usize) -> Self {
        let next_seq = bus.next_seq_counter();
        Self {
            bus,
            next_seq,
            dropped: AtomicU64::new(0),
            pending: ArrayQueue::new(capacity.max(1)),
        }
    }

    /// Queue an observation for shell-side publication.
    ///
    /// Lock-free, alloc-free and clock-free, so it is safe to call from the
    /// decode core.
    ///
    /// Drops the event if the ring is full: the only high-volume producer is
    /// monotonic progress, where the next pass's event supersedes a dropped
    /// one, so a drop under burst is self-healing.
    pub fn enqueue<T: Into<E>>(&self, event: T) {
        let pending = DeferredEvent {
            event: event.into(),
            seq: self.next_seq.fetch_add(1, Ordering::Relaxed),
        };
        if self.pending.push(pending).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Resolve queued observations and publish their events in FIFO order.
    ///
    /// Runs in the unchecked scheduler shell, so the `broadcast::send` lock and
    /// the stamp's clock read stay off the decode core. `seq`, taken at
    /// enqueue, carries the producer's order.
    pub fn flush_map<T: EventSet, F: FnMut(E) -> T>(&self, mut resolve: F) {
        while let Some(event) = self.pending.pop() {
            let resolved = resolve(event.event);
            let meta = self.bus.meta(event.seq, ts_micros());
            T::publish(&self.bus, meta, resolved);
        }
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            self.bus.publish(BusEvent::Overflow {
                dropped,
                scope: self.bus.scope.id(),
            });
        }
    }
}

impl<E: EventSet> DeferredBus<E> {
    /// Drain resolved events through the unchecked shell in FIFO order.
    pub fn flush(&self) {
        self.flush_map(std::convert::identity);
    }
}

#[cfg(test)]
mod tests {
    use kithara_platform::time::{Duration, sleep};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{BusEvent, Envelope, EventMeta};

    #[derive(Clone, Debug, PartialEq, Eq, crate::Event)]
    struct Progress(u64);

    const fn progress(position: u64) -> Progress {
        Progress(position)
    }

    #[track_caller]
    fn assert_progress(event: &Envelope<Progress>, position: u64) {
        assert_eq!(event.event, progress(position));
    }

    #[kithara::test(tokio)]
    async fn enqueue_holds_until_flush() {
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe::<Progress>();
        let deferred = DeferredBus::<Progress>::new(bus.clone(), 8);

        deferred.enqueue(progress(1));
        deferred.enqueue(progress(2));

        assert!(
            rx.try_recv().is_err(),
            "enqueue must not publish on the decode core"
        );

        deferred.flush();

        assert_progress(&rx.recv().await.unwrap(), 1);
        assert_progress(&rx.recv().await.unwrap(), 2);
        assert!(rx.try_recv().is_err(), "flush drains the ring exactly once");
    }

    #[kithara::test(miri)]
    fn enqueue_drops_when_full_without_blocking() {
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe::<Progress>();
        let mut overflow_rx = bus.subscribe::<BusEvent>();
        let deferred = DeferredBus::<Progress>::new(bus, 2);

        deferred.enqueue(progress(1));
        deferred.enqueue(progress(2));
        // Ring full — the third enqueue drops rather than blocking or growing.
        deferred.enqueue(progress(3));

        deferred.flush();

        assert_progress(&rx.try_recv().unwrap(), 1);
        assert_progress(&rx.try_recv().unwrap(), 2);
        let overflow = overflow_rx.try_recv().unwrap();
        match overflow.event {
            BusEvent::Overflow { dropped, .. } => assert_eq!(dropped, 1),
        }
        assert!(rx.try_recv().is_err(), "earlier events survive in order");
    }

    #[kithara::test(miri, tokio)]
    async fn flush_stamps_the_publish_time_and_keeps_enqueue_order() {
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe::<Progress>();
        let deferred = DeferredBus::<Progress>::new(bus, 4);

        deferred.enqueue(progress(1));
        deferred.enqueue(progress(2));

        // Advance the active clock beyond the enqueue tick before flushing.
        sleep(Duration::from_micros(1)).await;
        let before = ts_micros();
        deferred.flush();
        let after = ts_micros();

        let first = rx.recv().await.unwrap();
        let second = rx.recv().await.unwrap();
        let EventMeta {
            seq: first_seq,
            ts_micros: first_ts,
            ..
        } = first.meta;
        let EventMeta {
            seq: second_seq,
            ts_micros: second_ts,
            ..
        } = second.meta;
        assert_progress(&first, 1);
        assert_progress(&second, 2);
        assert!(first_seq < second_seq);
        for ts in [first_ts, second_ts] {
            assert!(
                (before..=after).contains(&ts),
                "stamp {ts} lies outside the {before}..={after} the flush spans"
            );
        }
    }

    #[kithara::test(tokio)]
    async fn flush_map_preserves_order_and_overflow_for_raw_observations() {
        let bus = EventBus::new(8);
        let mut events = bus.subscribe::<Progress>();
        let mut overflow = bus.subscribe::<BusEvent>();
        let deferred = DeferredBus::<u64>::new(bus, 2);
        deferred.enqueue(10_u64);
        deferred.enqueue(20_u64);
        deferred.enqueue(30_u64);
        assert!(events.try_recv().is_err());

        let mut resolved = Vec::new();
        deferred.flush_map(|observation| {
            resolved.push(observation);
            progress(observation + 1)
        });
        assert_eq!(resolved, [10, 20]);
        let first = events.try_recv().expect("first resolved observation");
        let second = events.try_recv().expect("second resolved observation");
        assert_progress(&first, 11);
        assert_progress(&second, 21);
        assert!(first.meta.seq < second.meta.seq);
        assert!(matches!(
            overflow.try_recv().expect("bounded overflow").event,
            BusEvent::Overflow { dropped: 1, .. }
        ));
        assert!(events.try_recv().is_err());
        deferred.flush_map(progress);
        assert!(events.try_recv().is_err());
        assert!(overflow.try_recv().is_err());
    }
}
