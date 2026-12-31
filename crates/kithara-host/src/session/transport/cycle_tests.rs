use std::num::{NonZeroU16, NonZeroU32};

use kithara_command::{Batch, Port, When};
use kithara_events::{EventBus, EventReceiver, TryRecvError};
use kithara_render::rt::read_render_context;
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_sync::{SessionAnchor, SessionBeat, TempoStep, TempoTrajectory};
use kithara_test_utils::{bufpool::TestPools, kithara};

use super::{
    process::{TransportState, process_transport},
    tests::{
        at, begin_pass_at, block_frame, owned_session, proc_info_at, proc_store, publish, render,
        restart_axis, tempo,
    },
};
use crate::{
    Binding, CycleEdit, CycleEvent, CycleFault, CycleId, CycleReject, CycleRequest, CycleRevision,
    CycleSnapshot, DestinationId, HostSettingsExec, MusicalEvent, NoteId, ReleaseScope,
    ScheduledEvent, TimedEvent,
    api::Tempo,
    consts::TRANSPORT_BLOCK_FRAMES as BLOCK,
    session::{
        cycle::command::{EditHeader, Operation, encode},
        queue::{HostPart, settle_root_receipts},
        settings::HostSettingsChange,
        state::SessionState,
    },
};

const BEAT: i64 = 24_000;

type Session = SessionState<(), TestPools>;
type Events = EventReceiver<CycleEvent>;

fn binding(destination: u16, lead: u32) -> Binding {
    Binding {
        destination: DestinationId::new(destination),
        lead,
    }
}

fn snapshot(period: f64, notes: &[(f64, u8, u16)]) -> CycleSnapshot {
    let notes = notes
        .iter()
        .map(|&(offset, key, id)| TimedEvent {
            offset,
            event: MusicalEvent::NoteOn {
                note: key,
                velocity: 100,
                id: NoteId::new(id),
            },
        })
        .collect::<Vec<_>>();
    CycleSnapshot::compile(period, &notes).expect("invariant: the fixture snapshot compiles")
}

fn request(edit: CycleEdit, bus: &EventBus) -> CycleRequest {
    CycleRequest::new(edit, EventBus::clone(bus))
}

fn install(
    period: f64,
    notes: &[(f64, u8, u16)],
    bindings: &[Binding],
    origin: f64,
    bus: &EventBus,
) -> CycleRequest {
    request(
        CycleEdit::Install {
            snapshot: snapshot(period, notes),
            bindings: bindings.to_vec(),
            origin,
            grid: None,
        },
        bus,
    )
}

fn replace(cycle: CycleId, expected: CycleRevision, period: f64, bus: &EventBus) -> CycleRequest {
    request(
        CycleEdit::Replace {
            cycle,
            expected,
            snapshot: snapshot(period, &[(0.0, 61, 1)]),
        },
        bus,
    )
}

fn second_revision() -> CycleRevision {
    CycleRevision::first()
        .checked_next()
        .expect("invariant: the second revision exists")
}

/// A session whose transport rendered its first block, and a bus with its subscriber.
fn session() -> (Session, EventBus, Events) {
    let mut state = owned_session();
    render(&mut state, 0).expect("invariant: the first block renders");
    let bus = EventBus::new(256);
    let events = bus.subscribe::<CycleEvent>();
    (state, bus, events)
}

fn next(events: &mut Events) -> CycleEvent {
    match events.try_recv() {
        Ok(envelope) => envelope.event,
        Err(TryRecvError::Empty) => panic!("the owner reported the next cycle event"),
        Err(TryRecvError::Lagged(drop)) => panic!("the subscriber lagged {drop} events"),
        Err(TryRecvError::Closed) => panic!("the bus stays open"),
    }
}

fn settled(events: &mut Events) -> Result<SessionFrame, CycleReject> {
    loop {
        match next(events) {
            CycleEvent::Settled { outcome, .. } => return outcome,
            CycleEvent::Faulted { fault, .. } => panic!("the cycle faulted with {fault:?}"),
            CycleEvent::Observed { .. } | CycleEvent::Admitted { .. } => {}
            CycleEvent::Refused { reason } => panic!("the owner refused a request with {reason}"),
        }
    }
}

fn refused(events: &mut Events) -> CycleReject {
    loop {
        match next(events) {
            CycleEvent::Refused { reason } => return reason,
            CycleEvent::Observed { .. } => {}
            event => panic!("the owner refuses the request, not {event:?}"),
        }
    }
}

