use kithara_test_utils::kithara;
use kithara_ui_input::{
    LeadPointer, MOUSE, PointerButton, PointerId, PointerInput, PointerPhase, mouse,
};

fn event(id: PointerId, phase: PointerPhase) -> PointerInput {
    PointerInput::new(id, None, phase, None, 1)
}

#[kithara::test]
#[case::penultimate(u64::MAX - 1)]
#[case::last(u64::MAX)]
fn boundary_fingers_keep_distinct_identities_from_the_mouse_and_cancel(#[case] number: u64) {
    let finger = PointerId::finger(number);

    assert_ne!(finger, MOUSE);
    assert_ne!(finger, PointerInput::cancel_every().id);
    assert_ne!(PointerId::finger(u64::MAX - 1), PointerId::finger(u64::MAX));
    assert_ne!(PointerId::finger(0), MOUSE);
}

#[kithara::test]
#[case::penultimate(u64::MAX - 1)]
#[case::last(u64::MAX)]
fn a_foreign_up_at_the_last_finger_numbers_cannot_release_the_lead(#[case] foreign: u64) {
    let mut lead = LeadPointer::default();
    let owner = PointerId::finger(0);

    assert!(lead.admits(event(owner, PointerPhase::Down)));
    assert!(
        !lead.admits(event(PointerId::finger(foreign), PointerPhase::Up)),
        "a foreign Up must not reach the document or end the lead"
    );
    assert!(lead.admits(event(owner, PointerPhase::Move)));
    assert!(!lead.admits(event(PointerId::finger(foreign), PointerPhase::Down)));
    assert!(lead.admits(event(owner, PointerPhase::Up)));
}

#[kithara::test]
#[case::penultimate_lead(u64::MAX - 1, u64::MAX)]
#[case::last_lead(u64::MAX, u64::MAX - 1)]
fn a_lead_at_the_last_finger_numbers_ignores_a_foreign_up(
    #[case] owner: u64,
    #[case] foreign: u64,
) {
    let mut lead = LeadPointer::default();
    let owner = PointerId::finger(owner);

    assert!(lead.admits(event(owner, PointerPhase::Down)));
    assert!(
        !lead.admits(event(PointerId::finger(foreign), PointerPhase::Up)),
        "a foreign Up must not release a lead that sits on a boundary finger"
    );
    assert!(lead.admits(event(owner, PointerPhase::Move)));
    assert!(lead.admits(PointerInput::cancel_every()));
    assert!(lead.admits(event(PointerId::finger(foreign), PointerPhase::Down)));
}

/// A repeated press of one button needs one release.
#[kithara::test]
fn a_lead_lasts_until_its_last_button_lifts() {
    let mut lead = LeadPointer::default();
    let finger = event(PointerId::finger(0), PointerPhase::Down);
    let right = |phase| PointerInput::new(MOUSE, Some(PointerButton::Secondary), phase, None, 1);
    let left = |phase| mouse(phase, None);

    for input in [
        right(PointerPhase::Down),
        left(PointerPhase::Down),
        left(PointerPhase::Down),
        right(PointerPhase::Up),
    ] {
        assert!(lead.routes(input));
    }
    assert_eq!(lead.held(), [PointerButton::Primary]);
    assert!(!lead.admits(finger));
    assert!(lead.admits(left(PointerPhase::Up)));
    assert!(lead.admits(finger));
}

#[kithara::test]
fn secondary_release_keeps_the_primary_lead() {
    let mut lead = LeadPointer::default();
    let button = |b, phase| PointerInput::new(MOUSE, Some(b), phase, None, 1);
    assert!(lead.admits(button(PointerButton::Primary, PointerPhase::Down)));
    assert!(!lead.admits(button(PointerButton::Secondary, PointerPhase::Down)));
    assert!(!lead.admits(button(PointerButton::Secondary, PointerPhase::Up)));
    assert!(!lead.admits(event(PointerId::finger(1), PointerPhase::Down)));
    assert!(lead.admits(button(PointerButton::Primary, PointerPhase::Up)));
    assert!(lead.admits(event(PointerId::finger(1), PointerPhase::Down)));
}

