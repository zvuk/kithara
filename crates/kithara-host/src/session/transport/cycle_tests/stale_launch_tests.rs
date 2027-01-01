use std::num::NonZeroUsize;

use kithara_command::{Publication, PublicationState};
use kithara_signal::SessionEpoch;
use kithara_test_utils::kithara;

use super::{
    super::tests::{at, begin_pass_at, block_frame as bf, tempo},
    playback_tests::{
        A, LEAD, NOTE, channel, faulted, frame, hit, launch, raw_step, root_batch, run, running,
        ses, settled_all, step, take,
    },
};
use crate::{CycleReject, HostSettingsExec, session::queue::HostPart};

#[kithara::test]
#[case::unleaded(0, 24_000, false)]
#[case::leaded_before_dispatch(2048, 24_000, false)]
#[case::leaded_same_block(2048, 94_000, false)]
#[case::leaded_future_block(2048, 95_000, false)]
#[case::same_frame(0, 96_000, true)]
#[case::leaded_same_frame(2048, 96_000, true)]
fn launch_receipt_checks_committed_projection(
    #[case] lead: u32,
    #[case] tempo_at: i64,
    #[case] valid: bool,
) {
    let (mut state, bus, mut events) = ses();
    let route = (1, lead);
    let cycle = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[route], 4.0));
    begin_pass_at(&mut state, bf(1));
    state
        .exec(step(90.0), at(tempo_at), &mut ())
        .expect("tempo change admitted");
    let hits = run(&mut state, 1, 202, &[route]);
    let applied = take(&mut events);
    let expected = if valid {
        Ok(frame(96_000))
    } else {
        Err(CycleReject::StaleProjection)
    };
    assert_eq!(settled_all(&applied, cycle), [expected]);
    assert_eq!(faulted(&applied, cycle), None);
    if valid {
        assert_eq!(hit(&hits, route, cycle), [frame(96_000)]);
        assert_eq!(hits[0].1.dispatch_frame, frame(96_000 - i64::from(lead)));
    } else {
        assert!(hits.is_empty());
        assert_eq!(state.cycles.demand(), 0);
        assert!(!state.cycles.retained());
        assert!(!running(&mut state));
        let replacement = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[route], 8.0));
        let later_hits = run(&mut state, 203, 320, &[route]);
        assert!(!hit(&later_hits, route, replacement).is_empty());
        let later_events = take(&mut events);
        assert_eq!(settled_all(&later_events, replacement).len(), 1);
        assert_eq!(faulted(&later_events, replacement), None);
        assert!(settled_all(&later_events, cycle).is_empty());
    }
}

#[kithara::test]
fn stale_launch_keeps_other_cycles_and_bindings() {
    let (mut state, bus, mut events) = ses();
    let other = (3, 0);
    let kept = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[other], 1.0));
    let initial_hits = run(&mut state, 1, 60, &[other]);
    assert_eq!(hit(&initial_hits, other, kept), [frame(24_000)]);
    let initial = take(&mut events);
    assert_eq!(settled_all(&initial, kept), [Ok(frame(24_000))]);
    assert_eq!(faulted(&initial, kept), None);
    let stale = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[A, LEAD], 4.0));
    begin_pass_at(&mut state, bf(61));
    state
        .exec(step(90.0), at(48_000), &mut ())
        .expect("tempo change admitted");
    let hits = run(&mut state, 61, 190, &[A, LEAD, other]);
    let applied = take(&mut events);
    assert_eq!(
        settled_all(&applied, stale),
        [Err(CycleReject::StaleProjection)]
    );
    assert_eq!(faulted(&applied, stale), None);
    assert_eq!(faulted(&applied, kept), None);
    assert!(hit(&hits, A, stale).is_empty());
    assert!(hit(&hits, LEAD, stale).is_empty());
    assert!(!hit(&hits, other, kept).is_empty());
    assert_eq!(state.cycles.demand(), 1);
}

