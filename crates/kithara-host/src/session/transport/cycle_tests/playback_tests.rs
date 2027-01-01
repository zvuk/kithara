use std::{
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_command::{Batch, Port, Publication, PublicationState, ScopedSender, When};
use kithara_events::{EventBus as Bus, EventReceiver};
use kithara_render::bridge::DeckProtocol;
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_sync::{SessionBeat, TempoTrajectory};
use kithara_test_utils::{bufpool::TestPools, kithara};
use kithara_warp::BeatGridId;

use super::super::{
    TransportObservation,
    node::SessionTransportProcessor,
    observe_commits,
    process::{TransportState, process_transport},
    tests::{
        at, begin_pass_at, block_frame as bf, owned_session, proc_extra_for, proc_info_at,
        proc_store, process_node, publish, render, restart_axis, send_tempo, tempo,
    },
};
use crate::{
    BeatCycle, Binding, CycleEdit, CycleEvent,
    CycleEvent::Admitted,
    CycleFault, CycleId, CycleReject, CycleRequest, CycleRevision as Revision, CycleSnapshot,
    DestinationId, EventBatch, EventSink, HostSettingsChange, HostSettingsExec, MusicalEvent,
    NoteId, ReleaseScope, ScheduledEvent, TimedEvent,
    api::Tempo,
    consts::TRANSPORT_BLOCK_FRAMES as BLOCK,
    open_cycle_block,
    session::{
        cycle::{
            command::{EditHeader, Operation, encode},
            tests::{note_on, session_trajectory as law},
        },
        graph,
        queue::{HostPart, HostProtocol, settle_root_receipts},
        state::SessionState,
    },
};

const BEAT: i64 = 24_000;
pub(super) const NOTE: &[(f64, u8, u16)] = &[(0.0, 60, 1)];
const OTHER: &[(f64, u8, u16)] = &[(0.0, 62, 1)];
pub(super) const A: Route = (1, 0);
const B: Route = (2, 0);
pub(super) const LEAD: Route = (2, 2048);

pub(super) type Session = SessionState<(), TestPools>;
type Events = EventReceiver<CycleEvent>;
type Route = (u16, u32);
type Settlement = Result<SessionFrame, CycleReject>;
type Hit = (Route, ScheduledEvent);

pub(super) fn bind(lead: Route) -> Binding {
    Binding::new(DestinationId::new(lead.0), lead.1)
}

fn chord(size: u16) -> Vec<(f64, u8, u16)> {
    (1..=size).map(|id| (0.0, 60, id)).collect()
}

fn snap(period: f64, notes: &[(f64, u8, u16)]) -> CycleSnapshot {
    let notes: Vec<TimedEvent> = notes
        .iter()
        .map(|&(offset, note, id)| note_on(offset, note, NoteId::new(id)))
        .collect();
    CycleSnapshot::compile(period, &notes).expect("invariant: the snapshot compiles")
}

pub(super) fn channel(state: &mut Session) -> &mut ScopedSender<HostProtocol, DeckProtocol> {
    state.channel.as_mut().expect("owner channel")
}

fn req(edit: CycleEdit, bus: &Bus) -> CycleRequest {
    CycleRequest::new(edit, Bus::clone(bus))
}

fn ins((period, notes, leads, origin): Spec<'_>, bus: &Bus) -> CycleRequest {
    let edit = CycleEdit::Install {
        snapshot: snap(period, notes),
        bindings: leads.iter().copied().map(bind).collect(),
        origin,
        grid: None,
    };
    req(edit, bus)
}

pub(super) fn replace(cycle: CycleId, expected: Revision, period: f64, bus: &Bus) -> CycleRequest {
    let edit = CycleEdit::Replace {
        cycle,
        expected,
        snapshot: snap(period, &[(0.0, 61, 1)]),
    };
    req(edit, bus)
}

fn later() -> Revision {
    rev().checked_next().expect("second revision")
}

pub(super) fn ses() -> (Session, Bus, Events) {
    let mut state = owned_session();
    render(&mut state, 0).expect("invariant: the first block renders");
    let bus = Bus::new(256);
    (state, Bus::clone(&bus), bus.subscribe::<CycleEvent>())
}

pub(super) fn take(events: &mut Events) -> Vec<CycleEvent> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|envelope| envelope.event)
        .collect()
}

pub(super) fn settled_all(events: &[CycleEvent], id: CycleId) -> Vec<Settlement> {
    events
        .iter()
        .filter_map(|event| match event {
            CycleEvent::Settled { cycle, outcome, .. } if *cycle == id => Some(*outcome),
            _ => None,
        })
        .collect()
}

fn settled(events: &[CycleEvent], cycle: CycleId) -> Option<Settlement> {
    settled_all(events, cycle).pop()
}

