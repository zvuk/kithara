use kithara_platform::{sync::Arc, time::Duration};
use kithara_test_utils::kithara;

use super::super::{
    AdmissionError::Plan, Endpoint, InputPolicy, LayerKey, LayerState, Presentation, Role, Timing,
    Track, Transition, TransitionError,
};
use crate::{
    draw::{DrawList, DrawListBuilder, Pt, Rect, Transform},
    interact::{PointerPhase, mouse},
    render::ArtBackend,
    source::SourceResolver as _,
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
    let (y, h) = (0., 60.);
    Rect { x, y, w, h }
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
    fn draw(&self) {
        self.paint(rect(0., 100.), Transform::IDENTITY, |_, _, _| {});
    }

    fn initial(x: f32) -> Self {
        let p = Self::new();
        p.set(vec![endpoint(x)], None).unwrap();
        p.show();
        p
    }

    fn record(&self, backend: ArtBackend, x: f32) -> super::Recording {
        let parts = [(key("card"), vec![("card".into(), 1)])];
        self.reconcile(parts.into(), &[], backend, 2);
        let rec = self.recording("card").unwrap();
        rec.keep_transformed(rect(x, 20.), &DrawList::default(), Transform::IDENTITY);
        rec
    }

    fn request(&self, x: f32, rule: &Transition) -> Result<(), TransitionError> {
        self.set(vec![endpoint(x)], Some(rule))
    }

    fn set(&self, target: Vec<Endpoint>, rule: Option<&Transition>) -> Result<(), TransitionError> {
        self.submit("main", target, rule, Duration::ZERO)
    }

    fn show(&self) -> bool {
        self.draw();
        self.try_complete_frame().unwrap()
    }

    fn snapshot(&self) -> Vec<super::Sample> {
        self.inner.borrow().samples(rect(0., 100.))
    }
}

#[kithara::test]
fn reverse_skips_the_unpresented_endpoint_and_stops_after_acknowledgement() {
    let p = Presentation::initial(0.);
    let r = p.record(ArtBackend::Vello, 0.);
    p.draw();
    p.discard_frame();
    p.request(80., &rule(1)).unwrap();
    p.advance(ms(100));
    p.draw();
    p.advance(ms(150));
    p.draw();
    assert!(p.try_complete_frame().unwrap());
    let point = Pt { x: 26., y: 1. };
    p.hover(point);
    assert_eq!(r.point().unwrap().x, 6.);
    r.claimed.set(true);
    p.admitted(mouse(PointerPhase::Down, Some(point)));
    p.set(vec![endpoint(80.)], None).unwrap();
    p.request(0., &rule(2)).unwrap();
    assert_eq!(p.snapshot()[0].hit(point, "main", None).unwrap().0.x, 6.);
    p.advance(ms(350));
    assert_eq!(p.snapshot()[0].layer.state, state(10.));
    p.advance(ms(950));
    assert!(p.needs_frame());
    assert!(!p.show());
    p.advance(ms(950));
    assert!(!p.needs_frame());
    p.hover(Pt { x: 45., ..point });
    assert_eq!(r.point().unwrap().x, 45.);
    let next = p.replacement().recording("card").unwrap();
    assert_eq!(next.point().unwrap().x, 6.);
}

