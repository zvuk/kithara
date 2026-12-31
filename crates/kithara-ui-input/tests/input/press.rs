use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui_draw::{Pt, Rect};
use kithara_ui_input::{
    Hit, MOUSE, PointerButton, PointerId, PointerInput, PointerOwnership, PointerPhase as P,
    PressError, PressEvent,
    PressKind::{self as K, Activate, Cancel, DoubleActivate, Down, LongPress, Repeat, Up},
    PressPolicy, PressState, RepeatPolicy, RepeatStage,
};

const MS: fn(u64) -> Duration = Duration::from_millis;
const A: PointerId = PointerId::finger(1);
const B: PointerId = PointerId::finger(2);

fn square(w: f32) -> Rect {
    let (x, y, h) = (0., 0., w);
    Rect { x, y, w, h }
}

fn stages(pairs: &[(u64, u64)]) -> Result<RepeatPolicy, PressError> {
    let stage = |&(s, i)| RepeatStage {
        start: MS(s),
        interval: MS(i),
    };
    RepeatPolicy::new(pairs.iter().map(stage).collect())
}

macro_rules! check_trace {
    ($r:ident; $($kind:ident @ $time:expr),+) => { $r.check([$(($kind,$time)),+]) };
}

struct Trace {
    state: PressState,
    policy: PressPolicy,
    events: Vec<PressEvent>,
}

impl Trace {
    fn new(hold: Option<u64>, pairs: &[(u64, u64)], double: bool) -> Self {
        let repeat = (!pairs.is_empty())
            .then(|| stages(pairs).unwrap_or_else(|e| panic!("valid press fixture: {e:?}")));
        let policy = PressPolicy::new(hold.map(MS), repeat, double.then(|| MS(250)), 5.)
            .unwrap_or_else(|e| panic!("valid press fixture: {e:?}"));
        Self {
            state: PressState::default(),
            policy,
            events: vec![],
        }
    }

    fn at(&mut self, id: PointerId, phase: P, t: u64, x: f32) -> PointerOwnership {
        let at = Some(Pt { x, y: 0. });
        self.send(PointerInput::new(id, None, phase, at, 1), t)
    }

    fn check<const N: usize>(&self, expected: [(K, u64); N]) {
        let events = self.events.iter().map(|e| (e.kind, e.at.as_millis()));
        let expected = expected.map(|(k, t)| (k, u128::from(t)));
        assert_eq!(events.collect::<Vec<_>>(), expected);
        assert!(!self.state.is_pressed());
        assert_eq!(self.state.next_deadline(), None);
    }

    fn frame(&mut self, t: u64) {
        self.state
            .drain_through(&self.policy, MS(t), |e| self.events.push(e));
    }

    fn send(&mut self, p: PointerInput, t: u64) -> PointerOwnership {
        let hit = Hit::new(p.at, square(100.));
        let mut emit = |e| self.events.push(e);
        self.state.drain_before(&self.policy, MS(t), &mut emit);
        self.state.input(&self.policy, p, hit, MS(t), emit)
    }

    fn tap(&mut self, id: PointerId, t: u64, x: f32) {
        self.at(id, P::Down, t, x);
        self.at(id, P::Up, t, x);
    }
}

#[kithara::test]
fn invalid_policies_report_the_offending_field_and_stage() {
    assert_eq!(stages(&[]).unwrap_err(), PressError::EmptyStages);
    for (s, index) in [
        (&[(0, 1)][..], 0),
        (&[(1, 1), (1, 2)], 1),
        (&[(2, 1), (1, 1)], 1),
    ] {
        assert_eq!(stages(s).unwrap_err(), PressError::StageStart { index });
    }
    let invalid = stages(&[(1, 1), (2, 0)]).unwrap_err();
    assert_eq!(invalid, PressError::Interval { index: 1 });
    let build = |h, d, t| PressPolicy::new(h, None, d, t).unwrap_err();
    assert_eq!(build(Some(MS(0)), None, 0.), PressError::Hold);
    assert_eq!(build(None, Some(MS(0)), 0.), PressError::Window);
    for t in [-1., f32::NAN, f32::INFINITY] {
        assert_eq!(build(None, None, t), PressError::Tolerance);
    }
}