fn refused(events: &[CycleEvent]) -> Vec<CycleReject> {
    events
        .iter()
        .filter_map(|event| match event {
            CycleEvent::Refused { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect()
}

pub(super) fn faulted(events: &[CycleEvent], id: CycleId) -> Option<CycleFault> {
    events.iter().find_map(|event| match event {
        CycleEvent::Faulted { cycle, fault, .. } if *cycle == id => Some(*fault),
        _ => None,
    })
}

pub(super) fn admit(state: &mut Session, now: i64, request: CycleRequest) {
    begin_pass_at(state, now);
    state.apply_cycle(request).expect("owner accepts request");
}

pub(super) type Spec<'spec> = (f64, &'spec [(f64, u8, u16)], &'spec [Route], f64);

pub(super) fn rev() -> Revision {
    Revision::first()
}

pub(super) fn step(bpm: f64) -> HostSettingsChange {
    HostSettingsChange::Tempo(tempo(bpm))
}

pub(super) fn clear(cycle: CycleId, expected: Revision, bus: &Bus) -> CycleRequest {
    req(CycleEdit::Clear { cycle, expected }, bus)
}

fn pause(cycle: CycleId, expected: Revision, bus: &Bus) -> CycleRequest {
    req(CycleEdit::Pause { cycle, expected }, bus)
}

fn resume(cycle: CycleId, expected: Revision, bus: &Bus) -> CycleRequest {
    req(CycleEdit::Resume { cycle, expected }, bus)
}

pub(in crate::session) fn wake_requests(bus: &Bus) -> [(CycleEvent, CycleRequest); 2] {
    let id = CycleId::new(1);
    let refusal = |cycle| CycleEvent::Refused {
        cycle,
        reason: CycleReject::Refused,
    };
    [
        (refusal(None), ins((1.0, NOTE, &[A], 4.0), bus)),
        (refusal(Some(id)), resume(id, rev(), bus)),
    ]
}

pub(super) fn launch(state: &mut Session, rx: &mut Events, bus: &Bus, spec: Spec<'_>) -> CycleId {
    let now = state
        .iteration_clock
        .map_or_else(|| bf(1), |pass| pass.now.into());
    admit(state, now, ins(spec, bus));
    match take(rx).as_slice() {
        [Admitted { cycle, seq }] if seq.is_some() => *cycle,
        events => panic!("expected one timed admission, got {events:?}"),
    }
}

fn blk(state: &mut Session, clock: i64) {
    begin_pass_at(state, clock);
    render(state, clock).expect("invariant: the block renders");
}

fn render_at(state: &mut Session, index: usize) {
    let info = proc_info_at(bf(index));
    process_transport(&info, proc_store(state)).expect("invariant: the block renders");
}

#[derive(Default)]
struct Capture {
    scheduled: Vec<ScheduledEvent>,
    releases: Vec<ReleaseScope>,
}

impl EventSink<MusicalEvent> for Capture {
    fn handle_batch(&mut self, batch: EventBatch<'_>) {
        self.release_revisions(batch.releases);
        self.scheduled.extend_from_slice(batch.scheduled);
    }

    fn release_revisions(&mut self, releases: &[ReleaseScope]) {
        self.releases.extend_from_slice(releases);
    }
}

fn batch(state: &mut Session, clock: i64, lead: Route) -> Capture {
    let mut capture = Capture::default();
    if let Some(block) = open_cycle_block(proc_store(state), &proc_info_at(clock)) {
        BeatCycle::new(bind(lead)).deliver(&block, &mut capture);
    }
    capture
}

fn got(state: &mut Session, clock: i64, lead: Route) -> Vec<ScheduledEvent> {
    batch(state, clock, lead).scheduled
}

pub(super) fn fences(state: &mut Session, clock: i64, lead: Route) -> Vec<ReleaseScope> {
    batch(state, clock, lead).releases
}

pub(super) fn running(state: &mut Session) -> bool {
    proc_store(state)
        .try_get::<TransportState>()
        .is_some_and(|transport| !transport.cycles().quiescent())
}

pub(super) fn run(state: &mut Session, first: usize, blocks: usize, leads: &[Route]) -> Vec<Hit> {
    let mut hits = Vec::new();
    for index in first..first + blocks {
        blk(state, bf(index));
        for &lead in leads {
            let events = got(state, bf(index), lead);
            hits.extend(events.into_iter().map(|event| (lead, event)));
        }
    }
    hits
}

pub(super) fn hit(hits: &[Hit], lead: Route, cycle: CycleId) -> Vec<SessionFrame> {
    hits.iter()
        .filter(|(bound, event)| *bound == lead && event.id.cycle == cycle)
        .map(|(_, event)| event.target_frame)
        .collect()
}

fn beats(values: &[i64]) -> Vec<SessionFrame> {
    values.iter().map(|&beat| frame(beat * BEAT)).collect()
}

pub(super) fn frame(value: i64) -> SessionFrame {
    SessionFrame::new(value)
}

pub(super) fn scope(cycle: CycleId, revision: Revision, at: SessionFrame) -> ReleaseScope {
    ReleaseScope {
        cycle,
        revision,
        generation: 1,
        epoch: SessionEpoch::new(0),
        frame: at,
    }
}

fn frame_of(law: &TempoTrajectory, beat: f64) -> SessionFrame {
    let beat = SessionBeat::new(beat).expect("invariant: the beat is finite");
    law.try_frame_at(beat)
        .expect("invariant: the lattice beat is representable")
}

#[kithara::test]
fn common_launch_three_and_four() {
    let (mut state, bus, mut events) = ses();
    let three = launch(&mut state, &mut events, &bus, (3.0, NOTE, &[A], 8.0));
    let four = launch(&mut state, &mut events, &bus, (4.0, OTHER, &[A, B], 8.0));
    let hits = run(&mut state, 1, 1000, &[A, B]);
    let events = take(&mut events);

    assert_eq!(settled(&events, three), Some(Ok(frame(8 * BEAT))));
    assert_eq!(settled(&events, four), Some(Ok(frame(8 * BEAT))));
    assert_eq!(hit(&hits, A, three), beats(&[8, 11, 14, 17, 20]));
    assert_eq!(hit(&hits, A, four), beats(&[8, 12, 16, 20]));
    assert_eq!(hit(&hits, B, four), beats(&[8, 12, 16, 20]));
}

#[kithara::test]
fn sampler_bindings_remain_independent() {
    const OFF: &[(f64, u8, u16)] = &[(0.25, 62, 1)];
    const HALF: &[(f64, u8, u16)] = &[(0.5, 64, 1)];

    let (mut state, bus, mut events) = ses();
    let first_cycle = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[A], 4.0));
    let second = launch(&mut state, &mut events, &bus, (1.0, OFF, &[B], 4.0));
    let third = launch(&mut state, &mut events, &bus, (2.0, HALF, &[B], 4.0));
    let before = run(&mut state, 1, 250, &[A, B]);
    let swap = replace(first_cycle, rev(), 1.0, &bus);
    admit(&mut state, bf(251), swap);
    let after = run(&mut state, 251, 100, &[A, B]);
    let foreign = CycleId::new(99);
    let edits = [
        replace(first_cycle, later(), 2.0, &bus),
        replace(first_cycle, rev(), 1.0, &bus),
        replace(foreign, rev(), 1.0, &bus),
        clear(foreign, rev(), &bus),
    ];
    for edit in edits {
        admit(&mut state, bf(351), edit);
    }
    admit(&mut state, bf(351), clear(first_cycle, later(), &bus));
    let tail = run(&mut state, 351, 100, &[A, B]);
    let kept = run(&mut state, 451, 100, &[A, B]);
    let events = take(&mut events);

    assert!(hit(&before, A, second).is_empty() && hit(&before, B, first_cycle).is_empty());
    let settled_first = vec![Ok(frame(96_000)), Ok(frame(120_960)), Ok(frame(168_960))];
    assert_eq!(settled_all(&events, first_cycle), settled_first);
    let fresh = after
        .iter()
        .filter(|(lead, _)| *lead == A)
        .all(|(_, e)| e.id.revision == later());
    assert!(fresh);
    assert_eq!(hit(&after, B, second), vec![frame(126_000), frame(150_000)]);
    assert_eq!(hit(&after, B, third), vec![frame(156_000)]);
    assert!(hit(&tail, A, first_cycle).is_empty());
    let refusals = [
        CycleReject::PeriodChanged,
        CycleReject::StaleRevision,
        CycleReject::Unknown,
        CycleReject::Unknown,
    ];
    assert_eq!(refused(&events), refusals);
    assert_eq!(hit(&kept, B, second), vec![frame(222_000), frame(246_000)]);
    assert_eq!(hit(&kept, B, third), vec![frame(252_000)]);
}

#[kithara::test]
fn projection_is_partition_invariant() {
    let hits = |blocks: usize, lead: Route| -> Vec<(SessionFrame, SessionFrame)> {
        let (mut state, bus, mut events) = ses();
        let notes = &[(0.0, 60, 1), (0.5, 62, 2), (1.25, 64, 3)];
        let cycle = launch(&mut state, &mut events, &bus, (4.0, notes, &[lead], 4.0));
        begin_pass_at(&mut state, bf(1));
        state
            .exec(step(150.0), at(300_000), &mut ())
            .expect("invariant: step admitted");
        publish(&mut state);
        let mut clock = bf(1);
        let mut all: Vec<ScheduledEvent> = Vec::new();
        while clock < 960_000 {
            let mut info = proc_info_at(clock);
            info.frames = blocks;
            let store = proc_store(&mut state);
            process_transport(&info, store).expect("invariant: the block renders");
            if let Some(block) = open_cycle_block(store, &info) {
                all.extend_from_slice(block.batch(bind(lead)).scheduled);
            }
            clock += i64::try_from(blocks).expect("invariant: block size fits an i64");
        }
        all.retain(|event| event.id.cycle == cycle && event.target_frame < frame(960_000));
        all.into_iter()
            .map(|event| (event.target_frame, event.dispatch_frame))
            .collect()
    };
    let mut law = law();
    law.push(frame(300_000), tempo(150.0))
        .expect("invariant: step frame free");

    for lead in [0, 2048] {
        let reference = hits(BLOCK, (1, lead));
        let mut expected = Vec::new();
        for period in 0..12_u32 {
            for offset in [0.0, 0.5, 1.25] {
                let target = frame_of(&law, 4.0 + 4.0 * f64::from(period) + offset);
                if target < frame(960_000) {
                    expected.push((target, frame(i64::from(target) - i64::from(lead))));
                }
            }
        }
        assert_eq!(reference, expected);
        for blocks in [64, 128, 512, 1024] {
            assert_eq!(hits(blocks, (1, lead)), reference);
        }
    }
}

pub(super) fn root_batch(commands: Vec<HostPart>) -> Batch<HostProtocol> {
    Batch {
        commands,
        basis: Vec::new(),
    }
}

fn proposal(state: &mut Session, bpm: f64, staged: bool) -> Publication {
    let (decision, votes) = Publication::new(NonZeroUsize::MIN);
    let part = HostPart::TempoProposal {
        value: tempo(bpm),
        epoch: SessionEpoch::new(0),
    };
    let batch = root_batch(vec![part]);
    let queue = channel(state);
    let (_, reserved) = queue.reserve_root(batch).expect("proposal capacity");
    if staged {
        let vote = votes.into_iter().next().expect("invariant: one vote");
        queue
            .propose_root(reserved, frame(bf(251) + 1_000), vote)
            .expect("invariant: proposal staged");
    } else {
        queue.cancel_root(reserved);
    }
    decision
}

pub(super) fn raw_step(state: &mut Session, bpm: f64, at: i64) {
    let batch = root_batch(vec![HostPart::Settings(step(bpm))]);
    channel(state)
        .send(When::At(frame(at)), batch)
        .expect("tempo step");
}

#[kithara::test]
fn committed_and_withdrawn_lookahead() {
    let (mut state, bus, mut events) = ses();
    let cycle = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[A, LEAD], 4.0));
    let hits = run(&mut state, 1, 250, &[A, LEAD]);
    let plain = hit(&hits, A, cycle);
    let leaded = hit(&hits, LEAD, cycle);
    let now = bf(251);
    begin_pass_at(&mut state, now);
    assert!(state.check_when(at(now + 480)).is_ok());
    assert!(state.exec(step(140.0), at(now + 2_527), &mut ()).is_err());
    assert!(state.exec(step(140.0), at(now + 2_528), &mut ()).is_ok());
    let mut undecided = proposal(&mut state, 90.0, true);
    blk(&mut state, now);
    assert_eq!(undecided.publish(), Err(PublicationState::Aborted));
    let withdrawn = proposal(&mut state, 60.0, false);
    let settled_hits = run(&mut state, 252, 248, &[A, LEAD]);
    let mut law = law();
    law.push(frame(now + 2_528), tempo(140.0))
        .expect("invariant: step frame free");

    assert_eq!(&leaded[..plain.len()], plain);
    assert_ne!(withdrawn.state(), PublicationState::Published);
    for beat in [6.0, 7.0, 8.0, 9.0] {
        let target = frame_of(&law, beat);
        let plain_hit = settled_hits
            .iter()
            .any(|(lead, e)| *lead == A && e.target_frame == target);
        assert!(plain_hit, "beat {beat} follows the committed law");
    }
    let mut leaded_hits = settled_hits.iter().filter(|(lead, _)| *lead == LEAD);
    assert!(
        leaded_hits.all(|(_, e)| i64::from(e.dispatch_frame) == i64::from(e.target_frame) - 2048)
    );

    let now = bf(500);
    blk(&mut state, now);
    raw_step(&mut state, 110.0, now + 600);
    run(&mut state, 501, 2, &[A, LEAD]);
    admit(&mut state, bf(503), replace(cycle, rev(), 1.0, &bus));
    let events = take(&mut events);

    assert_eq!(faulted(&events, cycle), Some(CycleFault::SealedTempo));
    assert_eq!(refused(&events), vec![CycleReject::Unknown]);
}