fn faulted(events: &mut Events) -> CycleFault {
    loop {
        match next(events) {
            CycleEvent::Faulted { fault, .. } => return fault,
            CycleEvent::Settled { .. }
            | CycleEvent::Observed { .. }
            | CycleEvent::Admitted { .. } => {}
            CycleEvent::Refused { reason } => panic!("the owner refused a request with {reason}"),
        }
    }
}

/// Admits `request` on the owner pass at `now` and returns its cycle.
fn admit(state: &mut Session, events: &mut Events, now: i64, request: CycleRequest) -> CycleId {
    begin_pass_at(state, now);
    state
        .apply_cycle(request)
        .expect("invariant: the owner takes a cycle request");
    match next(events) {
        CycleEvent::Admitted {
            cycle,
            seq: Some(_),
        } => cycle,
        event => panic!("the owner admits the request, not {event:?}"),
    }
}

/// Renders one block of `frames` frames at `clock` between owner passes.
fn block(state: &mut Session, clock: i64, frames: usize) {
    begin_pass_at(state, clock);
    publish(state);
    let mut info = proc_info_at(clock);
    info.frames = frames;
    process_transport(&info, proc_store(state))
        .expect("invariant: the transport renders the block");
    settle_root_receipts(state);
}

/// What `destination` received in the block that rendered last.
fn received(state: &mut Session, destination: u16) -> (Vec<ReleaseScope>, Vec<ScheduledEvent>) {
    let transport = proc_store(state)
        .try_get::<TransportState>()
        .expect("invariant: the transport is installed");
    let frames = SessionFrame::new(0)..SessionFrame::new(0);
    let batch = transport
        .cycles()
        .block(SessionEpoch::new(0), frames)
        .batch(binding(destination, 0));
    (batch.releases.to_vec(), batch.scheduled.to_vec())
}

/// Whether the transport still projects a cycle.
fn running(state: &mut Session) -> bool {
    proc_store(state)
        .try_get::<TransportState>()
        .is_some_and(|transport| !transport.cycles().quiescent())
}

/// Renders `blocks` blocks from the block at `first` and collects what every
/// destination received.
fn run(state: &mut Session, first: usize, blocks: usize) -> Vec<(u16, ScheduledEvent)> {
    let mut delivered = Vec::new();
    for index in first..first + blocks {
        block(state, block_frame(index), BLOCK);
        for destination in 1..=8 {
            let (_, scheduled) = received(state, destination);
            delivered.extend(scheduled.into_iter().map(|event| (destination, event)));
        }
    }
    delivered
}

fn targets(
    delivered: &[(u16, ScheduledEvent)],
    destination: u16,
    cycle: CycleId,
) -> Vec<SessionFrame> {
    delivered
        .iter()
        .filter(|(bound, event)| *bound == destination && event.id.cycle == cycle)
        .map(|(_, event)| event.target_frame)
        .collect()
}

fn beats(values: &[i64]) -> Vec<SessionFrame> {
    values
        .iter()
        .map(|&beat| SessionFrame::new(beat * BEAT))
        .collect()
}

#[kithara::test]
fn common_launch_three_and_four() {
    let (mut state, bus, mut events) = session();
    let three = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(3.0, &[(0.0, 60, 1)], &[binding(1, 0)], 8.0, &bus),
    );
    let four = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(4.0, &[(0.0, 62, 1)], &[binding(1, 0)], 8.0, &bus),
    );
    let delivered = run(&mut state, 1, 1000);

    assert_eq!(settled(&mut events), Ok(SessionFrame::new(8 * BEAT)));
    assert_eq!(settled(&mut events), Ok(SessionFrame::new(8 * BEAT)));
    assert_eq!(targets(&delivered, 1, three), beats(&[8, 11, 14, 17, 20]));
    assert_eq!(targets(&delivered, 1, four), beats(&[8, 12, 16, 20]));
}

