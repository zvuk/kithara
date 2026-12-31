use std::num::NonZeroU32;

use kithara_events::EventBus;
use kithara_signal::FrameCount;
use kithara_test_utils::kithara;

use super::{
    super::{
        process::process_transport,
        tests::{
            begin_pass_at, block_frame as bf, owned_session, proc_info_at, proc_store, publish,
            restart_axis,
        },
    },
    playback_tests::{
        A, LEAD, NOTE, Session, Spec, admit, bind, clear, faulted, fences, frame, hit, launch,
        replace, rev, run, running, scope, ses, settled_all, take,
    },
    wake_requests,
};
use crate::{
    CycleEvent, CycleLimits, CycleReject,
    api::CycleEnvelope,
    open_cycle_block,
    session::{graph, queue::settle_root_receipts},
};

#[kithara::test]
fn failed_wake_reports_each_request() {
    let (mut state, bus, mut events) = ses();
    graph::idle(&mut state).expect("the stream stops");
    assert!(state.ctx.is_some() && state.stream.is_none());
    state.start_stream_fn = Box::new(|_, _, _, _, _| Err("offline".to_owned().into()));
    for (refusal, request) in wake_requests(&bus) {
        let request = CycleEnvelope::new(request).take().expect("cycle request");
        assert!(state.apply_cycle(request).is_err());
        assert_eq!(take(&mut events), [refusal]);
        assert!(!state.cycles.retained());
    }
}

#[kithara::test]
#[case::restart(true)]
#[case::drop(false)]
fn last_clear_block(#[case] restart: bool) {
    let (mut state, bus, mut events) = ses();
    let notes = &[(1.0 / 16.0, 60, 1)];
    let id = launch(&mut state, &mut events, &bus, (1.0, notes, &[A, LEAD], 4.0));
    run(&mut state, 1, 247, &[]);
    admit(&mut state, bf(248), clear(id, rev(), &bus));
    let hits = run(&mut state, 248, 6, &[A]);
    let last = bf(253);
    assert_eq!(hit(&hits, A, id), [frame(121_500)]);
    assert_eq!(
        fences(&mut state, last, A),
        [scope(id, rev(), frame(121_568))]
    );
    if restart {
        restart_axis(&mut state);
        assert!(run(&mut state, 0, 254, &[A, LEAD]).is_empty());
        assert!(open_cycle_block(proc_store(&mut state), &proc_info_at(last)).is_none());
    }
    drop(state);
    let events = take(&mut events);
    let expected = [Ok(frame(96_000)), Ok(frame(121_568))];
    assert_eq!(settled_all(&events, id), expected);
    assert_eq!(faulted(&events, id), None);
}

fn short_block(state: &mut Session, now: i64) {
    let mut info = proc_info_at(now);
    info.frames = 128;
    publish(state);
    process_transport(&info, proc_store(state)).expect("invariant: the short block renders");
    settle_root_receipts(state);
}

#[kithara::test]
fn rebind_one_output_with_seven_survivors() {
    let (mut state, bus, mut events) = ses();
    let ids: Vec<_> = (1..=8)
        .map(|n| launch(&mut state, &mut events, &bus, (1.0, NOTE, &[(n, 0)], 4.0)))
        .collect();
    run(&mut state, 1, 201, &[]);
    admit(&mut state, bf(202), clear(ids[0], rev(), &bus));
    run(&mut state, 202, 3, &[]);
    let applied = take(&mut events);
    let expected = [Ok(frame(96_000)), Ok(frame(bf(203)))];
    assert_eq!(settled_all(&applied, ids[0]), expected);
    let new = (9, 2048);
    let id = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[new], 5.0));
    let hits = run(&mut state, 205, 46, &[A, (8, 0), new]);
    assert_eq!(hits.len(), 2);
    assert_eq!(hit(&hits, new, id), [frame(120_000)]);
    assert_eq!(hit(&hits, (8, 0), ids[7]), [frame(120_000)]);
}

#[kithara::test]
#[case::full(8, 5, 3)]
#[case::single(1, 4, 4)]
fn replacement_pressure_reserves_interrupt_releases(
    #[case] count: usize,
    #[case] rounds: u32,
    #[case] accepted: u32,
) {
    let mut state = owned_session();
    state.requested_max_block_frames = NonZeroU32::new(128);
    let bus = EventBus::new(256);
    let mut events = bus.subscribe::<CycleEvent>();
    short_block(&mut state, 0);
    begin_pass_at(&mut state, 128);
    let spec: Spec<'_> = (1.0, NOTE, &[A, LEAD], 4.0);
    let ids: Vec<_> = (0..count)
        .map(|_| launch(&mut state, &mut events, &bus, spec))
        .collect();
    let mut now = 128;
    while now <= 96_000 {
        short_block(&mut state, now);
        now += 128;
    }
    let installed = take(&mut events);
    for &id in &ids {
        assert_eq!(settled_all(&installed, id), [Ok(frame(96_000))]);
    }
    let mut revision = rev();
    for round in 0..rounds {
        begin_pass_at(&mut state, now);
        state.iteration_clock.as_mut().expect("pass clock").delivery = FrameCount::new(128);
        for &id in &ids {
            state
                .apply_cycle(replace(id, revision, 1.0, &bus))
                .expect("replace");
        }
        short_block(&mut state, now);
        short_block(&mut state, now + 128);
        let events = take(&mut events);
        let outcome = if round < accepted {
            revision = revision.checked_next().expect("next revision");
            Ok(frame(now + 128 + 2048))
        } else {
            Err(CycleReject::Capacity {
                resource: "release fences",
                required: 1,
                available: 0,
            })
        };
        for &id in &ids {
            assert_eq!(settled_all(&events, id), [outcome]);
            assert_eq!(faulted(&events, id), None);
        }
        now += 256;
    }
    state.interrupt_cycles();
    short_block(&mut state, now);
    let mut info = proc_info_at(now);
    info.frames = 128;
    let view = open_cycle_block(proc_store(&mut state), &info).expect("release block");
    let limits = CycleLimits::new(48_000, 128);
    let bound = limits.per_block(1.0, 1).expect("one-note cycle");
    let last = accepted + 1;
    for (binding, first) in [(A, 1), (LEAD, last)] {
        let batch = view.batch(bind(binding));
        assert!(batch.scheduled.is_empty());
        for &id in &ids {
            let mut releases: Vec<_> = batch
                .releases
                .iter()
                .filter(|r| r.cycle == id)
                .map(|r| (r.revision.get(), r.frame))
                .collect();
            releases.sort_unstable();
            assert!(releases.len() <= usize::try_from(bound).expect("bound fits"));
            assert_eq!(
                releases,
                (first..=last).map(|n| (n, frame(now))).collect::<Vec<_>>()
            );
        }
    }
    begin_pass_at(&mut state, now + 128);
    short_block(&mut state, now + 128);
    assert!(!state.cycles.retained());
    assert!(!running(&mut state));
}
