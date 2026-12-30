use kithara_command::{Rejection, Seq};
use kithara_effects::Ceiling;
use kithara_signal::SessionFrame;

use super::{
    HostCommand, HostOwner, HostSettingsChange, PlayError, When, kithara,
    mock::{
        RouteLossProbe, TestState, change_route_to, insert, render_left, route_loss,
        start_route_loss_stream, test_state,
    },
};
use crate::HostSettled;

fn ceiling(value: f32) -> HostSettingsChange {
    HostSettingsChange::LimiterCeiling(Ceiling::try_from(value).expect("a ceiling in range"))
}

fn admit(state: &mut TestState, change: HostSettingsChange) -> Seq {
    state.owner.begin_pass();
    state
        .owner
        .apply(HostCommand::Configure(change, When::Next))
        .expect("the Host accepts the edit")
        .expect("a render graph carries the edit")
}

fn answer_of(
    answers: &[HostSettled],
    edit: Seq,
) -> Option<&Result<SessionFrame, Rejection<PlayError>>> {
    answers.iter().find_map(|answer| match answer {
        HostSettled::Settings { seq, outcome, .. } if *seq == edit => Some(outcome),
        _ => None,
    })
}

#[kithara::test]
#[case::a_new_value(0.5)]
#[case::the_value_it_replaces(f32::from(Ceiling::DEFAULT))]
fn an_admitted_edit_stays_unsettled_until_the_pass_that_settles_it(#[case] value: f32) {
    route_loss(RouteLossProbe::reset);
    let mut state = test_state(start_route_loss_stream);
    insert(&mut state);

    let edit = admit(&mut state, ceiling(value));
    assert_eq!(
        state.root_view.unsettled(),
        [edit],
        "the Host publishes the edit before it answers"
    );

    state.owner.pass();
    render_left(&mut state, &mut 0, 2);
    state.owner.begin_pass();
    let view = state.root_view.clone();
    assert_eq!(f32::from(view.settings().limiter_ceiling()), value);
    assert_eq!(
        view.unsettled(),
        [edit],
        "a store inside the pass shows the values first"
    );

    let answers = state.owner.pass();
    assert!(matches!(answer_of(&answers, edit), Some(Ok(_))));
    assert!(view.unsettled().is_empty());
}

#[kithara::test]
fn a_route_restart_keeps_an_edit_unsettled_under_its_own_sequence() {
    route_loss(RouteLossProbe::reset);
    let mut state = test_state(start_route_loss_stream);
    insert(&mut state);
    let edit = admit(&mut state, ceiling(0.5));
    state.owner.pass();

    change_route_to(&mut state, "a new device");
    assert_eq!(state.root_view.unsettled(), [edit]);

    let mut clock = 0;
    while !state.root_view.unsettled().is_empty() {
        assert!(clock < 4 * 512, "the new route settles the edit");
        assert_eq!(state.root_view.unsettled(), [edit]);
        render_left(&mut state, &mut clock, 1);
        state.owner.begin_pass();
        state.owner.pass();
    }
    assert_eq!(f32::from(state.root_view.settings().limiter_ceiling()), 0.5);
}

#[kithara::test]
fn a_newer_edit_never_settles_before_a_late_older_one() {
    route_loss(RouteLossProbe::reset);
    let mut state = test_state(start_route_loss_stream);
    insert(&mut state);
    let mut clock = 0;
    render_left(&mut state, &mut clock, 1);

    let older = admit(&mut state, ceiling(0.25));
    render_left(&mut state, &mut clock, 2);
    let newer = admit(&mut state, ceiling(0.5));
    assert_eq!(state.root_view.unsettled(), [older, newer]);
    state.owner.pass();

    let mut answers = Vec::new();
    for _ in 0..4 {
        render_left(&mut state, &mut clock, 1);
        state.owner.begin_pass();
        answers.extend(state.owner.pass());
        let unsettled = state.root_view.unsettled();
        assert!(
            unsettled.contains(&newer) || !unsettled.contains(&older),
            "the older edit must not outlive the newer one"
        );
    }
    assert!(state.root_view.unsettled().is_empty());
    assert!(matches!(
        answer_of(&answers, older),
        Some(Err(Rejection::Refused(PlayError::Superseded)))
    ));
    assert!(matches!(answer_of(&answers, newer), Some(Ok(_))));
    assert_eq!(f32::from(state.root_view.settings().limiter_ceiling()), 0.5);
}