#[kithara::test]
fn sampler_bindings_remain_independent() {
    let (mut state, bus, mut events) = session();
    let first = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(1.0, &[(0.0, 60, 1)], &[binding(1, 0)], 4.0, &bus),
    );
    let second = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(1.0, &[(0.25, 62, 1)], &[binding(2, 0)], 4.0, &bus),
    );
    let third = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(2.0, &[(0.5, 64, 1)], &[binding(2, 0)], 4.0, &bus),
    );
    let before = run(&mut state, 1, 250);

    assert!(
        before
            .iter()
            .all(|(destination, event)| match *destination {
                1 => event.id.cycle == first,
                2 => matches!(event.id.cycle, cycle if cycle == second || cycle == third),
                _ => false,
            })
    );

    begin_pass_at(&mut state, block_frame(251));
    state
        .apply_cycle(replace(first, CycleRevision::first(), 1.0, &bus))
        .expect("invariant: the owner takes the replace");
    assert!(matches!(
        next(&mut events),
        CycleEvent::Admitted { seq: Some(_) }
    ));
    let after = run(&mut state, 251, 100);

    assert_eq!(settled(&mut events), Ok(SessionFrame::new(252 * 480)));
    assert!(
        after
            .iter()
            .filter(|(destination, _)| *destination == 1)
            .all(|(_, event)| event.id.revision.get() == 2)
    );
    assert_eq!(
        targets(&after, 2, second),
        vec![SessionFrame::new(126_000), SessionFrame::new(150_000)]
    );
    assert_eq!(targets(&after, 2, third), vec![SessionFrame::new(156_000)]);

    begin_pass_at(&mut state, block_frame(351));
    state
        .apply_cycle(request(
            CycleEdit::Clear {
                cycle: first,
                expected: second_revision(),
            },
            &bus,
        ))
        .expect("invariant: the owner takes the clear");
    let tail = run(&mut state, 351, 100);

    assert_eq!(
        settled(&mut events),
        Ok(SessionFrame::new(block_frame(352)))
    );
    assert!(targets(&tail, 1, first).is_empty());
    assert_eq!(targets(&tail, 2, second).len(), 2);
    assert_eq!(targets(&tail, 2, third).len(), 1);
}

#[kithara::test]
fn projection_is_partition_invariant() {
    fn partition(frames: usize) -> Vec<SessionFrame> {
        let (mut state, bus, mut events) = session();
        let cycle = admit(
            &mut state,
            &mut events,
            block_frame(1),
            install(
                4.0,
                &[(0.0, 60, 1), (0.5, 62, 2), (1.25, 64, 3)],
                &[binding(1, 0)],
                4.0,
                &bus,
            ),
        );
        begin_pass_at(&mut state, block_frame(1));
        state
            .exec(
                HostSettingsChange::Tempo(tempo(150.0)),
                at(300_000),
                &mut (),
            )
            .expect("invariant: the tempo step is admissible");
        let mut clock = block_frame(1);
        let mut delivered = Vec::new();
        while clock < 960_000 {
            block(&mut state, clock, frames);
            let (_, scheduled) = received(&mut state, 1);
            delivered.extend(scheduled);
            clock += i64::try_from(frames).expect("invariant: the block size fits an i64");
        }
        delivered
            .into_iter()
            .filter(|event| {
                event.id.cycle == cycle && event.target_frame < SessionFrame::new(960_000)
            })
            .map(|event| event.target_frame)
            .collect()
    }

    let reference = partition(BLOCK);
    let mut law = TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::default(),
            tempo: tempo(120.0),
        },
        NonZeroU16::new(4).expect("invariant: four beats per bar"),
        NonZeroU32::new(48_000).expect("invariant: the fixture rate"),
    );
    law.push(SessionFrame::new(300_000), tempo(150.0))
        .expect("invariant: the step frame is free");
    let mut expected = Vec::new();
    for period in 0..40_i32 {
        for offset in [0.0, 0.5, 1.25] {
            let beat = SessionBeat::new(4.0 + 4.0 * f64::from(period) + offset)
                .expect("invariant: the beat is finite");
            if let Some(frame) = law.try_frame_at(beat)
                && frame < SessionFrame::new(960_000)
            {
                expected.push(frame);
            }
        }
    }

    assert!(reference.len() >= 27);
    assert_eq!(reference, expected);
    for frames in [64, 128, 1024] {
        assert_eq!(partition(frames), reference);
    }
}