#[kithara::test]
fn stalled_owner_matches_serviced_run() {
    let (mut serviced, bus, mut events) = ses();
    let notes = &[(0.0, 60, 1), (0.5, 62, 2)];
    let spec: Spec<'_> = (1.0, notes, &[A], 4.0);
    let cycle = launch(&mut serviced, &mut events, &bus, spec);
    let expected = hit(&run(&mut serviced, 1, 600, &[A]), A, cycle);
    let (mut stalled, other, mut other_hits) = ses();
    launch(&mut stalled, &mut other_hits, &other, spec);
    publish(&mut stalled);
    let mut actual = Vec::new();
    for index in 1..601 {
        render_at(&mut stalled, index);
        actual.extend(got(&mut stalled, bf(index), A));
    }
    let actual: Vec<SessionFrame> = actual.iter().map(|event| event.target_frame).collect();

    assert_eq!(actual, expected);
    assert_eq!(expected.first(), Some(&frame(96_000)));
    let mut gaps = expected.windows(2);
    assert!(gaps.all(|pair| i64::from(pair[1]) - i64::from(pair[0]) == 12_000));
}

#[kithara::test]
fn atomic_swap_fences_leaded_events() {
    let (mut state, bus, mut events) = ses();
    let lead = (1, 480);
    let cycle = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[lead], 4.0));
    run(&mut state, 1, 297, &[lead]);
    let now = bf(298);
    admit(&mut state, now, replace(cycle, rev(), 1.0, &bus));
    let fence = frame(6 * BEAT);

    blk(&mut state, now);
    assert!(fences(&mut state, now, lead).is_empty());
    let before = got(&mut state, now, lead);
    assert!(before.iter().all(|event| event.target_frame < fence));
    blk(&mut state, now + 480);
    let releases = fences(&mut state, now + 480, lead);
    let scheduled = got(&mut state, now + 480, lead);
    let events = take(&mut events);

    assert_eq!(releases, vec![scope(cycle, rev(), fence)]);
    assert!(!scheduled.is_empty());
    let fresh = scheduled.iter().all(|event| event.id.revision == later());
    assert!(fresh && scheduled.iter().all(|event| event.target_frame >= fence));
    let shifted = scheduled
        .iter()
        .all(|event| i64::from(event.dispatch_frame) + 480 == i64::from(event.target_frame));
    assert!(shifted);
    assert_eq!(settled(&events, cycle), Some(Ok(fence)));
}

