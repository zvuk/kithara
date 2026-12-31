use std::{
    num::{NonZeroU16, NonZeroU32},
    ops::Range,
};

use kithara_signal::{FrameCount, SessionFrame};
use kithara_sync::{SessionBeat, Tempo, TempoStep, TempoTrajectory};
use kithara_test_utils::kithara;

use super::{
    capacity::{CycleLimits, Reservation},
    event::{
        Binding, CycleReject, DestinationId, MusicalEvent, NoteId, Pairing, PreparedEvent,
        TimedEvent,
    },
    launch::{launch_window, resolve_launch, validate_bindings},
    snapshot::CycleSnapshot,
};

const DESTINATION_EVENTS: u32 = 512;
const MAX_CYCLES: u32 = 8;
const MAX_EVENTS: usize = 128;

fn all<T>(events: &[PreparedEvent], project: impl Fn(&PreparedEvent) -> T) -> Vec<T> {
    events.iter().map(project).collect()
}

fn note_on(offset: f64, note: u8, id: NoteId) -> TimedEvent {
    TimedEvent {
        offset,
        event: MusicalEvent::NoteOn {
            note,
            velocity: 100,
            id,
        },
    }
}

fn note_off(offset: f64, id: NoteId) -> TimedEvent {
    TimedEvent {
        offset,
        event: MusicalEvent::NoteOff { id },
    }
}

fn binding(destination: u16, lead: u32) -> Binding {
    Binding {
        destination: DestinationId::new(destination),
        lead,
    }
}

fn whole_session() -> Range<SessionFrame> {
    SessionFrame::new(0)..SessionFrame::new(i64::MAX)
}

fn session_trajectory() -> TempoTrajectory {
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
    let compiled = snapshot.events();
    let ordinals = |index, back| Pairing {
        ordinal: index,
        back,
    };
    assert_eq!(
        all(compiled, |event| event.offset()),
        vec![0.0, 0.5, 1.0, 2.0, 3.5]
    );
    assert_eq!(
        all(compiled, |event| event.event()),
        events.map(|timed| timed.event)
    );
    assert_eq!(
        all(compiled, |event| event.attack_iteration(0).is_none()),
        vec![false, true, false, false, false]
    );
    assert_eq!(compiled[1].attack_iteration(0), None);
    assert_eq!(compiled[1].attack_iteration(7), Some(6));
    assert_eq!((snapshot.len(), snapshot.is_empty()), (5, false));
    assert_eq!(
        all(compiled, |event| event.pairing()),
        vec![
            ordinals(0, 0),
            ordinals(2, 1),
            ordinals(2, 0),
            ordinals(3, 0),
            ordinals(0, 0)
        ]
    );
}

#[kithara::test]
fn invalid_snapshot_is_refused() {
    let first = NoteId::new(1);
    let one = [note_on(0.0, 60, first)];
    let reject = |period, events: &[TimedEvent]| CycleSnapshot::compile(period, events);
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
    let stranger = [note_off(0.5, NoteId::new(5))];
    assert_eq!(
        reject(4.0, &stranger),
        Err(CycleReject::Unpaired(NoteId::new(5)))
    );
    let doubled_on = [note_on(0.0, 60, first), note_on(1.0, 60, first)];
    assert_eq!(reject(4.0, &doubled_on), Err(CycleReject::Duplicate(first)));
    let doubled_off = [
        note_on(0.0, 60, first),
        note_off(1.0, first),
        note_off(2.0, first),
    ];
    assert_eq!(
        reject(4.0, &doubled_off),
        Err(CycleReject::Duplicate(first))
    );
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
    let per_block = limits
        .per_block(1.0, 32)
        .expect("invariant: 32 events admit a per-block bound");
    let pending = limits
        .outstanding(1.0, 32)
        .expect("invariant: 32 events admit an outstanding bound");
    let lead = f64::from(CycleLimits::MAX_LEAD);
    assert_eq!(f64::from(per_block), 32.0 * cycles(block + 2.0) + 2.0);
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
    let bound = limits
        .per_block(1.0, 1)
        .expect("invariant: one event admits a per-block bound");
    let waiting = limits
        .outstanding(1.0, 1)
        .expect("invariant: one event admits an outstanding bound");
    let single_before = single;
    assert!(waiting <= DESTINATION_EVENTS);
    assert_eq!(MAX_CYCLES * bound, 32);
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

#[kithara::test]
fn launch_and_lead_bounds_are_enforced() {
    let lead = CycleLimits::MAX_LEAD;
    assert_eq!(lead, 2048);
    assert_eq!(validate_bindings(&[binding(1, 0)]), Ok(()));
    assert_eq!(validate_bindings(&[binding(1, lead)]), Ok(()));
    assert_eq!(
        validate_bindings(&[binding(3, lead + 1)]),
        Err(CycleReject::Lead(DestinationId::new(3)))
    );
    assert_eq!(validate_bindings(&[]), Err(CycleReject::Unbound));
    let five = [
        binding(1, 0),
        binding(2, 0),
        binding(3, 0),
        binding(4, 0),
        binding(5, 0),
    ];
    assert_eq!(validate_bindings(&five), Err(CycleReject::Bindings));
    let twice = [binding(1, 0), binding(1, 0)];
    assert_eq!(
        validate_bindings(&twice),
        Err(CycleReject::DuplicateDestination(DestinationId::new(1)))
    );
    let window = launch_window(SessionFrame::new(1000), FrameCount::new(480), lead);
    assert_eq!(window, SessionFrame::new(3528)..SessionFrame::new(i64::MAX));
    let trajectory = session_trajectory();
    let resolve = |origin, grid, window| resolve_launch(&trajectory, origin, grid, window);
    let grid = Some(4.0);
    let empty = SessionFrame::new(192_001)..SessionFrame::new(192_001);
    assert_eq!(resolve(8.0, grid, empty), Err(CycleReject::Window));
    assert_eq!(
        resolve(f64::NAN, grid, whole_session()),
        Err(CycleReject::NonFinite)
    );
    for refused in [0.0, -1.0, 1e-9] {
        assert_eq!(
            resolve(8.0, Some(refused), whole_session()),
            Err(CycleReject::Grid)
        );
    }
    let launch =
        resolve(8.0, grid, whole_session()).expect("invariant: beat 8.0 lies after frame zero");
    assert_eq!(
        (launch.beat, launch.frame, launch.ordinal),
        (8.0, SessionFrame::new(192_000), 0)
    );
    let later = SessionFrame::new(192_001)..SessionFrame::new(i64::MAX);
    let shifted = resolve(8.0, grid, later).expect("invariant: beat 12.0 lies after beat 8.0");
    assert_eq!(
        (shifted.beat, shifted.frame, shifted.ordinal),
        (12.0, SessionFrame::new(288_000), 1)
    );
}