#[kithara::test]
fn committed_and_withdrawn_lookahead() {
    let (mut state, bus, mut events) = session();
    let cycle = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(
            1.0,
            &[(0.0, 60, 1)],
            &[binding(1, 0), binding(2, 2048)],
            4.0,
            &bus,
        ),
    );
    let delivered = run(&mut state, 1, 250);
    let plain = targets(&delivered, 1, cycle);
    let leaded = targets(&delivered, 2, cycle);

    assert_eq!(&leaded[..plain.len()], plain);
    assert!(
        delivered
            .iter()
            .filter(|(destination, _)| *destination == 2)
            .all(|(_, event)| {
                i64::from(event.dispatch_frame) == i64::from(event.target_frame) - 2048
            })
    );

    let now = block_frame(251);
    begin_pass_at(&mut state, now);
    assert!(state.check_when(at(now + 480)).is_ok());
    assert!(
        state
            .exec(
                HostSettingsChange::Tempo(tempo(140.0)),
                at(now + 480 + 2047),
                &mut ()
            )
            .is_err()
    );
    assert!(
        state
            .exec(
                HostSettingsChange::Tempo(tempo(140.0)),
                at(now + 480 + 2048),
                &mut ()
            )
            .is_ok()
    );
    state
        .channel
        .as_mut()
        .expect("invariant: the owner holds the root channel")
        .send(
            When::At(SessionFrame::new(now + 1020)),
            Batch {
                basis: Vec::new(),
                commands: vec![HostPart::Settings(HostSettingsChange::Tempo(tempo(110.0)))],
            },
        )
        .expect("invariant: the root channel takes the step");
    block(&mut state, now, BLOCK);
    begin_pass_at(&mut state, now + 480);

    assert_eq!(faulted(&mut events), CycleFault::SealedTempo);
    state
        .apply_cycle(replace(cycle, CycleRevision::first(), 1.0, &bus))
        .expect("invariant: the owner takes the replace");
    assert_eq!(refused(&mut events), CycleReject::Unknown);
}

#[kithara::test]
fn stalled_owner_matches_serviced_run() {
    let (mut serviced, bus, mut events) = session();
    let cycle = admit(
        &mut serviced,
        &mut events,
        block_frame(1),
        install(
            1.0,
            &[(0.0, 60, 1), (0.5, 62, 2)],
            &[binding(1, 0)],
            4.0,
            &bus,
        ),
    );
    let expected = targets(&run(&mut serviced, 1, 600), 1, cycle);
    let (mut stalled, other, mut other_events) = session();
    admit(
        &mut stalled,
        &mut other_events,
        block_frame(1),
        install(
            1.0,
            &[(0.0, 60, 1), (0.5, 62, 2)],
            &[binding(1, 0)],
            4.0,
            &other,
        ),
    );
    publish(&mut stalled);
    let mut actual = Vec::new();
    for index in 1..601 {
        process_transport(&proc_info_at(block_frame(index)), proc_store(&mut stalled))
            .expect("invariant: the transport renders the block");
        let (_, scheduled) = received(&mut stalled, 1);
        actual.extend(scheduled);
    }
    let lattice = (0..8)
        .flat_map(|period| {
            [
                SessionFrame::new((4 + period) * BEAT),
                SessionFrame::new((4 + period) * BEAT + BEAT / 2),
            ]
        })
        .collect::<Vec<_>>();

    assert_eq!(
        actual
            .iter()
            .map(|event| event.target_frame)
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(expected, lattice);
}

#[kithara::test]
fn atomic_swap_fences_leaded_events() {
    let (mut state, bus, mut events) = session();
    let cycle = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(1.0, &[(0.0, 60, 1)], &[binding(1, 480)], 4.0, &bus),
    );
    run(&mut state, 1, 297);
    let now = block_frame(298);
    begin_pass_at(&mut state, now);
    state
        .apply_cycle(replace(cycle, CycleRevision::first(), 1.0, &bus))
        .expect("invariant: the owner takes the replace");
    let fence = SessionFrame::new(6 * BEAT);

    block(&mut state, now, BLOCK);
    let (releases, scheduled) = received(&mut state, 1);
    assert!(releases.is_empty());
    assert!(scheduled.iter().all(|event| event.target_frame < fence));

    block(&mut state, now + 480, BLOCK);
    let (releases, scheduled) = received(&mut state, 1);
    assert_eq!(
        releases,
        vec![ReleaseScope {
            cycle,
            revision: CycleRevision::first(),
            generation: 1,
            epoch: SessionEpoch::new(0),
            frame: fence,
        }]
    );
    assert!(!scheduled.is_empty());
    assert!(
        scheduled
            .iter()
            .all(|event| event.id.revision.get() == 2 && event.target_frame >= fence)
    );
    assert!(
        scheduled.iter().all(|event| {
            i64::from(event.dispatch_frame) == i64::from(event.target_frame) - 480
        })
    );
    assert_eq!(settled(&mut events), Ok(fence));
}