#[kithara::test]
fn late_frames_preserve_cadence_and_terminals_win_equality() {
    for (phase, end) in [(P::Up, Up), (P::Cancel, Cancel)] {
        for redraw in [false, true] {
            let mut r = Trace::new(None, &[(300, 100), (600, 50)], false);
            r.at(A, P::Down, 0, 0.);
            r.at(A, P::Move, 1, 200.);
            assert!(r.state.can_yield_to_scroll());
            if redraw {
                r.frame(660);
                r.frame(660);
                assert!(!r.state.can_yield_to_scroll());
                assert_eq!(r.state.next_deadline(), Some(MS(700)));
            }
            assert_eq!(r.at(A, phase, 700, 0.), PointerOwnership::Release);
            r.frame(900);
            check_trace!(r; Down @ 0, Repeat @ 300, Repeat @ 400, Repeat @ 500, Repeat @ 600, Repeat @ 650, end @ 700);
        }
    }
}

#[kithara::test]
fn stage_offsets_replace_an_off_cadence_deadline_relative_to_down() {
    let mut r = Trace::new(None, &[(10, 30), (25, 10)], false);
    r.at(A, P::Down, 100, 0.);
    r.at(A, P::Up, 145, 0.);
    check_trace!(r; Down @ 100, Repeat @ 110, Repeat @ 125, Repeat @ 135, Up @ 145);
}

#[kithara::test]
fn hold_and_repeat_are_exclusive_and_release_can_preempt_both() {
    let held = [(400, LongPress, 400), (500, LongPress, 500)];
    for (hold, winner, t) in held.into_iter().chain([(600, Repeat, 500)]) {
        let mut r = Trace::new(Some(hold), &[(500, 1000)], true);
        r.at(A, P::Down, 0, 0.);
        r.at(A, P::LongPress, 10, 0.);
        r.at(A, P::Up, 1200, 0.);
        r.check([(Down, 0), (winner, t), (Up, 1200)]);
    }
    let mut r = Trace::new(Some(500), &[(500, 1)], false);
    r.at(A, P::Down, 0, 0.);
    r.at(A, P::DoubleClick, 500, 0.);
    r.check([(Down, 0), (Up, 500), (Activate, 500)]);
}

#[kithara::test]
fn motion_and_release_test_closed_euclidean_tolerance() {
    for phase in [P::Move, P::MoveLongPress, P::Up] {
        let mut r = Trace::new(Some(20), &[], false);
        r.at(A, P::Down, 0, 0.);
        let at = Some(Pt { x: 4., y: 4. });
        r.send(PointerInput::new(A, None, phase, at, 1), 10);
        r.at(A, P::Up, 30, 0.);
        r.check([(Down, 0), (Up, if phase == P::Up { 10 } else { 30 })]);
    }
    let mut r = Trace::new(Some(20), &[], false);
    r.at(A, P::Down, 0, 0.);
    let at = Some(Pt { x: 3., y: 4. });
    r.send(PointerInput::new(A, None, P::Move, at, 1), 20);
    r.at(A, P::Up, 5000, 0.);
    r.check([(Down, 0), (LongPress, 20), (Up, 5000)]);
}

#[kithara::test]
fn only_the_admitted_primary_contact_can_end_a_press() {
    let mut r = Trace::new(None, &[], false);
    assert_eq!(r.at(A, P::Down, 0, 101.), PointerOwnership::Unchanged);
    for phase in [P::Down, P::Up] {
        let secondary = Some(PointerButton::Secondary);
        let at = Some(Pt { x: 1., y: 1. });
        r.send(PointerInput::new(A, secondary, phase, at, 1), 0);
        if phase == P::Down {
            assert_eq!(r.at(A, P::Down, 0, 0.), PointerOwnership::Claim);
        }
    }
    r.at(A, P::Down, 1, 0.);
    r.tap(B, 2, 0.);
    r.at(B, P::Cancel, 3, 0.);
    assert!(r.state.is_pressed());
    assert_eq!(r.state.next_deadline(), None);
    r.send(PointerInput::new(A, None, P::Up, None, 1), 4);
    r.at(A, P::Up, 5, 0.);
    r.check([(Down, 0), (Up, 4), (Activate, 4)]);
    let primary = |e: &PressEvent| e.contact == A && e.button == PointerButton::Primary;
    assert!(r.events.iter().all(primary));
}

#[kithara::test]
fn second_release_wins_through_expiry_and_triples_leave_one_single() {
    for t in [180, 250] {
        let mut r = Trace::new(None, &[], true);
        r.tap(A, 0, 0.);
        r.at(B, P::Down, 100, 10.);
        r.at(B, P::Move, 150, 5.);
        r.send(PointerInput::new(B, None, P::DoubleClick, None, 2), t);
        r.tap(A, 300, 0.);
        r.frame(550);
        check_trace!(r; Down @ 0, Up @ 0, Down @ 100, Up @ t, DoubleActivate @ t, Down @ 300, Up @ 300, Activate @ 550);
        assert_eq!(r.events[4].contact, B);
    }
}

