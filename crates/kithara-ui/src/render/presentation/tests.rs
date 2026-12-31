use std::collections::HashMap;

use kithara_platform::time::Duration;
use kithara_test_utils::kithara;

use super::{
    Endpoint, InputPolicy, LayerKey, LayerState, Presentation, Role, Timing, Track, Transition,
    TransitionError,
};
use crate::{
    draw::{DrawListBuilder, Pt, Rect, Transform},
    interact::{PointerId, PointerInput, PointerPhase},
    render::ArtBackend,
};

fn state(x: f32) -> LayerState {
    let mut state = LayerState::default();
    state.pose.position.0 = x;
    state
}

fn endpoint(x: f32) -> Endpoint {
    Endpoint::new(
        LayerKey::try_new("card").expect("valid card key"),
        state(x),
        false,
    )
}

fn rule(revision: u64) -> Transition {
    Transition::builder()
        .scope("main".to_owned())
        .revision(revision)
        .tracks(vec![
            Track::builder()
                .key(endpoint(0.).key)
                .role(Role::Shared)
                .input(InputPolicy::Destination)
                .timing(
                    Timing::builder()
                        .duration(Duration::from_millis(400))
                        .build(),
                )
                .build(),
        ])
        .build()
}

#[kithara::test]
fn reverse_starts_at_last_displayed_pose_and_stops_after_acknowledgement() {
    let mut p = Presentation::new();
    let at = Duration::from_millis;
    p.submit("main", vec![endpoint(0.)], None, at(0)).unwrap();
    p.complete_frame();
    p.submit("main", vec![endpoint(80.)], Some(&rule(1)), at(0))
        .unwrap();
    p.advance(at(100));
    assert!(p.complete_frame());
    p.advance(at(150));
    p.submit("main", vec![endpoint(0.)], Some(&rule(2)), at(150))
        .unwrap();
    let viewport = Rect {
        x: 0.,
        y: 0.,
        w: 100.,
        h: 100.,
    };
    let point = Pt { x: 26., y: 1. };
    assert_eq!(p.samples(viewport)[0].local(point).unwrap().x, 6.);
    p.advance(at(350));
    assert_eq!(p.samples(viewport)[0].state.pose.position.0, 10.);
    p.advance(at(950));
    assert!(p.needs_frame());
    assert!(!p.complete_frame());
    for _ in 0..2 {
        p.advance(at(950));
        assert!(!p.needs_frame());
    }
}

#[kithara::test]
fn duplicate_destination_does_not_replace_the_active_revision() {
    let p = Presentation::new();
    p.submit("main", vec![endpoint(0.)], None, Duration::ZERO)
        .unwrap();
    p.submit("main", vec![endpoint(80.)], Some(&rule(1)), Duration::ZERO)
        .unwrap();
    let error = p
        .submit(
            "main",
            vec![endpoint(0.), endpoint(2.)],
            Some(&rule(2)),
            Duration::ZERO,
        )
        .unwrap_err();
    assert!(matches!(error, TransitionError::Duplicate { .. }));
    p.submit("main", vec![endpoint(80.)], Some(&rule(1)), Duration::ZERO)
        .unwrap();
    assert!(p.needs_frame());
}

fn viewport() -> Rect {
    Rect {
        x: 0.,
        y: 0.,
        w: 100.,
        h: 60.,
    }
}

#[kithara::test]
fn delay_arms_one_deadline_and_reveal_keeps_the_anchor() {
    let mut p = Presentation::new();
    let at = Duration::from_millis;
    let mut source = endpoint(0.);
    source.state.clip = Some(Rect {
        w: 0.,
        ..viewport()
    });
    let mut target = endpoint(80.);
    target.state.clip = Some(Rect {
        w: 80.,
        ..viewport()
    });
    target.state.opacity = 0.5;
    let mut anchor = endpoint(90.);
    anchor.key = LayerKey::try_new("anchor").unwrap();
    let mut request = rule(1);
    request.tracks[0].timing.delay = at(50);
    let mut fixed = request.tracks[0].clone();
    fixed.key = anchor.key.clone();
    request.tracks.push(fixed);
    p.submit("main", vec![source, anchor.clone()], None, at(0))
        .unwrap();
    p.complete_frame();
    p.submit("main", vec![target, anchor], Some(&request), at(10))
        .unwrap();
    assert!(!p.complete_frame());
    assert_eq!(p.next_deadline(), Some(at(60)));
    p.advance(at(59));
    assert!(!p.needs_frame());
    for i in 0..=4 {
        p.advance(at(60 + i * 100));
        assert_eq!(p.next_deadline(), None);
        let sample = p.samples(viewport());
        assert_eq!(sample.len(), 2);
        let distance = [0., 20., 40., 60., 80.][usize::try_from(i).unwrap()];
        assert_eq!(sample[0].state.pose.position.0, distance);
        assert_eq!(sample[0].state.clip.unwrap().w, distance);
        assert_eq!(sample[0].state.opacity, 1. - distance / 160.);
        assert_eq!(sample[1].state.pose.position.0, 90.);
        assert_eq!(p.complete_frame(), i < 4);
    }
}