#[kithara::test]
fn delay_arms_one_deadline_and_reveal_keeps_the_anchor() {
    let p = Presentation::new();
    let (mut source, mut target) = (endpoint(0.), endpoint(80.));
    source.state.clip = Some(rect(0., 0.));
    target.state.clip = Some(rect(0., 80.));
    target.state.opacity = 0.5;
    let anchor = Endpoint::new(key("anchor"), state(90.), false);
    let mut request = rule(1);
    request.tracks[0].timing.delay = ms(50);
    request.tracks.push(request.tracks[0].clone());
    request.tracks[1].key = anchor.key.clone();
    p.set(vec![anchor.clone(), source], None).unwrap();
    p.show();
    p.submit("main", vec![target, anchor], Some(&request), ms(10))
        .unwrap();
    assert!(!p.show());
    assert_eq!(p.next_deadline(), Some(ms(60)));
    p.advance(ms(59));
    assert!(!p.needs_frame());
    for (i, distance) in (0..).zip([0., 20., 40., 60., 80.]) {
        p.advance(ms(60 + i * 100));
        assert_eq!(p.next_deadline(), None);
        let sample = p.snapshot();
        assert_eq!(sample.len(), 2);
        assert_eq!(sample[0].layer.state.pose.position.0, distance);
        assert_eq!(sample[0].layer.state.clip.unwrap().w, distance);
        assert_eq!(sample[0].layer.state.opacity, 1. - distance / 160.);
        assert_eq!(sample[1].layer.state.pose.position.0, 90.);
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
    assert_eq!(p.snapshot()[0].layer.state.pose.position.0, 80.);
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
    for exit in &samples[1..] {
        assert_eq!(exit.layer.state.opacity, 0.5);
        assert_eq!(exit.input, InputPolicy::Blocked);
    }
    p.advance(Duration::from_secs(2));
    assert!(!p.show());
    assert_eq!(p.snapshot().len(), 1);
}

#[kithara::test]
fn invalid_track_data_never_changes_the_displayed_endpoint() {
    let p = Presentation::initial(0.);
    let (mut bad, mut invalid) = (endpoint(40.), endpoint(40.));
    bad.state.clip = Some(rect(0., -1.));
    invalid.state.opacity = f32::NAN;
    for target in [bad, invalid, endpoint(f32::INFINITY)] {
        let error = p.set(vec![target], Some(&rule(1))).unwrap_err();
        assert!(matches!(error, TransitionError::InvalidState { .. }));
    }
    let left = state(-f32::MAX).pose;
    assert_eq!(left.between(&state(f32::MAX).pose, 0.5).position.0, 0.);
    let mut extreme = endpoint(0.);
    extreme.state.pose.anchor.0 = f32::MAX;
    extreme.state.pose.rotation = 360.;
    assert!(p.set(vec![extreme], Some(&rule(1))).is_err());
    let mut wrong = rule(1);
    wrong.tracks[0].role = Role::Enter { from: state(0.) };
    let error = p.request(80., &wrong).unwrap_err();
    assert_eq!(error, TransitionError::WrongRole { key: key("card") });
    assert_eq!(p.snapshot()[0].layer.state, state(0.));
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
        assert_eq!(before[0].layer.state, current[0].layer.state);
    }
    assert_eq!(p.request(0., &rule(1)), Err(TransitionError::StaleRevision));
}

#[kithara::test]
fn an_exit_keeps_local_commands_when_the_parent_moves_and_the_destination_repaints() {
    let p = Presentation::new();
    p.set(vec![endpoint(0.)], None).unwrap();
    let rec = p.record(ArtBackend::Vello, 35.);
    let mut doc = crate::hosts::drop_fixture::compiled();
    let mut list = DrawListBuilder::default();
    let art = Arc::get_mut(&mut doc.art).unwrap();
    let assets = crate::builtin::resolver();
    let png = assets.bytes(None, "sprites/spinner.png").unwrap();
    let sheet = Arc::new(crate::render::Sheet::cut("x", &png.bytes, 1, 1).unwrap());
    let photo = sheet.frame(0).unwrap();
    let pixels = Arc::downgrade(photo.rgba().unwrap());
    list.image(photo.clone(), rect(0., 10.));
    art.assets.pictures.sheets.insert("x".into(), (1, sheet));
    rec.keep_transformed(rect(35., 20.), &list.finish(), Transform::IDENTITY);
    let parent = |x| Transform::translate(Pt { x, y: 0. });
    assert_eq!(p.slot(4), 2);
    let drawn = |x| {
        p.paint(rect(0., 100.), parent(x), |_, _, g| {
            assert_eq!(g.picture[0].bounds.x, 5.);
        });
    };
    drawn(30.);
    p.try_complete_frame().unwrap();
    p.clear_immediate();
    p.paint(rect(0., 100.), parent(30.), |_, _, g| {
        assert!(g.picture.is_empty());
    });
    let mut request = rule(1);
    request.tracks[0].role = Role::Exit { to: state(80.) };
    p.set(vec![], Some(&request)).unwrap();
    assert_eq!(p.slot(2), 1);
    assert!(p.try_complete_frame().unwrap());
    rec.keep_transformed(rect(0., 100.), &DrawList::default(), Transform::IDENTITY);
    p.inner.borrow_mut().document = Some(doc.into());
    drawn(60.);
    assert!(p.try_complete_frame().unwrap());
    p.advance(ms(400));
    let old = p.peer("main");
    old.set(vec![], None).unwrap();
    old.reconcile([].into(), &[], ArtBackend::Vello, 0);
    old.draw();
    p.submit("other", vec![], None, ms(400)).unwrap();
    p.inner.borrow_mut().others.push(old);
    p.reconcile([].into(), &[], ArtBackend::Vello, 0);
    assert!(pixels.upgrade().is_some());
    assert!(!p.show());
    assert!(pixels.upgrade().is_none());
}