#[kithara::test]
fn lifecycle_fence_wins_same_frame() {
    let (mut state, bus, mut events) = session();
    let cleared = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(1.0, &[(0.0, 60, 1)], &[binding(1, 0)], 4.0, &bus),
    );
    let running_cycle = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(1.0, &[(0.0, 62, 1)], &[binding(2, 0)], 4.0, &bus),
    );
    run(&mut state, 1, 248);
    begin_pass_at(&mut state, block_frame(249));
    state
        .apply_cycle(request(
            CycleEdit::Clear {
                cycle: cleared,
                expected: CycleRevision::first(),
            },
            &bus,
        ))
        .expect("invariant: the owner takes the clear");
    let fence = SessionFrame::new(5 * BEAT);
    block(&mut state, block_frame(249), BLOCK);
    block(&mut state, 5 * BEAT, BLOCK);
    let (releases, scheduled) = received(&mut state, 1);

    assert_eq!(
        releases,
        vec![ReleaseScope {
            cycle: cleared,
            revision: CycleRevision::first(),
            generation: 1,
            epoch: SessionEpoch::new(0),
            frame: fence,
        }]
    );
    assert!(scheduled.is_empty());
    assert_eq!(settled(&mut events), Ok(fence));

    restart_axis(&mut state);
    block(&mut state, block_frame(250), BLOCK);
    begin_pass_at(&mut state, block_frame(251));

    assert_eq!(received(&mut state, 2).0.len(), 1);
    assert_eq!(faulted(&mut events), CycleFault::AxisRestarted);
    state
        .apply_cycle(replace(running_cycle, CycleRevision::first(), 1.0, &bus))
        .expect("invariant: the owner takes the replace");
    assert_eq!(refused(&mut events), CycleReject::Unknown);
}

#[kithara::test]
fn pause_resumes_next_unplayed() {
    let (mut state, bus, mut events) = session();
    let cycle = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(
            1.0,
            &[(0.0, 60, 1), (0.5, 62, 2)],
            &[binding(1, 0)],
            4.0,
            &bus,
        ),
    );
    run(&mut state, 1, 298);
    begin_pass_at(&mut state, block_frame(299));
    state
        .apply_cycle(request(
            CycleEdit::Pause {
                cycle,
                expected: CycleRevision::first(),
            },
            &bus,
        ))
        .expect("invariant: the owner takes the pause");
    block(&mut state, block_frame(299), BLOCK);
    block(&mut state, 6 * BEAT, BLOCK);
    let paused = run(&mut state, 301, 300);

    assert_eq!(settled(&mut events), Ok(SessionFrame::new(6 * BEAT)));
    assert!(targets(&paused, 1, cycle).is_empty());

    begin_pass_at(&mut state, block_frame(601));
    state
        .apply_cycle(replace(cycle, CycleRevision::first(), 1.0, &bus))
        .expect("invariant: the owner takes the request");
    assert_eq!(refused(&mut events), CycleReject::Paused);
    state
        .apply_cycle(request(
            CycleEdit::Resume {
                cycle,
                expected: CycleRevision::first(),
            },
            &bus,
        ))
        .expect("invariant: the owner takes the resume");
    block(&mut state, block_frame(601), BLOCK);
    block(&mut state, block_frame(602), BLOCK);
    let resumed = targets(&run(&mut state, 603, 60), 1, cycle);
    let anchor = SessionFrame::new(block_frame(602));

    assert_eq!(settled(&mut events), Ok(anchor));
    assert_eq!(resumed.first().copied(), Some(SessionFrame::new(300_000)));
    assert!(resumed.iter().all(|target| *target >= anchor));
}