#[kithara::test]
fn an_immediate_rule_ignores_its_delay_and_rejects_reuse_with_changed_data() {
    let mut p = Presentation::new();
    let mut request = rule(2);
    request.tracks[0].timing.duration = Duration::ZERO;
    request.tracks[0].timing.delay = Duration::MAX;
    p.submit("main", vec![endpoint(0.)], None, Duration::ZERO)
        .unwrap();
    p.submit("main", vec![endpoint(80.)], Some(&request), Duration::ZERO)
        .unwrap();
    assert!(!p.complete_frame());
    assert_eq!(p.next_deadline(), None);
    for invalid in [rule(1), rule(2)] {
        assert_eq!(
            p.submit("main", vec![endpoint(20.)], Some(&invalid), Duration::ZERO),
            Err(TransitionError::StaleRevision)
        );
    }
    assert_eq!(p.samples(viewport())[0].state.pose.position.0, 80.);
}

#[kithara::test]
fn omitted_exits_count_toward_capacity_and_retire_on_acknowledgement() {
    let mut p = Presentation::new();
    let source: Vec<_> = (0..64)
        .map(|i| {
            let mut layer = endpoint(0.);
            layer.key = LayerKey::try_new(i.to_string()).expect("numeric key");
            layer
        })
        .collect();
    p.submit("main", source.clone(), None, Duration::ZERO)
        .unwrap();
    p.complete_frame();
    let mut oversized = source.clone();
    oversized.push(endpoint(20.));
    assert_eq!(
        p.submit("main", oversized, None, Duration::ZERO),
        Err(TransitionError::Capacity { count: 65 })
    );
    let mut request = rule(1);
    request.tracks[0].role = Role::Enter { from: state(0.) };
    assert_eq!(
        p.submit("main", vec![endpoint(40.)], Some(&request), Duration::ZERO),
        Err(TransitionError::Capacity { count: 65 })
    );
    assert_eq!(p.samples(viewport()).len(), 64);
    request.tracks[0].key = source[0].key.clone();
    request.tracks[0].role = Role::Shared;
    p.submit(
        "main",
        vec![source[0].clone()],
        Some(&request),
        Duration::ZERO,
    )
    .unwrap();
    p.advance(Duration::from_millis(200));
    let samples = p.samples(viewport());
    assert_eq!(samples.len(), 64);
    assert!(
        samples[1..]
            .iter()
            .all(|s| s.state.opacity == 0.5 && s.input == InputPolicy::Blocked)
    );
    p.advance(Duration::from_secs(2));
    assert!(!p.complete_frame());
    assert_eq!(p.samples(viewport()).len(), 1);
}

#[kithara::test]
fn invalid_track_data_never_changes_the_displayed_endpoint() {
    let p = Presentation::new();
    p.submit("main", vec![endpoint(0.)], None, Duration::ZERO)
        .unwrap();
    let mut bad = endpoint(40.);
    bad.state.clip = Some(Rect {
        w: -1.,
        ..viewport()
    });
    let mut invalid = endpoint(40.);
    invalid.state.opacity = f32::NAN;
    for target in [bad, invalid, endpoint(f32::INFINITY)] {
        assert!(matches!(
            p.submit("main", vec![target], Some(&rule(1)), Duration::ZERO),
            Err(TransitionError::InvalidState { .. })
        ));
    }
    let mut wrong = rule(1);
    wrong.tracks[0].role = Role::Enter { from: state(0.) };
    assert!(matches!(
        p.submit("main", vec![endpoint(80.)], Some(&wrong), Duration::ZERO),
        Err(TransitionError::WrongRole { .. })
    ));
    assert_eq!(p.samples(viewport())[0].state, state(0.));
}

fn contact(id: u64, phase: PointerPhase, x: f32) -> PointerInput {
    PointerInput::new(PointerId::finger(id), None, phase, Some(Pt { x, y: 5. }), 1)
}

