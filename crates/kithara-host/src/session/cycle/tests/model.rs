use std::num::{NonZeroU16, NonZeroU32};

use kithara_signal::SessionFrame;
use kithara_sync::{SessionBeat, Tempo, TempoStep, TempoTrajectory};
use kithara_test_utils::kithara;

use super::super::{
    capacity::{CycleLimits, Reservation},
    event::{
        Binding, CycleReject, DestinationId, MusicalEvent, NoteId, Pairing, PreparedEvent,
        TimedEvent,
    },
    snapshot::CycleSnapshot,
};

const DESTINATION_EVENTS: u32 = 512;
const MAX_CYCLES: u32 = 8;

pub(crate) fn note_on(offset: f64, note: u8, id: NoteId) -> TimedEvent {
    let event = MusicalEvent::NoteOn {
        note,
        id,
        velocity: 100,
    };
    TimedEvent::new(offset, event)
}

fn note_off(offset: f64, id: NoteId) -> TimedEvent {
    TimedEvent::new(offset, MusicalEvent::NoteOff { id })
}

pub(super) fn binding(destination: u16, lead: u32) -> Binding {
    Binding::new(DestinationId::new(destination), lead)
}

pub(crate) fn session_trajectory() -> TempoTrajectory {
    TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::new(0.0).expect("invariant: beat zero is finite"),
            tempo: Tempo::new(120.0).expect("invariant: 120 bpm is a supported tempo"),
        },
        NonZeroU16::new(4).expect("invariant: four beats per bar"),
        NonZeroU32::new(48_000).expect("invariant: the session rate is nonzero"),
    )
}

#[kithara::test]
fn paired_notes_survive_wrap_and_overlap() {
    let events = [
        note_on(0.0, 60, NoteId::new(1)),
        note_off(0.5, NoteId::new(2)),
        note_on(1.0, 60, NoteId::new(2)),
        note_on(2.0, 62, NoteId::new(3)),
        note_off(3.5, NoteId::new(1)),
    ];
    let snapshot = CycleSnapshot::compile(4.0, &events).expect("invariant: paired notes compile");
    let compiled: [PreparedEvent; 5] = snapshot.events().try_into().expect("five events");
    let pairs = [(0, 0), (2, 1), (2, 0), (3, 0), (0, 0)];
    let expected = pairs.map(|(ordinal, back)| Pairing { ordinal, back });
    let offsets = compiled.map(PreparedEvent::offset);
    assert_eq!(offsets, [0.0, 0.5, 1.0, 2.0, 3.5]);
    assert_eq!(compiled.map(PreparedEvent::event), events.map(|e| e.event));
    let skipped = compiled.map(|event| event.attack_iteration(0).is_none());
    assert_eq!(skipped, [false, true, false, false, false]);
    assert_eq!(compiled[1].attack_iteration(0), None);
    assert_eq!(compiled[1].attack_iteration(7), Some(6));
    assert_eq!((snapshot.len(), snapshot.is_empty()), (5, false));
    assert_eq!(compiled.map(PreparedEvent::pairing), expected);
}

#[kithara::test]
fn invalid_snapshot_is_refused() {
    const MAX_EVENTS: usize = 128;

    let first = NoteId::new(1);
    let one = [note_on(0.0, 60, first)];
    let reject = CycleSnapshot::compile;
    assert_eq!(reject(4.0, &[]), Err(CycleReject::Empty));
    assert_eq!(reject(f64::NAN, &one), Err(CycleReject::NonFinite));
    assert_eq!(reject(0.0, &one), Err(CycleReject::Period));
    assert_eq!(reject(0.01, &one), Err(CycleReject::PeriodTooShort));
    let nan = [note_on(f64::NAN, 60, first)];
    assert_eq!(reject(4.0, &nan), Err(CycleReject::NonFinite));
    let negative = [note_on(-0.1, 60, first)];
    assert_eq!(reject(4.0, &negative), Err(CycleReject::Offset));
    let past = [note_on(4.0, 60, first)];
    assert_eq!(reject(4.0, &past), Err(CycleReject::Offset));
    let descending = [note_on(1.0, 60, first), note_on(0.5, 62, NoteId::new(2))];
    assert_eq!(reject(4.0, &descending), Err(CycleReject::Unordered));
    let loud = [note_on(0.0, 200, first)];
    assert_eq!(reject(4.0, &loud), Err(CycleReject::Payload));
    let unknown = NoteId::new(5);
    let stranger = [note_off(0.5, unknown)];
    assert_eq!(reject(4.0, &stranger), Err(CycleReject::Unpaired(unknown)));
    let doubled_on = [note_on(0.0, 60, first), note_on(1.0, 60, first)];
    assert_eq!(reject(4.0, &doubled_on), Err(CycleReject::Duplicate(first)));
    let doubled_off = [one[0], note_off(1.0, first), note_off(2.0, first)];
    let duplicate = Err(CycleReject::Duplicate(first));
    assert_eq!(reject(4.0, &doubled_off), duplicate);
    let bound = u16::try_from(MAX_EVENTS).expect("invariant: the event bound fits a note id");
    let flood: Vec<TimedEvent> = (0..=bound)
        .map(|i| note_on(f64::from(i) * 0.03, 60, NoteId::new(i)))
        .collect();
    assert_eq!(reject(4.0, &flood), Err(CycleReject::Events));
}

