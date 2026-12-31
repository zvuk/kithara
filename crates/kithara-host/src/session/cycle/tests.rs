use std::num::{NonZeroU16, NonZeroU32};

use kithara_signal::{FrameCount, SessionFrame};
use kithara_sync::{SessionBeat, Tempo, TempoStep, TempoTrajectory};
use kithara_test_utils::kithara;

use super::{
    capacity::{CycleLimits, Reservation},
    event::{Binding, CycleReject, DestinationId, MusicalEvent, NoteId, TimedEvent},
    launch::{launch_window, resolve_launch, validate_bindings},
    snapshot::CycleSnapshot,
};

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

#[kithara::test]
fn paired_notes_survive_wrap_and_overlap() {
    let events = vec![
        note_on(0.0, 60, NoteId::new(1)),
        note_off(0.5, NoteId::new(2)),
        note_on(1.0, 60, NoteId::new(2)),
        note_on(2.0, 62, NoteId::new(3)),
        note_off(3.5, NoteId::new(1)),
    ];
    let snapshot =
        CycleSnapshot::compile(4.0, &events).expect("invariant: paired note-ons compile");
    let compiled = snapshot.events();

    assert_eq!(
        compiled
            .iter()
            .map(|event| event.offset())
            .collect::<Vec<_>>(),
        vec![0.0, 0.5, 1.0, 2.0, 3.5]
    );
    assert_eq!(
        compiled
            .iter()
            .map(|event| event.event())
            .collect::<Vec<_>>(),
        vec![
            MusicalEvent::NoteOn {
                note: 60,
                velocity: 100,
                id: NoteId::new(1)
            },
            MusicalEvent::NoteOff { id: NoteId::new(2) },
            MusicalEvent::NoteOn {
                note: 60,
                velocity: 100,
                id: NoteId::new(2)
            },
            MusicalEvent::NoteOn {
                note: 62,
                velocity: 100,
                id: NoteId::new(3)
            },
            MusicalEvent::NoteOff { id: NoteId::new(1) },
        ]
    );
    assert_eq!(
        compiled
            .iter()
            .map(|event| event.attack_iteration(0).is_none())
            .collect::<Vec<_>>(),
        vec![false, true, false, false, false]
    );

    let wrapping = compiled[1];
    assert_eq!(wrapping.attack_iteration(0), None);
    assert_eq!(wrapping.attack_iteration(7), Some(6));
    assert_eq!(snapshot.len(), 5);
    assert!(!snapshot.is_empty());
}

#[kithara::test]
fn invalid_snapshot_is_refused() {
    let first = NoteId::new(1);

    assert_eq!(CycleSnapshot::compile(4.0, &[]), Err(CycleReject::Empty));
    assert_eq!(
        CycleSnapshot::compile(f64::NAN, &[note_on(0.0, 60, first)]),
        Err(CycleReject::NonFinite)
    );
    assert_eq!(
        CycleSnapshot::compile(0.0, &[note_on(0.0, 60, first)]),
        Err(CycleReject::Period)
    );
    assert_eq!(
        CycleSnapshot::compile(0.01, &[note_on(0.0, 60, first)]),
        Err(CycleReject::PeriodTooShort)
    );
    assert_eq!(
        CycleSnapshot::compile(4.0, &[note_on(-0.1, 60, first)]),
        Err(CycleReject::Offset)
    );
    assert_eq!(
        CycleSnapshot::compile(4.0, &[note_on(4.0, 60, first)]),
        Err(CycleReject::Offset)
    );
    assert_eq!(
        CycleSnapshot::compile(
            4.0,
            &[note_on(1.0, 60, first), note_on(0.5, 62, NoteId::new(2))]
        ),
        Err(CycleReject::Unordered)
    );
    assert_eq!(
        CycleSnapshot::compile(4.0, &[note_on(0.0, 200, first)]),
        Err(CycleReject::Payload)
    );
    assert_eq!(
        CycleSnapshot::compile(4.0, &[note_off(0.5, NoteId::new(5))]),
        Err(CycleReject::Unpaired(NoteId::new(5)))
    );
    assert_eq!(
        CycleSnapshot::compile(4.0, &[note_on(0.0, 60, first), note_on(1.0, 60, first)]),
        Err(CycleReject::Duplicate(NoteId::new(1)))
    );
    let flood: Vec<TimedEvent> = (0..129u16)
        .map(|index| note_on(f64::from(index) * 0.03, 60, NoteId::new(index)))
        .collect();

    assert_eq!(
        CycleSnapshot::compile(4.0, &flood),
        Err(CycleReject::Events)
    );
}

