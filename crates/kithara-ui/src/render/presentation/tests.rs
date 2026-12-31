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
fn key(s: &str) -> LayerKey {
    LayerKey::try_new(s).unwrap()
}
fn endpoint(x: f32) -> Endpoint {
    Endpoint::new(key("card"), state(x), false)
}
fn rect(x: f32, w: f32) -> Rect {
    Rect {
        x,
        y: 0.,
        w,
        h: 60.,
    }
}
fn rule(revision: u64) -> Transition {
    let timing = Timing::builder().duration(ms(400)).build();
    let track = Track {
        key: key("card"),
        timing,
        input: InputPolicy::Destination,
        role: Role::Shared,
    };
    Transition {
        scope: "main".into(),
        revision,
        tracks: vec![track],
    }
}

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
impl Presentation {
    fn set(&self, target: Vec<Endpoint>, rule: Option<&Transition>) -> Result<(), TransitionError> {
        self.submit("main", target, rule, Duration::ZERO)
    }
    fn request(&self, x: f32, rule: &Transition) -> Result<(), TransitionError> {
        self.set(vec![endpoint(x)], Some(rule))
    }
    fn initial(x: f32) -> Self {
        let p = Self::new();
        p.set(vec![endpoint(x)], None).unwrap();
        p.show();
        p
    }
    fn draw(&self) {
        self.paint(rect(0., 100.), Transform::IDENTITY, |_, _| {});
    }
    fn show(&self) -> bool {
        self.draw();
        self.try_complete_frame().unwrap()
    }
    fn record(&self, backend: ArtBackend, paths: &[&str], x: f32) {
        let recordings = paths.iter().map(|name| (key(name), vec![name.to_string()]));
        self.reconcile(recordings.collect(), &[], backend, paths.len() + 1);
        let list = DrawListBuilder::default().finish();
        for name in paths {
            let rec = self.recording(name).unwrap();
            rec.keep_transformed(rect(x, 20.), &list, Transform::IDENTITY);
        }
    }
    fn snapshot(&self) -> Vec<super::flight::Sample> {
        self.samples(rect(0., 100.))
    }
}

#[kithara::test]
fn reverse_starts_at_last_displayed_pose_and_stops_after_acknowledgement() {
    let p = Presentation::initial(0.);
    p.request(80., &rule(1)).unwrap();
    p.advance(ms(100));
    p.draw();
    p.advance(ms(150));
    p.draw();
    assert!(p.try_complete_frame().unwrap());
    p.request(0., &rule(2)).unwrap();
    let point = Pt { x: 26., y: 1. };
    assert_eq!(p.snapshot()[0].local(point).unwrap().x, 6.);
    p.advance(ms(350));
    assert_eq!(p.snapshot()[0].state.pose.position.0, 10.);
    p.advance(ms(950));
    assert!(p.needs_frame());
    assert!(!p.show());
    for _ in 0..2 {
        p.advance(ms(950));
        assert!(!p.needs_frame());
    }
}

#[kithara::test]
fn duplicate_destination_does_not_replace_the_active_revision() {
    let p = Presentation::initial(0.);
    p.request(80., &rule(1)).unwrap();
    let duplicate = vec![endpoint(0.), endpoint(2.)];
    let error = p.set(duplicate, Some(&rule(2))).unwrap_err();
    assert!(matches!(error, TransitionError::Duplicate { .. }));
    p.request(80., &rule(1)).unwrap();
    assert!(p.needs_frame());
}