#[kithara::test]
fn aggregate_bound_includes_fanout_and_releases() {
    let limits = CycleLimits::new(48_000, 480);
    let (rate, block) = (48_000.0, 480.0);
    let tempo = Tempo::MAX.beats_per_second();
    let cycles = |window: f64| (window * tempo / rate).ceil() + 1.0;
    let per_block = limits.charge(1.0, 32).expect("snapshot charge");
    let pending = limits.outstanding(1.0, 32).expect("outstanding bound");
    let lead = f64::from(CycleLimits::MAX_LEAD);
    assert_eq!(f64::from(per_block), 32.0 * cycles(block + 2.0) + 2.0);
    assert_eq!(limits.per_block(1.0, 32), Ok(96));
    assert_eq!(f64::from(pending), 32.0 * cycles(block + lead + 2.0));
    let mut fanout = Reservation::default();
    let (two, one, three) = (
        [binding(1, 0), binding(2, 0)],
        [binding(1, 0)],
        [binding(3, 0)],
    );
    assert_eq!(fanout.reserve(limits, 1.0, 32, &two), Ok(()));
    for _ in 0..6 {
        assert_eq!(fanout.reserve(limits, 1.0, 32, &one), Ok(()));
    }
    let before = fanout;
    assert!(7 * per_block <= DESTINATION_EVENTS);
    let full = Err(CycleReject::Capacity {
        resource: "destination events",
        required: 8 * per_block,
        available: DESTINATION_EVENTS,
    });
    assert_eq!(fanout.reserve(limits, 1.0, 32, &one), full);
    assert_eq!(fanout, before);
    let mut single = Reservation::default();
    for _ in 0..MAX_CYCLES {
        assert_eq!(single.reserve(limits, 1.0, 1, &three), Ok(()));
    }
    let bound = limits.charge(1.0, 1).expect("snapshot charge");
    let waiting = limits.outstanding(1.0, 1).expect("outstanding bound");
    let single_before = single;
    assert!(waiting <= DESTINATION_EVENTS);
    assert_eq!(MAX_CYCLES * bound, 32);
    assert_eq!(limits.per_block(1.0, 1), Ok(34));
    let mut growth = Reservation::default();
    assert_eq!(growth.reserve(limits, 1.0 / 32.0, 1, &one), Ok(()));
    let before = growth;
    let over = Err(CycleReject::Capacity {
        resource: "outstanding occurrences",
        required: 600,
        available: 512,
    });
    assert_eq!(growth.grow(limits, 1.0 / 32.0, 20, &one), over);
    assert_eq!(growth, before);
    let huge = CycleLimits::new(48_000, u32::MAX);
    assert_eq!(huge.per_block(1.0, 1), Err(CycleReject::Overflow));
    assert_eq!(huge.outstanding(1.0, 1), Err(CycleReject::Overflow));
    let cycles_full = Err(CycleReject::Capacity {
        resource: "cycles",
        required: 9,
        available: MAX_CYCLES,
    });
    assert_eq!(single.reserve(limits, 1.0, 1, &three), cycles_full);
    assert_eq!(single, single_before);
}