#[kithara::test]
fn captured_motion_follows_the_key_outside_the_clip_and_navigation_preempts_only_inside() {
    let mut p = Presentation::new();
    let mut next = endpoint(70.);
    next.key = LayerKey::try_new("next").unwrap();
    let source = endpoint(0.);
    p.submit(
        "main",
        vec![source.clone(), next.clone()],
        None,
        Duration::ZERO,
    )
    .unwrap();
    p.reconcile(
        HashMap::from([
            (source.key, vec!["card".to_owned()]),
            (next.key.clone(), vec!["next".to_owned()]),
        ]),
        &[],
        ArtBackend::Vello,
    );
    for name in ["card", "next"] {
        p.recording(name).unwrap().keep(
            Rect {
                w: 20.,
                ..viewport()
            },
            &DrawListBuilder::default().finish(),
        );
    }
    p.complete_frame();
    let mut request = rule(1);
    let mut nav = request.tracks[0].clone();
    nav.key = next.key.clone();
    nav.input = InputPolicy::Navigation;
    request.tracks.push(nav);
    p.submit(
        "main",
        vec![endpoint(40.), next],
        Some(&request),
        Duration::ZERO,
    )
    .unwrap();
    p.complete_frame();
    let route = |id, phase, x| p.route(viewport(), Pt { x, y: 5. }, Some(contact(id, phase, x)));
    assert_eq!(
        route(1, PointerPhase::Down, 52.),
        Some((Pt { x: 52., y: 5. }, false))
    );
    assert_eq!(
        route(2, PointerPhase::Down, 73.),
        Some((Pt { x: 3., y: 5. }, false))
    );
    let card = p.recording("card").unwrap();
    let next = p.recording("next").unwrap();
    assert!(card.excluded() && !next.excluded());
    route(2, PointerPhase::Up, 73.).unwrap();
    route(3, PointerPhase::Down, 5.).unwrap();
    assert!(next.excluded() && !card.excluded());
    let mut other = contact(3, PointerPhase::Up, 73.);
    other.button = Some(crate::interact::PointerButton::Secondary);
    p.route(viewport(), other.at.unwrap(), Some(other)).unwrap();
    p.advance(Duration::from_millis(200));
    assert_eq!(
        route(3, PointerPhase::Move, 60.),
        Some((Pt { x: 60., y: 5. }, false))
    );
    assert!(next.excluded() && !card.excluded());
    p.handle().complete_frame();
    assert_eq!(
        route(3, PointerPhase::Move, 60.),
        Some((Pt { x: 40., y: 5. }, false))
    );
    assert_eq!(
        route(2, PointerPhase::Down, 73.),
        Some((Pt { x: 3., y: 5. }, true))
    );
    assert_eq!(route(3, PointerPhase::Up, 25.), None);
    assert_eq!(
        route(1, PointerPhase::Up, 25.),
        Some((Pt { x: 25., y: 5. }, false))
    );
    p.positionless(PointerInput::cancel_every());
    route(2, PointerPhase::Move, 25.).unwrap();
    assert!(!card.excluded());
}

#[kithara::test]
fn repeated_reversals_keep_one_sample_and_reject_a_stale_request() {
    let mut p = Presentation::new();
    p.submit("main", vec![endpoint(0.)], None, Duration::ZERO)
        .unwrap();
    for revision in 1..=1000 {
        let now = Duration::from_millis(revision);
        let x = if revision % 2 == 0 { 0. } else { 80. };
        p.advance(now);
        p.complete_frame();
        let before = p.samples(viewport());
        p.submit("main", vec![endpoint(x)], Some(&rule(revision)), now)
            .unwrap();
        let current = p.samples(viewport());
        assert_eq!(current.len(), 1);
        assert_eq!(before[0].state, current[0].state);
    }
    assert_eq!(
        p.submit(
            "main",
            vec![endpoint(0.)],
            Some(&rule(1)),
            Duration::from_secs(2)
        ),
        Err(TransitionError::StaleRevision)
    );
}

#[kithara::test]
fn an_exit_keeps_local_commands_when_the_parent_moves_and_the_destination_repaints() {
    let mut p = Presentation::new();
    let card = endpoint(0.);
    p.submit("main", vec![card.clone()], None, Duration::ZERO)
        .unwrap();
    p.reconcile(
        HashMap::from([(card.key, vec!["art".to_owned()])]),
        &[],
        ArtBackend::Vello,
    );
    let rec = p.recording("art").unwrap();
    rec.keep(
        Rect {
            x: 35.,
            ..viewport()
        },
        &DrawListBuilder::default().finish(),
    );
    let parent = |x| Transform::translate(Pt { x, y: 0. });
    p.paint(viewport(), parent(30.), |_, g| {
        assert_eq!(g.picture(parent(30.))[0].bounds.x, 5.);
    });
    p.slot(2, 3);
    p.complete_frame();
    p.clear_immediate();
    p.paint(viewport(), parent(30.), |_, g| {
        assert!(g.picture(parent(30.)).is_empty())
    });
    let mut request = rule(1);
    request.tracks[0].role = Role::Exit { to: state(80.) };
    p.submit("main", vec![], Some(&request), Duration::ZERO)
        .unwrap();
    assert_eq!(p.slot(0, 2), 1);
    rec.keep(viewport(), &DrawListBuilder::default().finish());
    p.paint(viewport(), parent(60.), |_, g| {
        assert_eq!(g.picture(parent(60.))[0].bounds.x, 5.);
    });
}