#[kithara::test]
fn aggregate_bound_includes_fanout_and_releases() {
    let limits = CycleLimits::new(48_000, 480);
    let rate = f64::from(limits.sample_rate());
    let block = f64::from(limits.max_block_frames());
    let occurrences = ((block + 2.0) * (1000.0 / 60.0) / rate / 1.0).ceil();
    let horizon = ((block + 2048.0 + 2.0) * (1000.0 / 60.0) / rate / 1.0).ceil();
    let per_block = limits
        .per_block(1.0, 1)
        .expect("invariant: one event per block admits a per-block bound");
    let outstanding = limits
        .outstanding(1.0, 1)
        .expect("invariant: one event per block admits an outstanding bound");

    assert_eq!(f64::from(per_block), 1.0 * (occurrences + 1.0) + 2.0);
    assert_eq!(f64::from(outstanding), 1.0 * (horizon + 1.0));

    let mut reservation = Reservation::default();
    let fanout = [binding(1, 0), binding(2, 0)];
    let one = [binding(1, 0)];
    let block_bound = limits
        .per_block(1.0, 16)
        .expect("invariant: sixteen events per block admit a per-block bound");

    assert_eq!(f64::from(block_bound), 16.0 * (occurrences + 1.0) + 2.0);
    assert!(reservation.is_empty());
    assert_eq!(reservation.reserve(limits, 1.0, 16, &fanout), Ok(()));
    assert_eq!(reservation.reserve(limits, 1.0, 16, &one), Ok(()));
    let admitted = (512 - 2 * block_bound as usize) / block_bound as usize;
    for _ in 0..admitted {
        assert_eq!(reservation.reserve(limits, 1.0, 16, &one), Ok(()));
    }
    assert!(!reservation.is_empty());

    let before = reservation;
    assert_eq!(
        reservation.reserve(limits, 1.0, 16, &one),
        Err(CycleReject::Capacity {
            resource: "destination events",
            required: 16 * block_bound,
            available: 512,
        })
    );
    assert_eq!(reservation, before);
}

#[kithara::test]
fn stale_launch_is_refused() {
    let trajectory = TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::new(0.0).expect("invariant: beat zero is finite"),
            tempo: Tempo::new(120.0).expect("invariant: 120 bpm is a supported tempo"),
        },
        NonZeroU16::new(4).expect("invariant: four beats per bar"),
        NonZeroU32::new(48_000).expect("invariant: the session rate is nonzero"),
    );
    let whole = SessionFrame::new(0)..SessionFrame::new(i64::MAX);

    assert_eq!(
        resolve_launch(
            &trajectory,
            8.0,
            Some(4.0),
            SessionFrame::new(192_001)..SessionFrame::new(192_001),
        ),
        Err(CycleReject::Window)
    );
    assert_eq!(
        resolve_launch(&trajectory, f64::NAN, Some(4.0), whole),
        Err(CycleReject::NonFinite)
    );
    assert_eq!(
        resolve_launch(&trajectory, 8.0, Some(0.0), whole),
        Err(CycleReject::Grid)
    );
    assert_eq!(
        resolve_launch(&trajectory, 8.0, Some(-1.0), whole),
        Err(CycleReject::Grid)
    );

    let launch = resolve_launch(&trajectory, 8.0, Some(4.0), whole)
        .expect("invariant: beat 8.0 is admissible from frame zero");
    assert_eq!(launch.beat, 8.0);
    assert_eq!(launch.frame, SessionFrame::new(192_000));
    assert_eq!(launch.ordinal, 0);

    let shifted = resolve_launch(
        &trajectory,
        8.0,
        Some(4.0),
        SessionFrame::new(192_001)..SessionFrame::new(i64::MAX),
    )
    .expect("invariant: beat 12.0 is admissible after beat 8.0");
    assert_eq!(shifted.beat, 12.0);
    assert_eq!(shifted.frame, SessionFrame::new(288_000));
    assert_eq!(shifted.ordinal, 1);
}

#[kithara::test]
fn lead_requires_guaranteed_window() {
    assert_eq!(validate_bindings(&[binding(1, 0)]), Ok(()));
    assert_eq!(validate_bindings(&[binding(1, 2048)]), Ok(()));
    assert_eq!(
        validate_bindings(&[binding(3, 2049)]),
        Err(CycleReject::Lead(DestinationId::new(3)))
    );
    assert_eq!(validate_bindings(&[]), Err(CycleReject::Unbound));
    assert_eq!(
        validate_bindings(&[
            binding(1, 0),
            binding(2, 0),
            binding(3, 0),
            binding(4, 0),
            binding(5, 0),
        ]),
        Err(CycleReject::Bindings)
    );
    assert_eq!(
        validate_bindings(&[binding(1, 0), binding(1, 0)]),
        Err(CycleReject::DuplicateDestination(DestinationId::new(1)))
    );

    assert_eq!(
        launch_window(SessionFrame::new(1000), FrameCount::new(480), 2048),
        SessionFrame::new(3528)..SessionFrame::new(i64::MAX)
    );
}