#[kithara::test]
#[case::committed(true, false)]
#[case::undecided(false, false)]
#[case::stale_keeps_proposal(false, true)]
fn launch_validation_respects_publication(#[case] committed: bool, #[case] stale: bool) {
    let (mut state, bus, mut events) = ses();
    let cycle = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[LEAD], 4.0));
    if stale {
        raw_step(&mut state, 90.0, 24_000);
    }
    let (mut publication, votes) = Publication::new(NonZeroUsize::MIN);
    let vote = votes.into_iter().next().expect("one participant");
    let part = HostPart::TempoProposal {
        value: tempo(60.0),
        epoch: SessionEpoch::new(0),
    };
    let queue = channel(&mut state);
    let (_, reserved) = queue
        .reserve_root(root_batch(vec![part]))
        .expect("proposal credit");
    queue
        .propose_root(reserved, frame(95_000), vote)
        .expect("proposal staged");
    if committed {
        publication
            .publish_when_ready()
            .expect("proposal publishes");
    }
    let hits = run(&mut state, 1, 195, &[LEAD]);
    let applied = take(&mut events);
    let rejected = committed || stale;
    let outcome = if rejected {
        Err(CycleReject::StaleProjection)
    } else {
        Ok(frame(96_000))
    };
    assert_eq!(settled_all(&applied, cycle), [outcome]);
    assert_eq!(faulted(&applied, cycle), None);
    assert_eq!(hits.is_empty(), rejected);
    if stale {
        publication
            .publish_when_ready()
            .expect("refusal keeps the proposal");
        assert_eq!(publication.state(), PublicationState::Published);
    }
}

#[kithara::test]
#[case::stale_first(true)]
#[case::valid_first(false)]
fn launch_finisher_survives_an_ordinary_batch(#[case] stale_first: bool) {
    let (mut state, bus, mut events) = ses();
    let valid_route = (1, 48);
    let valid_origin = 94_000.0 / 24_000.0;
    let valid_routes = [valid_route];
    let stale_routes = [LEAD];
    let first = if stale_first {
        (1.0, NOTE, &stale_routes[..], 4.0)
    } else {
        (1.0, NOTE, &valid_routes[..], valid_origin)
    };
    let second = if stale_first {
        (1.0, NOTE, &valid_routes[..], valid_origin)
    } else {
        (1.0, NOTE, &stale_routes[..], 4.0)
    };
    let first_cycle = launch(&mut state, &mut events, &bus, first);
    raw_step(&mut state, 120.0, 93_952);
    let second_cycle = launch(&mut state, &mut events, &bus, second);
    begin_pass_at(&mut state, bf(1));
    state
        .exec(step(90.0), at(95_000), &mut ())
        .expect("tempo change admitted");
    let (valid, stale) = if stale_first {
        (second_cycle, first_cycle)
    } else {
        (first_cycle, second_cycle)
    };
    let hits = run(&mut state, 1, 195, &[valid_route, LEAD]);
    let applied = take(&mut events);
    assert_eq!(settled_all(&applied, valid), [Ok(frame(94_000))]);
    assert_eq!(
        settled_all(&applied, stale),
        [Err(CycleReject::StaleProjection)]
    );
    assert_eq!(faulted(&applied, valid), None);
    assert_eq!(faulted(&applied, stale), None);
    assert_eq!(hit(&hits, valid_route, valid), [frame(94_000)]);
    assert!(hit(&hits, LEAD, stale).is_empty());
    assert_eq!(state.cycles.demand(), 1);
    run(&mut state, 196, 1, &[valid_route, LEAD]);
    let after = take(&mut events);
    assert!(settled_all(&after, valid).is_empty());
    assert!(settled_all(&after, stale).is_empty());
}

#[kithara::test]
fn interruption_before_activation_keeps_new_launches() {
    let (mut state, bus, mut events) = ses();
    let first = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[A], 4.0));
    raw_step(&mut state, 120.0, bf(2));
    let second = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[LEAD], 4.0));
    state.interrupt_cycles();
    assert!(run(&mut state, 1, 1, &[A, LEAD]).is_empty());
    let interrupted = take(&mut events);
    for cycle in [first, second] {
        assert_eq!(
            settled_all(&interrupted, cycle),
            [Err(CycleReject::Aborted)]
        );
        assert_eq!(faulted(&interrupted, cycle), None);
    }
    assert_eq!(state.cycles.demand(), 0);
    assert!(!state.cycles.retained());
    assert!(!running(&mut state));
    begin_pass_at(&mut state, bf(2));
    let fresh = launch(&mut state, &mut events, &bus, (1.0, NOTE, &[A], 4.0));
    let hits = run(&mut state, 2, 200, &[A, LEAD]);
    let applied = take(&mut events);
    assert_eq!(settled_all(&applied, fresh), [Ok(frame(96_000))]);
    assert_eq!(faulted(&applied, fresh), None);
    assert_eq!(hit(&hits, A, fresh), [frame(96_000)]);
    assert!(hit(&hits, LEAD, second).is_empty());
    assert!(settled_all(&applied, first).is_empty());
    assert!(settled_all(&applied, second).is_empty());
}
