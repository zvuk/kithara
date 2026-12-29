use kithara_platform::sync::Arc;
use kithara_test_utils::kithara;

use super::BufferedEventTap;
use crate::{DeferredBus, Event, EventBus, EventSet, ScopeLabel, SlotId, TrackId};

#[derive(Clone, Debug, Event, PartialEq, Eq)]
enum PlayerEvent {
    Paused,
    Loaded(TrackId),
    Seek { frame: u64 },
}

#[derive(Clone, Debug, Event, PartialEq, Eq)]
struct Pulse(u8);

#[derive(Clone, Debug, EventSet)]
enum Actions {
    Player(PlayerEvent),
    Pulse(Pulse),
}

fn tapped(capacity: usize) -> (EventBus, Arc<BufferedEventTap>) {
    let tap = Arc::new(BufferedEventTap::new(capacity));
    (EventBus::with_tap(8, tap.clone()), tap)
}

#[kithara::test]
fn unsubscribed_event_keeps_the_supplied_stamp() {
    let (bus, tap) = tapped(2);
    let child = bus.scoped_labeled(ScopeLabel {
        deck: Some(SlotId::new(3)),
        track: Some(TrackId(47)),
    });
    let meta = child.meta(83, 91_025);
    bus.publish_stamped(meta.clone(), PlayerEvent::Seek { frame: 17 });

    let record = tap.try_recv().expect("unsubscribed seek");
    assert_eq!(record.meta, meta);
    assert_eq!(record.topic, "player");
    assert_eq!(record.kind, "Seek");
    assert_eq!(record.payload, "Seek { frame: 17 }");
    assert!(tap.try_recv().is_none());
}

#[kithara::test]
fn nested_scopes_share_one_tap_without_typed_receivers() {
    let (root, tap) = tapped(4);
    let deck = root.scoped_labeled(ScopeLabel {
        deck: Some(SlotId::new(2)),
        track: Some(TrackId(5)),
    });
    let track = deck.scoped_labeled(ScopeLabel {
        track: Some(TrackId(9)),
        ..ScopeLabel::default()
    });

    root.publish(Pulse(1));
    track
        .clone()
        .publish(Actions::Player(PlayerEvent::Loaded(TrackId(9))));
    EventBus::default().publish(PlayerEvent::Paused);

    let first = tap.try_recv().expect("root pulse");
    assert_eq!(first.meta.seq, 0);
    assert_eq!((first.topic, first.kind), ("pulse", "Pulse"));
    let loaded = tap.try_recv().expect("nested track");
    assert_eq!(loaded.meta.seq, 1);
    assert_eq!(loaded.meta.origin, track.id());
    assert_eq!(loaded.meta.deck, Some(SlotId::new(2)));
    assert_eq!(loaded.meta.track, Some(TrackId(9)));
    assert_eq!((loaded.topic, loaded.kind), ("player", "Loaded"));
    assert!(tap.try_recv().is_none());
}

#[kithara::test]
fn typed_fanout_and_tap_share_one_stamp() {
    let (root, tap) = tapped(2);
    let child = root.scoped();
    let mut parent = root.subscribe::<PlayerEvent>();
    let mut local = child.subscribe::<PlayerEvent>();
    child.publish(PlayerEvent::Paused);

    let record = tap.try_recv().expect("pause");
    assert_eq!(record.kind, "Paused");
    for receiver in [&mut parent, &mut local] {
        let envelope = receiver.try_recv().expect("typed pause");
        assert_eq!(envelope.meta, record.meta);
        assert_eq!(envelope.event, PlayerEvent::Paused);
    }
    assert!(tap.try_recv().is_none());
}

#[kithara::test]
fn deferred_capture_uses_the_reserved_sequence_at_flush() {
    let (bus, tap) = tapped(3);
    let mut rx = bus.subscribe::<Pulse>();
    let deferred = DeferredBus::<u8>::new(bus.clone(), 1);
    deferred.enqueue(6_u8);
    assert!(tap.try_recv().is_none());
    bus.publish(PlayerEvent::Paused);
    deferred.flush_map(|value| Actions::Pulse(Pulse(value)));

    assert_eq!(tap.try_recv().expect("direct").meta.seq, 1);
    let record = tap.try_recv().expect("flushed");
    assert_eq!(record.meta.seq, 0);
    assert_eq!(record.meta, rx.try_recv().expect("typed pulse").meta);
    assert_eq!(record.payload, "Pulse(6)");
    assert!(tap.try_recv().is_none());
}

#[kithara::test]
fn stalled_consumer_loses_only_the_oldest_records() {
    let (bus, tap) = tapped(2);
    for value in 0..6 {
        bus.publish(Pulse(value));
    }
    assert_eq!(tap.dropped(), 4);
    assert_eq!(tap.try_recv().expect("penultimate").meta.seq, 4);
    assert_eq!(tap.try_recv().expect("latest").meta.seq, 5);
    assert!(tap.try_recv().is_none());
    assert_eq!(tap.dropped(), 4);
}