#[kithara::test]
fn lifecycle_fence_wins_same_frame() {
    let (mut state, bus, mut events) = ses();
    let cleared = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[A], 4.0));
    let kept = launch(&mut state, &mut events, &bus, (1.0, OTHER, &[B], 4.0));
    run(&mut state, 1, 248, &[A, B]);
    admit(&mut state, bf(249), clear(cleared, rev(), &bus));
    let fence = frame(5 * BEAT);
    blk(&mut state, bf(249));
    blk(&mut state, 5 * BEAT);
    let releases = fences(&mut state, 5 * BEAT, A);
    let scheduled = got(&mut state, 5 * BEAT, A);
    restart_axis(&mut state);
    blk(&mut state, 0);
    begin_pass_at(&mut state, 480);
    let restarted = fences(&mut state, 0, B);
    admit(&mut state, 480, replace(kept, rev(), 1.0, &bus));
    let events = take(&mut events);

    assert_eq!(releases, vec![scope(cleared, rev(), fence)]);
    assert!(scheduled.is_empty());
    assert_eq!(settled(&events, cleared), Some(Ok(fence)));
    assert_eq!(restarted.len(), 1);
    assert_eq!(faulted(&events, kept), Some(CycleFault::AxisRestarted));
    assert_eq!(refused(&events), vec![CycleReject::Faulted]);
}