#[kithara::test]
#[case::mouse(PointerPhase::DoubleClick, true, true)]
#[case::implicit_click(PointerPhase::DoubleClick, true, false)]
#[case::explicit_click(PointerPhase::DoubleClick, false, true)]
#[case::implicit_up(PointerPhase::Up, true, false)]
#[case::explicit_up(PointerPhase::Up, false, true)]
fn primary_release_admits_a_new_lead(
    #[case] phase: PointerPhase,
    #[case] press: bool,
    #[case] explicit: bool,
) {
    let mut lead = LeadPointer::default();
    let mut down = mouse(PointerPhase::Down, None);
    down.button = press.then_some(PointerButton::Primary);
    assert!(lead.admits(down));
    let mut end = mouse(phase, None);
    for button in [PointerButton::Secondary, PointerButton::Auxiliary] {
        assert!(!lead.admits(PointerInput {
            button: Some(button),
            ..end
        }));
    }
    end.button = explicit.then_some(PointerButton::Primary);
    assert!(lead.admits(end));
    assert!(lead.admits(event(PointerId::finger(1), PointerPhase::Down)));
}

#[kithara::test]
#[case::implicit_up(None, PointerPhase::Up)]
#[case::explicit_up(Some(PointerButton::Primary), PointerPhase::Up)]
#[case::implicit_double(None, PointerPhase::DoubleClick)]
#[case::explicit_double(Some(PointerButton::Primary), PointerPhase::DoubleClick)]
fn lead_primary_release_matrix(
    #[case] initial: Option<PointerButton>,
    #[case] phase: PointerPhase,
) {
    for button in [
        Some(PointerButton::Secondary),
        Some(PointerButton::Auxiliary),
        None,
        Some(PointerButton::Primary),
    ] {
        let mut lead = LeadPointer::default();
        let mut down = mouse(PointerPhase::Down, None);
        down.button = initial;
        assert!(lead.routes(down));
        let mut end = mouse(phase, None);
        assert_eq!(end.button, Some(PointerButton::Primary));
        end.button = button;
        assert!(lead.routes(end));
        assert_eq!(
            lead.routes(event(PointerId::finger(2), PointerPhase::Down)),
            matches!(button, None | Some(PointerButton::Primary)),
            "{button:?}"
        );
    }
    for last in [Some(PointerButton::Primary), None] {
        let mut lead = LeadPointer::default();
        let finger = event(PointerId::finger(2), PointerPhase::Down);
        let press = |phase, button| PointerInput::new(MOUSE, button, phase, None, 1);
        assert!(lead.routes(press(PointerPhase::Down, Some(PointerButton::Primary))));
        for button in [PointerButton::Secondary, PointerButton::Auxiliary] {
            for phase in [PointerPhase::Up, PointerPhase::DoubleClick] {
                assert!(lead.routes(press(phase, Some(button))));
                assert!(!lead.routes(finger));
            }
        }
        let mut end = mouse(PointerPhase::DoubleClick, None);
        end.button = last;
        assert!(lead.routes(end));
        assert!(lead.routes(finger));
    }
}

#[kithara::test]
fn the_lead_keeps_each_button_until_its_release() {
    use PointerButton::{Other, Primary, Secondary};
    use PointerPhase::{DoubleClick, Up};

    let custom = Other(u32::MAX);
    for (first, second, released, held, phase) in [
        (Some(Primary), Some(Secondary), Secondary, Primary, Up),
        (Some(Secondary), None, Secondary, Primary, Up),
        (Some(Other(1)), Some(custom), Other(1), custom, DoubleClick),
    ] {
        let mut lead = LeadPointer::default();
        let finger = event(PointerId::finger(1), PointerPhase::Down);
        let input = |button, phase| PointerInput::new(MOUSE, button, phase, None, 1);
        for button in [first, second, second] {
            assert!(lead.routes(input(button, PointerPhase::Down)));
        }
        assert!(lead.routes(mouse(PointerPhase::Move, None)));
        assert!(lead.routes(input(Some(released), phase)));
        assert_eq!(lead.held(), [held]);
        assert!(!lead.routes(finger));
        assert!(lead.routes(input(Some(held), Up)));
        assert!(lead.routes(finger));
        assert!(lead.routes(PointerInput::cancel_every()));
        assert!(lead.held().is_empty());
    }
}