#[kithara::test]
fn delay_arms_one_deadline_and_reveal_keeps_the_anchor() {
    let p = Presentation::new();
    let mut source = endpoint(0.);
    source.state.clip = Some(rect(0., 0.));
    let mut target = endpoint(80.);
    target.state.clip = Some(rect(0., 80.));
    target.state.opacity = 0.5;
    let anchor = Endpoint::new(key("anchor"), state(90.), false);
    let mut request = rule(1);
    request.tracks[0].timing.delay = ms(50);
    let mut fixed = request.tracks[0].clone();
    fixed.key = anchor.key.clone();
    request.tracks.push(fixed);
    p.set(vec![anchor.clone(), source], None).unwrap();
    p.show();
    p.submit("main", vec![target, anchor], Some(&request), ms(10))
        .unwrap();
    assert!(!p.show());
    assert_eq!(p.next_deadline(), Some(ms(60)));
    p.advance(ms(59));
    assert!(!p.needs_frame());
    for i in 0..=4 {
        p.advance(ms(60 + i * 100));
        assert_eq!(p.next_deadline(), None);
        let sample = p.snapshot();
        assert_eq!(sample.len(), 2);
        let distance = [0., 20., 40., 60., 80.][usize::try_from(i).unwrap()];
        assert_eq!(sample[0].state.pose.position.0, distance);
        assert_eq!(sample[0].state.clip.unwrap().w, distance);
        assert_eq!(sample[0].state.opacity, 1. - distance / 160.);
        assert_eq!(sample[1].state.pose.position.0, 90.);
        assert_eq!(p.show(), i < 4);
    }
}

#[kithara::test]
fn an_immediate_rule_ignores_its_delay_and_rejects_reuse_with_changed_data() {
    let p = Presentation::initial(0.);
    let mut request = rule(2);
    request.tracks[0].timing.duration = Duration::ZERO;
    request.tracks[0].timing.delay = Duration::MAX;
    p.request(80., &request).unwrap();
    assert!(!p.show());
    assert_eq!(p.next_deadline(), None);
    for invalid in [rule(1), rule(2)] {
        let result = p.request(20., &invalid);
        assert_eq!(result, Err(TransitionError::StaleRevision));
    }
    assert_eq!(p.snapshot()[0].state.pose.position.0, 80.);
}

#[kithara::test]
fn omitted_exits_count_toward_capacity_and_retire_on_acknowledgement() {
    let p = Presentation::new();
    let source: Vec<_> = (0..64)
        .map(|i| Endpoint::new(key(&i.to_string()), state(0.), false))
        .collect();
    p.set(source.clone(), None).unwrap();
    p.show();
    let mut oversized = source.clone();
    oversized.push(endpoint(20.));
    let capacity = Err(TransitionError::Capacity { count: 65 });
    assert_eq!(p.set(oversized, None), capacity);
    let mut request = rule(1);
    request.tracks[0].role = Role::Enter { from: state(0.) };
    assert_eq!(p.request(40., &request), capacity);
    assert_eq!(p.snapshot().len(), 64);
    request.tracks[0].key = source[0].key.clone();
    request.tracks[0].role = Role::Shared;
    p.set(vec![source[0].clone()], Some(&request)).unwrap();
    p.advance(ms(200));
    let samples = p.snapshot();
    assert_eq!(samples.len(), 64);
    assert!(
        samples[1..]
            .iter()
            .all(|s| s.state.opacity == 0.5 && s.input == InputPolicy::Blocked)
    );
    p.advance(Duration::from_secs(2));
    assert!(!p.show());
    assert_eq!(p.snapshot().len(), 1);
}

#[kithara::test]
fn invalid_track_data_never_changes_the_displayed_endpoint() {
    let p = Presentation::initial(0.);
    let mut bad = endpoint(40.);
    bad.state.clip = Some(rect(0., -1.));
    let mut invalid = endpoint(40.);
    invalid.state.opacity = f32::NAN;
    for target in [bad, invalid, endpoint(f32::INFINITY)] {
        assert!(matches!(
            p.set(vec![target], Some(&rule(1))),
            Err(TransitionError::InvalidState { .. })
        ));
    }
    let mut extreme = endpoint(0.);
    extreme.state.pose.anchor.0 = f32::MAX;
    extreme.state.pose.rotation = 360.;
    assert!(p.set(vec![extreme], Some(&rule(1))).is_err());
    let mut wrong = rule(1);
    wrong.tracks[0].role = Role::Enter { from: state(0.) };
    assert!(matches!(
        p.request(80., &wrong),
        Err(TransitionError::WrongRole { .. })
    ));
    assert_eq!(p.snapshot()[0].state, state(0.));
}
fn contact(id: u64, phase: PointerPhase, x: f32) -> PointerInput {
    PointerInput::new(PointerId::finger(id), None, phase, Some(Pt { x, y: 5. }), 1)
}