#[kithara::test]
fn pause_resumes_next_unplayed() {
    let (mut state, bus, mut events) = ses();
    let lead = (3, 480);
    let notes = &[(0.0, 60, 1), (0.5, 62, 2)];
    let cycle = launch(&mut state, &mut events, &bus, (1.0, notes, &[A], 4.0));
    let leaded = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[lead], 4.0));
    run(&mut state, 1, 298, &[A, lead]);
    admit(&mut state, bf(299), pause(cycle, rev(), &bus));
    admit(&mut state, bf(299), pause(leaded, rev(), &bus));
    blk(&mut state, bf(299));
    blk(&mut state, 6 * BEAT);
    assert!(got(&mut state, 6 * BEAT, A).is_empty());
    let paused = run(&mut state, 301, 300, &[A, lead]);
    admit(&mut state, bf(601), replace(cycle, rev(), 1.0, &bus));
    admit(&mut state, bf(601), resume(cycle, rev(), &bus));
    admit(&mut state, bf(601), resume(leaded, rev(), &bus));
    blk(&mut state, bf(601));
    let anchor = frame(bf(602));
    let resumed = run(&mut state, 602, 3, &[A, lead]);
    let events = take(&mut events);

    assert!(hit(&paused, A, cycle).is_empty() && hit(&paused, lead, leaded).is_empty());
    assert_eq!(refused(&events), vec![CycleReject::Paused]);
    assert_eq!(settled(&events, cycle), Some(Ok(anchor)));
    let after = hit(&resumed, A, cycle);
    assert_eq!(after.first().copied(), Some(anchor));
    assert!(after.iter().all(|target| *target >= anchor));
    let leaded_resume = hit(&resumed, lead, leaded);
    let lead_anchor = frame(bf(602) + 480);
    assert_eq!(leaded_resume, vec![lead_anchor]);
}

#[kithara::test]
fn one_pending_edit_and_one_terminal_result() {
    let (mut state, bus, mut events) = ses();
    let cycle = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[A], 4.0));
    publish(&mut state);
    let mut actual = Vec::new();
    for index in 1..301 {
        render_at(&mut state, index);
        actual.extend(got(&mut state, bf(index), A));
    }
    admit(&mut state, bf(301), replace(cycle, rev(), 1.0, &bus));
    let refused_events = take(&mut events);
    settle_root_receipts(&mut state);
    let settled_events = take(&mut events);
    admit(&mut state, bf(301), pause(cycle, rev(), &bus));
    admit(&mut state, bf(301), pause(cycle, rev(), &bus));
    let paused = run(&mut state, 301, 100, &[A]);
    let events = take(&mut events);

    assert_eq!(actual.len(), 3);
    assert_eq!(refused(&refused_events), vec![CycleReject::Busy]);
    assert_eq!(settled(&settled_events, cycle), Some(Ok(frame(96_000))));
    assert_eq!(refused(&events), vec![CycleReject::Busy]);
    assert_eq!(settled_all(&events, cycle), vec![Ok(frame(bf(302)))]);
    assert!(hit(&paused, A, cycle).is_empty());
}