#[kithara::test]
fn nested_recording_keeps_only_the_scale_below_the_stage() {
    let (mut group, rec) = (super::Group::default(), super::Recording::default());
    let scale = |x| Transform::scale(Pt { x, y: x });
    let bounds = rect(10., 20.);
    rec.keep_transformed(bounds, &DrawList::default(), scale(4.));
    group.parts.push(("card".to_owned(), 1));
    let members = [("card".to_owned(), rec.clone())].into();
    group.record(scale(2.), &members);
    let picture = &group.picture;
    assert_eq!(picture[0].map().apply(Pt { x: 20., y: 0. }).x, 45.);
    let hit = |x| picture[0].project(Pt { x, y: 5. }, false).is_some();
    assert!(hit(44.) && !hit(46.));
    rec.keep_transformed(bounds, &DrawList::default(), scale(2.));
    group.record(scale(2.), &members);
    assert_eq!(group.picture[0].axes, Transform::IDENTITY);
}

#[kithara::test]
fn refused_frame_keeps_the_display_and_allows_the_same_revision_to_retry() {
    let p = Presentation::initial(0.);
    let draw = |x| p.record(ArtBackend::Iced, x);
    let shown = || {
        p.displayed.borrow().as_ref().unwrap().groups[&key("card")].picture[0]
            .bounds
            .x
    };
    draw(5.);
    p.show();
    let refuse = |x| {
        let r = draw(x);
        p.paint(rect(0., 100.), Transform::IDENTITY, |_, _, g| {
            assert_eq!(g.picture[0].bounds.x, x);
            g.refused.set(()).unwrap();
        });
        (r, p.try_complete_frame().unwrap_err())
    };
    let (rebuilt, _) = refuse(5.);
    let at = Pt { x: 6., y: 1. };
    p.hover(at);
    assert_eq!(rebuilt.point(), Some(at));
    for (revision, x, last) in [(1, 20., 5.), (2, 30., 20.)] {
        let mut request = rule(revision);
        request.tracks[0].input = InputPolicy::Blocked;
        let submit = || p.request(x, &request).unwrap();
        submit();
        let (_, refused) = refuse(x);
        assert_eq!(refused.revision, revision);
        let Plan(cause) = refused.cause else { panic!() };
        assert!(matches!(cause, TransitionError::Unsupported { .. }));
        assert_eq!(shown(), last);
        assert_eq!(p.snapshot()[0].layer.state, state(0.));
        if revision == 1 {
            p.draw();
        }
        submit();
        let recording = draw(x);
        assert!(p.show());
        if revision == 1 {
            assert_eq!(shown(), last);
            assert!(p.try_complete_frame().unwrap());
        }
        assert_eq!(shown(), x);
        assert!(recording.blocked());
        submit();
        assert!(p.needs_frame());
    }
    let duplicate = vec![endpoint(5.), endpoint(8.)];
    let error = p.set(duplicate, Some(&rule(2))).unwrap_err();
    assert_eq!(error, TransitionError::Duplicate { key: key("card") });
    p.advance(ms(1000));
    assert!(!p.show());
    assert!(!p.recording("card").unwrap().blocked());
}