#[kithara::test]
fn rejected_edit_preserves_active_bank() {
    let (mut state, bus, mut events) = session();
    let cycle = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(1.0, &[(0.0, 60, 1)], &[binding(1, 0)], 4.0, &bus),
    );
    run(&mut state, 1, 250);
    begin_pass_at(&mut state, block_frame(251));
    let edits = [
        replace(cycle, CycleRevision::first(), 2.0, &bus),
        replace(cycle, second_revision(), 1.0, &bus),
        replace(CycleId::new(99), CycleRevision::first(), 1.0, &bus),
        request(
            CycleEdit::Clear {
                cycle: CycleId::new(99),
                expected: CycleRevision::first(),
            },
            &bus,
        ),
    ];
    for edit in edits {
        state
            .apply_cycle(edit)
            .expect("invariant: the owner takes the request");
    }
    let tail = run(&mut state, 251, 250);

    assert_eq!(refused(&mut events), CycleReject::PeriodChanged);
    assert_eq!(refused(&mut events), CycleReject::StaleRevision);
    assert_eq!(refused(&mut events), CycleReject::Unknown);
    assert_eq!(refused(&mut events), CycleReject::Unknown);
    assert_eq!(targets(&tail, 1, cycle), beats(&[6, 7, 8, 9, 10]));
}

#[kithara::test]
fn one_pending_edit_and_one_terminal_result() {
    let (mut state, bus, mut events) = session();
    let cycle = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(1.0, &[(0.0, 60, 1)], &[binding(1, 0)], 4.0, &bus),
    );
    run(&mut state, 1, 250);
    begin_pass_at(&mut state, block_frame(251));
    let pause = || {
        request(
            CycleEdit::Pause {
                cycle,
                expected: CycleRevision::first(),
            },
            &bus,
        )
    };
    state
        .apply_cycle(pause())
        .expect("invariant: the owner takes the pause");
    assert!(matches!(
        next(&mut events),
        CycleEvent::Admitted { seq: Some(_) }
    ));
    state
        .apply_cycle(pause())
        .expect("invariant: the owner takes the pause");
    let paused = run(&mut state, 251, 100);

    assert_eq!(refused(&mut events), CycleReject::Busy);
    assert_eq!(
        settled(&mut events),
        Ok(SessionFrame::new(block_frame(252)))
    );
    assert!(targets(&paused, 1, cycle).is_empty());
    let again = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|envelope| matches!(envelope.event, CycleEvent::Settled { .. }))
        .count();
    assert_eq!(again, 0);
}

#[kithara::test]
fn midi_only_wakes_and_releases_output() {
    let mut state = owned_session();
    let bus = EventBus::new(256);
    let mut events = bus.subscribe::<CycleEvent>();
    state
        .apply_cycle(install(1.0, &[(0.0, 60, 1)], &[binding(1, 0)], 4.0, &bus))
        .expect("invariant: the owner takes the request");
    assert!(matches!(
        next(&mut events),
        CycleEvent::Admitted { seq: None }
    ));

    assert_eq!(state.cycles.demand(), 1);
    render(&mut state, 0).expect("invariant: the first block renders");
    begin_pass_at(&mut state, block_frame(1));
    begin_pass_at(&mut state, block_frame(2));
    let cycle = match next(&mut events) {
        CycleEvent::Admitted {
            cycle,
            seq: Some(_),
        } => cycle,
        event => panic!("the owner resolves the launch, not {event:?}"),
    };
    let delivered = run(&mut state, 2, 300);

    assert_eq!(delivered.len(), 3);
    assert!(running(&mut state));
    assert_eq!(state.cycles.tempo_lead(), 0);
    assert!(!state.stream_activity.continuous);
    begin_pass_at(&mut state, block_frame(302));
    assert!(
        state
            .exec(
                HostSettingsChange::Tempo(tempo(128.0)),
                at(block_frame(303)),
                &mut ()
            )
            .is_ok()
    );
    state
        .apply_cycle(request(
            CycleEdit::Clear {
                cycle,
                expected: CycleRevision::first(),
            },
            &bus,
        ))
        .expect("invariant: the owner takes the clear");
    run(&mut state, 303, 3);

    assert_eq!(
        settled(&mut events),
        Ok(SessionFrame::new(block_frame(303)))
    );
    assert_eq!(state.cycles.demand(), 0);
    assert!(!running(&mut state));
}