fn resolve_first(state: &mut Session, events: &mut Events) -> CycleId {
    begin_pass_at(state, 0);
    state.pump_cycles();
    let [Admitted { cycle, seq: None }] = take(events)[..] else {
        panic!("expected one deferred launch");
    };
    render(state, 0).expect("invariant: the first block renders");
    begin_pass_at(state, bf(1));
    state.pump_cycles();
    observe_commits(state);
    assert!(matches!(take(events)[..], [Admitted { cycle: id, seq: Some(_) }] if cycle == id));
    cycle
}

#[kithara::test]
#[case::cold(false)]
#[case::clock_before_snapshot(true)]
fn midi_only_wakes_and_releases_output(#[case] clock: bool) {
    let mut state = owned_session();
    if clock {
        begin_pass_at(&mut state, 0);
    }
    let bus = Bus::new(256);
    let mut events = bus.subscribe::<CycleEvent>();
    let install = ins((1.0, NOTE, &[A], 4.0), &bus);
    state
        .apply_cycle(install)
        .expect("invariant: launch accepted");
    let cycle = resolve_first(&mut state, &mut events);
    let delivered = run(&mut state, 1, 300, &[A]);
    begin_pass_at(&mut state, bf(301));
    assert!(state.exec(step(128.0), at(bf(302)), &mut ()).is_ok());
    admit(&mut state, bf(301), clear(cycle, rev(), &bus));
    run(&mut state, 301, 3, &[A]);
    let events = take(&mut events);

    assert_eq!(delivered.len(), 3);
    assert!(!state.stream_activity.continuous);
    assert_eq!(settled(&events, cycle), Some(Ok(frame(bf(302)))));
    assert_eq!(state.cycles.demand(), 0);
    assert!(!running(&mut state));
}

#[kithara::test]
#[case::dispatch(4.0)]
#[case::distant(8.0)]
fn interrupt_before_install(#[case] origin: f64) {
    let (mut state, bus, mut events) = ses();
    let cycle = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[A], origin));
    run(&mut state, 1, 199, &[A]);
    state.interrupt_cycles();
    blk(&mut state, bf(200));
    assert!(got(&mut state, bf(200), A).is_empty());
    let events = take(&mut events);
    assert_eq!(settled_all(&events, cycle), [Err(CycleReject::Aborted)]);
    assert_eq!(state.cycles.demand(), 0);
    assert!(!running(&mut state));
}

#[kithara::test]
fn launch_after_empty_restart() {
    let (mut state, bus, mut events) = ses();
    observe_commits(&mut state);
    restart_axis(&mut state);
    blk(&mut state, 0);
    observe_commits(&mut state);
    let cycle = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[A], 4.0));
    state.pump_cycles();
    assert_eq!(state.cycles.demand(), 1);
    let hits = run(&mut state, 1, 201, &[A]);
    assert_eq!(hit(&hits, A, cycle), [frame(4 * BEAT - bf(1))]);
    let events = take(&mut events);
    assert_eq!(settled_all(&events, cycle), [Ok(frame(4 * BEAT - bf(1)))]);
}

#[kithara::test]
#[case::idle(true, false)]
#[case::dispose(true, true)]
#[case::shutdown(false, false)]
fn retire_paused_runtime(#[case] idle: bool, #[case] dispose: bool) {
    let (mut state, bus, mut events) = ses();
    let cycle = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[A], 4.0));
    run(&mut state, 1, 201, &[A]);
    admit(&mut state, bf(202), pause(cycle, rev(), &bus));
    run(&mut state, 202, 3, &[A]);
    assert_eq!(state.cycles.demand(), 0);
    assert!(state.cycles.retained());
    let expected = [Ok(frame(96_000)), Ok(frame(bf(203)))];
    assert_eq!(settled_all(&take(&mut events), cycle), expected);
    if idle {
        graph::idle(&mut state).expect("the stream stops");
        assert!(state.stream.is_none());
        assert!(!state.cycles.retained());
        if dispose {
            graph::drop_idle_context(&mut state).expect("dispose the stopped context");
        }
        let stopped = take(&mut events);
        assert_eq!(faulted(&stopped, cycle), Some(CycleFault::AxisRestarted));
        assert_eq!(stopped.len(), 1);
        let fresh = ins((1.0, NOTE, &[A], 8.0), &bus);
        state.apply_cycle(fresh).expect("fresh launch");
        assert!(state.stream.is_some());
        let next = resolve_first(&mut state, &mut events);
        let rt = proc_store(&mut state)
            .try_get::<TransportState>()
            .expect("transport");
        assert!(rt.cycles().is_empty());
        let hits = run(&mut state, 1, 402, &[A]);
        assert!(!hit(&hits, A, next).is_empty());
        assert_ne!(cycle, next);
    } else {
        state.iteration_clock = None;
        let pending = [
            resume(cycle, rev(), &bus),
            ins((1.0, NOTE, &[A], 8.0), &bus),
        ];
        for edit in pending {
            state.apply_cycle(edit).expect("deferred edit");
        }
        drop(state);
        let events = take(&mut events);
        assert_eq!(faulted(&events, cycle), Some(CycleFault::AxisRestarted));
        assert_eq!(refused(&events), [CycleReject::Aborted; 2]);
        assert_eq!(events.len(), 5);
    }
}