#[kithara::test]
fn a_second_down_does_not_extend_expiry_or_erase_an_older_single() {
    let mut r = Trace::new(None, &[], true);
    r.tap(A, 0, 0.);
    r.at(B, P::Down, 200, 0.);
    r.at(B, P::Up, 251, 0.);
    r.frame(501);
    check_trace!(r; Down @ 0, Up @ 0, Down @ 200, Activate @ 250, Up @ 251, Activate @ 501);
    let mut r = Trace::new(Some(50), &[(50, 10)], true);
    r.tap(A, 0, 0.);
    r.at(B, P::Down, 200, 0.);
    r.at(B, P::Up, 800, 0.);
    check_trace!(r; Down @ 0, Up @ 0, Down @ 200, Activate @ 250, LongPress @ 250, Up @ 800);
}

#[kithara::test]
fn matching_prefers_the_latest_nearby_release_on_the_same_target_and_kind() {
    let mut r = Trace::new(None, &[], true);
    let mut other = Trace::new(None, &[], true);
    r.tap(A, 0, 0.);
    other.tap(B, 1, 0.);
    r.tap(B, 10, 10.);
    r.tap(MOUSE, 20, 5.);
    r.tap(B, 30, 5.);
    r.frame(300);
    other.frame(300);
    other.check([(Down, 1), (Up, 1), (Activate, 251)]);
    let action = |e: &PressEvent| (e.kind, e.contact, e.at);
    let actions: Vec<_> = r.events.iter().skip(8).map(action).collect();
    let double = (DoubleActivate, B, MS(30));
    let a = (Activate, A, MS(250));
    assert_eq!(actions, [double, a, (Activate, MOUSE, MS(270))]);
}

#[kithara::test]
fn cancellation_and_retirement_clear_only_their_own_pending_work() {
    for active in [false, true] {
        let mut r = Trace::new(Some(50), &[], true);
        r.tap(A, 0, 0.);
        if active {
            r.at(B, P::Down, 10, 0.);
        }
        r.state.retire(MS(20), |e| r.events.push(e));
        r.send(PointerInput::cancel_every(), 20);
        r.at(B, P::Up, 30, 0.);
        r.frame(500);
        if active {
            r.check([(Down, 0), (Up, 0), (Down, 10), (Cancel, 20)]);
        } else {
            r.check([(Down, 0), (Up, 0)]);
        }
    }
    let mut r = Trace::new(None, &[], true);
    r.tap(A, 0, 0.);
    r.at(B, P::Down, 1, 0.);
    r.state.cancel(MS(2), |e| r.events.push(e));
    r.frame(250);
    r.check([(Down, 0), (Up, 0), (Down, 1), (Cancel, 2), (Activate, 250)]);
}

#[kithara::test]
fn unrepresentable_deadlines_retire_without_replaying_maximum_time() {
    let p = Pt { x: 1., y: 1. };
    let hit = Hit::new(Some(p), square(2.));
    for offset in [0, 1] {
        let mut r = Trace::new(Some(2), &[(1, 1)], true);
        let mut emit = |e| r.events.push(e);
        let down = PointerInput::new(A, None, P::Down, Some(p), 1);
        let start = Duration::MAX - MS(offset);
        r.state.input(&r.policy, down, hit, start, &mut emit);
        r.state.drain_through(&r.policy, Duration::MAX, &mut emit);
        let up = PointerInput::new(A, None, P::Up, None, 1);
        r.state.input(&r.policy, up, hit, Duration::MAX, emit);
        assert_eq!(r.state.next_deadline(), None);
        assert_eq!(r.events.len(), if offset == 0 { 2 } else { 3 });
    }
}

#[kithara::test]
fn direct_input_delivers_overdue_repeats_before_release_without_a_frame() {
    let mut r = Trace::new(None, &[(10, 10)], false);
    r.at(A, P::Down, 0, 0.);
    let up = PointerInput::new(A, None, P::Up, None, 1);
    let hit = Hit::new(None, square(10.));
    r.state
        .input(&r.policy, up, hit, MS(20), |e| r.events.push(e));
    r.check([(Down, 0), (Repeat, 10), (Up, 20)]);
}