#[kithara::test]
fn captured_motion_follows_the_key_outside_the_clip_and_navigation_preempts_only_inside() {
    let p = Presentation::new();
    use PointerPhase::{Down, Move, Up};
    let next = Endpoint::new(key("next"), state(70.), false);
    p.set(vec![endpoint(0.), next.clone()], None).unwrap();
    p.record(ArtBackend::Vello, &["card", "next"], 0.);
    p.show();
    let mut request = rule(1);
    let mut nav = request.tracks[0].clone();
    nav.key = next.key.clone();
    nav.input = InputPolicy::Navigation;
    request.tracks.push(nav);
    p.set(vec![endpoint(40.), next], Some(&request)).unwrap();
    p.show();
    let route = |id, phase, x| {
        if phase == Down {
            let name = if x >= 70. { "next" } else { "card" };
            p.recording(name).unwrap().claimed.set(true);
        }
        p.route(Pt { x, y: 5. }, Some(contact(id, phase, x)))
            .map(|(pt, cancel)| (pt.x, cancel))
    };
    assert_eq!(route(1, Down, 52.), Some((52., false)));
    assert_eq!(route(2, Down, 73.), Some((3., false)));
    let card = p.recording("card").unwrap();
    let next = p.recording("next").unwrap();
    assert!(card.excluded() && !next.excluded());
    route(2, Up, 73.).unwrap();
    route(3, Down, 5.).unwrap();
    assert!(next.excluded() && !card.excluded());
    let mut other = contact(3, Up, 73.);
    other.button = Some(crate::interact::PointerButton::Secondary);
    p.pointer(other).unwrap();
    p.advance(ms(200));
    assert_eq!(route(3, Move, 60.), Some((60., false)));
    assert!(next.excluded() && !card.excluded());
    p.show();
    assert_eq!(route(3, Move, 60.), Some((40., false)));
    assert_eq!(route(2, Down, 73.), Some((3., true)));
    assert_eq!(route(3, Up, 25.), None);
    assert_eq!(route(1, Up, 25.), Some((25., false)));
    p.reset_contacts();
    route(2, Move, 25.).unwrap();
    assert!(!card.excluded());
}

#[kithara::test]
fn repeated_reversals_keep_one_sample_and_reject_a_stale_request() {
    let p = Presentation::initial(0.);
    for revision in 1..=1000 {
        let now = ms(revision);
        let x = if revision % 2 == 0 { 0. } else { 80. };
        p.advance(now);
        p.show();
        let before = p.snapshot();
        p.request(x, &rule(revision)).unwrap();
        let current = p.snapshot();
        assert_eq!(current.len(), 1);
        assert_eq!(before[0].state, current[0].state);
    }
    assert_eq!(p.request(0., &rule(1)), Err(TransitionError::StaleRevision));
}

#[kithara::test]
fn an_exit_keeps_local_commands_when_the_parent_moves_and_the_destination_repaints() {
    let p = Presentation::new();
    p.set(vec![endpoint(0.)], None).unwrap();
    p.record(ArtBackend::Vello, &["card"], 35.);
    let rec = p.recording("card").unwrap();
    let parent = |x| Transform::translate(Pt { x, y: 0. });
    assert_eq!(p.slot(4), 2);
    let mut image = None;
    p.paint(rect(0., 100.), parent(30.), |_, g| {
        image = Some(kithara_platform::sync::Arc::downgrade(&g.picture[0].list));
        assert_eq!(g.picture[0].bounds.x, 5.);
    });
    p.try_complete_frame().unwrap();
    p.clear_immediate();
    p.paint(rect(0., 100.), parent(30.), |_, g| {
        assert!(g.picture.is_empty())
    });
    let mut request = rule(1);
    request.tracks[0].role = Role::Exit { to: state(80.) };
    p.set(vec![], Some(&request)).unwrap();
    assert_eq!(p.slot(2), 1);
    let list = DrawListBuilder::default().finish();
    rec.keep_transformed(rect(0., 100.), &list, Transform::IDENTITY);
    p.paint(rect(0., 100.), parent(60.), |_, g| {
        assert_eq!(g.picture[0].bounds.x, 5.);
    });
    assert!(p.try_complete_frame().unwrap());
    let image = image.unwrap();
    assert!(image.upgrade().is_some());
    p.advance(ms(400));
    assert!(!p.show());
    assert!(image.upgrade().is_none());
}