#[kithara::test]
fn unpresented_replacement_cannot_become_the_reversal_source() {
    let mut p = Presentation::new();
    let submit = |x, r: Option<&Transition>| p.submit("main", vec![endpoint(x)], r, Duration::ZERO);
    submit(0., None).unwrap();
    p.handle().complete_frame();
    submit(80., None).unwrap();
    submit(20., Some(&rule(1))).unwrap();
    assert_eq!(p.samples(viewport())[0].state, state(0.));
    p.advance(Duration::from_millis(200));
    p.complete_frame();
    assert_eq!(p.samples(viewport())[0].state, state(10.));
}

#[kithara::test]
fn idle_time_before_input_does_not_advance_the_new_track() {
    let mut p = Presentation::new();
    let start = Duration::from_secs(2);
    p.submit("main", vec![endpoint(0.)], None, Duration::ZERO)
        .unwrap();
    p.complete_frame();
    p.advance(start);
    p.submit("main", vec![endpoint(80.)], Some(&rule(1)), Duration::ZERO)
        .unwrap();
    p.advance(start);
    assert_eq!(p.samples(viewport())[0].state, state(0.));
    assert!(p.complete_frame());
}

#[kithara::test]
fn opposite_finite_positions_have_a_finite_midpoint() {
    let left = state(-f32::MAX).pose;
    assert_eq!(left.between(&state(f32::MAX).pose, 0.5).position.0, 0.);
}

#[kithara::test]
fn nested_recording_keeps_only_the_scale_below_the_stage() {
    let mut group = super::Group::default();
    let rec = super::Recording::default();
    let scale = |x| Transform::scale(Pt { x, y: x });
    let bounds = Rect {
        x: 10.,
        w: 20.,
        ..viewport()
    };
    rec.keep_transformed(bounds, &DrawListBuilder::default().finish(), scale(4.));
    group.parts.push(("card".to_owned(), rec.clone()));
    let picture = group.picture(scale(2.));
    assert_eq!(picture[0].map().apply(Pt { x: 20., y: 0. }).x, 45.);
    assert!(picture[0].contains(Pt { x: 44., y: 5. }));
    assert!(!picture[0].contains(Pt { x: 46., y: 5. }));
    rec.keep_transformed(bounds, &DrawListBuilder::default().finish(), scale(2.));
    assert_eq!(group.picture(scale(2.))[0].axes, Transform::IDENTITY);
}

#[kithara::test]
fn refused_frame_keeps_the_display_and_allows_the_same_revision_to_retry() {
    let mut p = Presentation::new();
    let card = endpoint(0.);
    p.submit("main", vec![card.clone()], None, Duration::ZERO)
        .unwrap();
    let draw = |p: &Presentation, x| {
        p.reconcile(
            HashMap::from([(card.key.clone(), vec!["card".to_owned()])]),
            &[],
            ArtBackend::Iced,
        );
        p.recording("card").unwrap().keep(
            Rect { x, ..viewport() },
            &DrawListBuilder::default().finish(),
        );
    };
    draw(&p, 5.);
    p.try_complete_frame().unwrap();
    let mut request = rule(1);
    request.tracks[0].input = InputPolicy::Blocked;
    let submit =
        |p: &Presentation| p.submit("main", vec![endpoint(80.)], Some(&request), Duration::ZERO);
    submit(&p).unwrap();
    draw(&p, 20.);
    p.paint(viewport(), Transform::IDENTITY, |_, g| {
        assert_eq!(g.picture(Transform::IDENTITY)[0].bounds.x, 20.);
        g.refused.set(()).unwrap()
    });
    let refused = p.try_complete_frame().unwrap_err();
    assert_eq!(refused.revision, 1);
    assert!(matches!(
        refused.cause,
        super::AdmissionError::Plan(TransitionError::Unsupported {
            operation: "offscreen dimensions",
            ..
        })
    ));
    assert_eq!(p.samples(viewport())[0].state, state(0.));
    p.paint(viewport(), Transform::IDENTITY, |_, g| {
        assert_eq!(g.picture(Transform::IDENTITY)[0].bounds.x, 5.)
    });
    submit(&p).unwrap();
    draw(&p, 20.);
    assert!(p.try_complete_frame().unwrap());
    let recording = p.recording("card").unwrap();
    assert!(recording.blocked());
    assert!(
        p.submit(
            "main",
            vec![endpoint(5.), endpoint(8.)],
            Some(&rule(2)),
            Duration::ZERO
        )
        .is_err()
    );
    p.advance(Duration::from_secs(1));
    assert!(!p.try_complete_frame().unwrap());
    assert!(!recording.blocked());
}