#[kithara::test]
fn deferred_shape_change() {
    let (mut state, bus, mut events) = ses();
    state.requested_max_block_frames = NonZeroU32::new(128);
    let request = ins((1.0 / 32.0, &chord(18), &[A], 4.0), &bus);
    state.apply_cycle(request).expect("deferred install");
    state.requested_max_block_frames = NonZeroU32::new(1024);
    begin_pass_at(&mut state, bf(1));
    state.pump_cycles();
    let rejected = take(&mut events);
    assert!(matches!(rejected.as_slice(), [
        Admitted { cycle, seq: None },
        CycleEvent::Refused {
            cycle: Some(id),
            reason: CycleReject::Capacity { required: 648, available: 512, .. }
        }
    ] if cycle == id));
    assert!(!state.cycles.retained());
    fill(&mut state, &bus, &mut events, 1..203, 4);
}

fn fill(state: &mut Session, bus: &Bus, events: &mut Events, blocks: Range<usize>, beat: i32) {
    let notes = chord(31);
    let cycles: Vec<_> = (0..8)
        .map(|_| launch(state, events, bus, (1.0, &notes, &[A], f64::from(beat))))
        .collect();
    let hits = run(state, blocks.start, blocks.len(), &[A]);
    let applied = take(events);
    let target = i64::from(beat) * BEAT;
    for cycle in cycles {
        assert_eq!(hit(&hits, A, cycle), [frame(target); 31]);
        assert_eq!(settled_all(&applied, cycle), [Ok(frame(target))]);
    }
}

#[kithara::test]
fn full_channel_retirement_and_refill() {
    let (mut state, bus, mut events) = ses();
    fill(&mut state, &bus, &mut events, 1..203, 4);
    state.interrupt_cycles();
    let queue = channel(&mut state);
    let room = queue.available();
    for _ in 0..room {
        queue
            .send(When::Next, root_batch(Vec::new()))
            .expect("root credit");
    }
    publish(&mut state);
    render_at(&mut state, 203);
    state.pump_cycles();
    assert_eq!(channel(&mut state).available(), 0);
    settle_root_receipts(&mut state);
    assert_eq!(channel(&mut state).available(), room - 8);
    blk(&mut state, bf(204));
    assert!(!state.cycles.retained());
    let retired = take(&mut events);
    let settled = retired
        .iter()
        .any(|e| matches!(e, CycleEvent::Settled { .. }));
    assert!(!settled);
    fill(&mut state, &bus, &mut events, 205..403, 8);
}

#[kithara::test]
#[case::interrupt(None, CycleFault::Interrupted)]
#[case::clear_race(Some(249), CycleFault::SealedTempo)]
#[case::clearing(Some(248), CycleFault::Interrupted)]
fn fault_ownership(#[case] clear_at: Option<usize>, #[case] expected: CycleFault) {
    let (mut state, bus, mut events) = ses();
    let cycle = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[A, LEAD], 4.0));
    let mut outcomes = vec![Ok(frame(4 * BEAT))];
    run(&mut state, 1, 247, &[A, LEAD]);
    for index in 248..=249 {
        if clear_at == Some(index) {
            admit(&mut state, bf(index), clear(cycle, rev(), &bus));
            outcomes.push(Ok(frame(bf(index + 1) + i64::from(LEAD.1))));
        }
        blk(&mut state, bf(index));
    }
    if clear_at == Some(248) {
        assert_eq!(fences(&mut state, bf(249), LEAD).len(), 1);
    }
    if expected == CycleFault::SealedTempo {
        raw_step(&mut state, 90.0, bf(250) + 1);
    } else {
        state.interrupt_cycles();
    }
    blk(&mut state, bf(250));
    if clear_at == Some(248) {
        let expedited = scope(cycle, rev(), frame(bf(250)));
        assert_eq!(fences(&mut state, bf(250), A), [expedited]);
        assert!(fences(&mut state, bf(250), LEAD).is_empty());
    }
    let quiet = got(&mut state, bf(250), A).is_empty() && got(&mut state, bf(250), LEAD).is_empty();
    let before = take(&mut events);
    assert!(quiet);
    assert_eq!(settled_all(&before, cycle), outcomes);
    blk(&mut state, bf(251));
    let after = take(&mut events);
    let fault = faulted(&before, cycle).or_else(|| faulted(&after, cycle));
    assert_eq!(fault, Some(expected));
    assert!(settled_all(&after, cycle).is_empty());
    assert_eq!(state.cycles.demand(), 0);
    assert!(!state.cycles.retained());
    assert!(!running(&mut state));
}