#[kithara::test]
fn unpresented_replacement_cannot_become_the_reversal_source() {
    let p = Presentation::initial(0.);
    p.set(vec![endpoint(80.)], None).unwrap();
    p.request(20., &rule(1)).unwrap();
    assert_eq!(p.snapshot()[0].state, state(0.));
    p.advance(ms(200));
    p.show();
    assert_eq!(p.snapshot()[0].state, state(10.));
}

#[kithara::test]
fn idle_time_before_input_does_not_advance_the_new_track() {
    let p = Presentation::initial(0.);
    let start = ms(2000);
    p.advance(start);
    p.request(80., &rule(1)).unwrap();
    p.advance(start);
    assert_eq!(p.snapshot()[0].state, state(0.));
    assert!(p.show());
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
    let bounds = rect(10., 20.);
    rec.keep_transformed(bounds, &DrawListBuilder::default().finish(), scale(4.));
    group.parts.push(("card".to_owned(), rec.clone()));
    group.record(scale(2.));
    let picture = &group.picture;
    assert_eq!(picture[0].map().apply(Pt { x: 20., y: 0. }).x, 45.);
    assert!(picture[0].contains(Pt { x: 44., y: 5. }));
    assert!(!picture[0].contains(Pt { x: 46., y: 5. }));
    rec.keep_transformed(bounds, &DrawListBuilder::default().finish(), scale(2.));
    group.record(scale(2.));
    assert_eq!(group.picture[0].axes, Transform::IDENTITY);
}

#[kithara::test]
fn refused_frame_keeps_the_display_and_allows_the_same_revision_to_retry() {
    let p = Presentation::new();
    p.set(vec![endpoint(0.)], None).unwrap();
    let draw = |x| p.record(ArtBackend::Iced, &["card"], x);
    draw(5.);
    p.show();
    let pointer = |phase| p.pointer(contact(1, phase, 6.));
    p.recording("card").unwrap().claimed.set(true);
    pointer(PointerPhase::Down).unwrap();
    let mut request = rule(1);
    request.tracks[0].input = InputPolicy::Blocked;
    let submit = || p.request(80., &request);
    submit().unwrap();
    draw(20.);
    p.paint(rect(0., 100.), Transform::IDENTITY, |_, g| {
        assert_eq!(g.picture[0].bounds.x, 20.);
        g.refused.set(()).unwrap()
    });
    let refused = p.try_complete_frame().unwrap_err();
    assert_eq!(refused.revision, 1);
    assert!(pointer(PointerPhase::Up).is_some());
    assert!(matches!(
        refused.cause,
        super::AdmissionError::Plan(TransitionError::Unsupported {
            operation: "group renderer or texture dimensions",
            ..
        })
    ));
    assert_eq!(p.snapshot()[0].state, state(0.));
    let mut stale = None;
    p.paint(rect(0., 100.), Transform::IDENTITY, |_, g| {
        assert_eq!(g.picture[0].bounds.x, 5.);
        stale = Some(g.refused.clone());
    });
    submit().unwrap();
    draw(20.);
    stale.unwrap().set(()).unwrap();
    assert!(p.show());
    let recording = p.recording("card").unwrap();
    assert!(recording.blocked());
    assert!(
        p.set(vec![endpoint(5.), endpoint(8.)], Some(&rule(2)))
            .is_err()
    );
    p.advance(Duration::from_secs(1));
    assert!(!p.show());
    assert!(!recording.blocked());
}