#[kithara::test]
fn undrained_receipts_preserve_running_cycles() {
    let (mut state, bus, mut events) = session();
    let cycle = admit(
        &mut state,
        &mut events,
        block_frame(1),
        install(1.0, &[(0.0, 60, 1)], &[binding(1, 0)], 4.0, &bus),
    );
    publish(&mut state);
    let mut actual = Vec::new();
    for index in 1..301 {
        process_transport(&proc_info_at(block_frame(index)), proc_store(&mut state))
            .expect("invariant: the transport renders the block");
        let (_, scheduled) = received(&mut state, 1);
        actual.extend(scheduled);
    }
    begin_pass_at(&mut state, block_frame(301));
    state
        .apply_cycle(replace(cycle, CycleRevision::first(), 1.0, &bus))
        .expect("invariant: the owner takes the request");

    assert_eq!(actual.len(), 3);
    assert_eq!(refused(&mut events), CycleReject::Busy);
    settle_root_receipts(&mut state);
    assert_eq!(settled(&mut events), Ok(SessionFrame::new(4 * BEAT)));
    state
        .apply_cycle(replace(cycle, CycleRevision::first(), 1.0, &bus))
        .expect("invariant: the owner takes the request");
    assert!(matches!(
        next(&mut events),
        CycleEvent::Admitted { seq: Some(_) }
    ));
}

#[kithara::test]
fn bounded_projection_under_full_load() {
    let (mut state, _bus, _events) = session();
    begin_pass_at(&mut state, block_frame(1));
    let fastest = Tempo::new(1000.0).expect("invariant: 1000 bpm is the greatest tempo");
    state
        .exec(HostSettingsChange::Tempo(fastest), at(24_000), &mut ())
        .expect("invariant: the tempo step is admissible");
    let notes = (1..=128_u16)
        .map(|index| (f64::from(index - 1) * 0.0002, 60, index))
        .collect::<Vec<_>>();
    let snapshot = snapshot(1.0 / 32.0, &notes);
    let header = EditHeader {
        operation: Operation::Install,
        cycle: CycleId::new(77),
        generation: 5,
        epoch: SessionEpoch::new(0),
        revision: CycleRevision::first(),
        target: SessionFrame::new(96_000),
        period: 1.0 / 32.0,
        origin: 26.0,
        events: 128,
        bindings: 1,
    };
    state
        .channel
        .as_mut()
        .expect("invariant: the owner holds the root channel")
        .send(
            When::At(SessionFrame::new(96_000)),
            encode(header, Some(&snapshot), &[binding(1, 2048)]),
        )
        .expect("invariant: the root channel takes the batch");
    let mut delivered = 0;
    let mut fault = None;
    for index in 1..=201 {
        publish(&mut state);
        process_transport(&proc_info_at(block_frame(index)), proc_store(&mut state))
            .expect("invariant: the transport renders the block");
        let (_, scheduled) = received(&mut state, 1);
        delivered += scheduled.len();
        if fault.is_none() {
            fault = state
                .cycle_observation
                .as_mut()
                .expect("invariant: the owner holds the cycle observation")
                .read()
                .summaries()
                .iter()
                .find_map(|summary| summary.last_fault);
        }
    }

    assert_eq!(delivered, 0);
    assert_eq!(fault, Some(CycleFault::Capacity));
}

#[kithara::test]
fn inactive_cycle_path_is_bit_identical() {
    fn script(cycled: bool) -> (Vec<SessionBeat>, Vec<Vec<SessionAnchor>>) {
        let (mut state, bus, mut events) = session();
        if cycled {
            admit(
                &mut state,
                &mut events,
                block_frame(1),
                install(1.0, &[(0.0, 60, 1)], &[binding(1, 0)], 4.0, &bus),
            );
        }
        let mut positions = Vec::new();
        let mut laws = Vec::new();
        for index in 1..=400 {
            if index == 100 || index == 200 {
                begin_pass_at(&mut state, block_frame(index));
                let bpm = if index == 100 { 150.0 } else { 128.0 };
                state
                    .exec(
                        HostSettingsChange::Tempo(tempo(bpm)),
                        at(block_frame(index + 1)),
                        &mut (),
                    )
                    .expect("invariant: the tempo step is admissible");
            }
            block(&mut state, block_frame(index), BLOCK);
            let snapshot = state
                .transport_observation
                .as_mut()
                .expect("invariant: the owner holds the transport observation")
                .read()
                .snapshot()
                .expect("invariant: the transport publishes a snapshot");
            positions.push(snapshot.position());
            laws.push(
                read_render_context(proc_store(&mut state), &proc_info_at(block_frame(index)))
                    .expect("invariant: the render context is valid")
                    .tempos()
                    .to_vec(),
            );
        }
        (positions, laws)
    }

    assert_eq!(script(true), script(false));
}