#[kithara::test]
#[case::published(false, 90.0)]
#[case::unchanged(false, 120.0)]
#[case::shrink(true, 90.0)]
fn effective_frontier(#[case] shrink: bool, #[case] bpm: f64) {
    let (mut state, bus, mut events) = ses();
    let short = (1, 480);
    let kept = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[short], 4.0));
    let long = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[LEAD], 4.0));
    run(&mut state, 1, 245, &[short, LEAD]);
    let mut decision = proposal(&mut state, bpm, true);
    decision
        .publish_when_ready()
        .expect("invariant: the proposal publishes");
    run(&mut state, 246, 3, &[short, LEAD]);
    if shrink {
        admit(&mut state, bf(249), pause(long, rev(), &bus));
    }
    let hits = run(&mut state, 249, 100, &[short, LEAD]);
    let events = take(&mut events);
    assert_eq!(decision.state(), PublicationState::Published);
    assert_eq!(faulted(&events, kept), None);
    assert_eq!(faulted(&events, long), None);
    assert!(!hit(&hits, short, kept).is_empty());
}

#[kithara::test]
fn same_frame_tempo_steps_match_the_seal() {
    let (mut state, bus, mut events) = ses();
    let cycle = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[LEAD], 4.0));
    run(&mut state, 1, 248, &[LEAD]);
    blk(&mut state, bf(249));
    raw_step(&mut state, 150.0, bf(256));
    raw_step(&mut state, 90.0, bf(256));
    let hits = run(&mut state, 250, 100, &[LEAD]);
    assert_eq!(faulted(&take(&mut events), cycle), None);
    assert_eq!(hit(&hits, LEAD, cycle).len(), 1);
}

fn header(
    operation: Operation,
    cycle: u64,
    generation: u32,
    target: i64,
    shape: (f64, f64, usize, usize),
) -> EditHeader {
    let key = (CycleId::new(cycle), generation, SessionEpoch::new(0));
    EditHeader::try_new(operation, key, rev(), frame(target), Some(shape))
        .expect("invariant: header fits its bounds")
}

#[kithara::test]
fn bounded_projection_under_full_load() {
    let (mut state, _, _) = ses();
    begin_pass_at(&mut state, bf(1));
    let fastest = Tempo::new(1000.0).expect("invariant: 1000 bpm is the greatest tempo");
    state
        .exec(HostSettingsChange::Tempo(fastest), at(24_000), &mut ())
        .expect("invariant: step admitted");
    let mut trajectory = law();
    trajectory
        .push(frame(24_000), fastest)
        .expect("invariant: the step frame is free");
    let target = i64::from(frame_of(&trajectory, 26.0));
    let notes = (1..=128_u16).map(|index| (f64::from(index - 1) * 0.0002, 60, index));
    let snapshot = snap(1.0 / 32.0, &notes.collect::<Vec<_>>());
    let shape = (1.0 / 32.0, 26.0, 128, 1);
    let head = header(Operation::Install, 77, 5, target, shape);
    let batch = encode(head, Some(&snapshot), &[bind(LEAD)]);
    channel(&mut state)
        .send(When::At(frame(target)), batch)
        .expect("install");
    let mut delivered = 0;
    let mut fault = None;
    for index in 1..=201 {
        publish(&mut state);
        render_at(&mut state, index);
        delivered += got(&mut state, bf(index), LEAD).len();
        if fault.is_none() {
            fault = observed_fault(&mut state);
        }
    }

    assert_eq!(delivered, 0);
    assert_eq!(fault, Some(CycleFault::Capacity));
}

fn observed_fault(state: &mut Session) -> Option<CycleFault> {
    let summaries = state
        .cycle_observation
        .as_mut()
        .expect("invariant: owner holds it")
        .read()
        .summaries();
    summaries.iter().find_map(|summary| summary.last_fault)
}

fn script(cycled: bool, id: BeatGridId) -> Vec<TransportObservation> {
    let (mut extra, mut observed, mut queue) = proc_extra_for(id);
    let mut processor = SessionTransportProcessor::new(65);
    if cycled {
        let head = header(Operation::Install, 77, 1, 24_000, (1.0, 1.0, 1, 1));
        let batch = encode(head, Some(&snap(1.0, NOTE)), &[bind(A)]);
        queue.send(When::At(frame(24_000)), batch).expect("install");
        queue.publish().expect("open channel");
    }
    let mut snapshots = Vec::new();
    for index in 0..400 {
        if index == 100 {
            send_tempo(&mut queue, 150.0, at(bf(101)));
        }
        if index == 200 {
            send_tempo(&mut queue, 128.0, at(bf(201)));
        }
        let info = proc_info_at(bf(index));
        process_node(&mut processor, &info, &mut extra);
        if cycled && index == 50 {
            let block = open_cycle_block(&extra.store, &info).expect("invariant: a view");
            assert_eq!(block.batch(bind(A)).scheduled.len(), 1);
        }
        snapshots.push(*observed.read());
    }
    snapshots
}

#[kithara::test]
fn inactive_cycle_path_is_bit_identical() {
    let id = BeatGridId::allocate().expect("invariant: fixture grid identity space is available");
    assert_eq!(script(true, id), script(false, id));
}
