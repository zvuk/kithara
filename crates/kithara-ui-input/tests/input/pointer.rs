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
fn secondary_release_keeps_the_mouse_in_the_lead() {
    let mut lead = LeadPointer::default();
    let finger = event(PointerId::finger(1), PointerPhase::Down);
    assert!(lead.routes(mouse(PointerPhase::Down, None)));
    for phase in [PointerPhase::Down, PointerPhase::Up] {
        let mut input = mouse(phase, None);
        input.button = Some(PointerButton::Secondary);
        assert!(lead.routes(input));
    }
    assert!(!lead.routes(finger));
    assert!(lead.routes(mouse(PointerPhase::Up, None)));
    assert!(lead.routes(finger));
}

#[kithara::test]
#[case::mouse(false)]
#[case::buttonless(true)]
fn double_click_retires_mouse_lead(#[case] buttonless: bool) {
    let mut lead = LeadPointer::default();
    let finger = event(PointerId::finger(1), PointerPhase::Down);
    assert!(lead.routes(mouse(PointerPhase::Down, None)));
    assert!(lead.routes(mouse(PointerPhase::Move, None)));
    for button in [PointerButton::Secondary, PointerButton::Auxiliary] {
        for phase in [PointerPhase::Up, PointerPhase::DoubleClick] {
            let mut other = mouse(phase, None);
            other.button = Some(button);
            assert!(lead.routes(other));
            assert!(!lead.routes(finger));
        }
    }
    let mut end = mouse(PointerPhase::DoubleClick, None);
    if buttonless {
        end.button = None;
    } else {
        assert_eq!(end.button, Some(PointerButton::Primary));
    }
    assert!(lead.routes(end));
    assert!(lead.routes(finger));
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
        end.button = button;
        assert!(lead.routes(end));
        assert_eq!(
            lead.routes(event(PointerId::finger(2), PointerPhase::Down)),
            matches!(button, None | Some(PointerButton::Primary)),
            "{button:?}"
        );
    }
}

#[kithara::test]
#[case::secondary(PointerButton::Secondary, PointerButton::Primary, PointerPhase::Up)]
#[case::custom(
    PointerButton::Other(1),
    PointerButton::Other(u32::MAX),
    PointerPhase::DoubleClick
)]
fn secondary_first_keeps_the_remaining_button_in_the_lead(
    #[case] first: PointerButton,
    #[case] held: PointerButton,
    #[case] release: PointerPhase,
) {
    let mut lead = LeadPointer::default();
    let finger = event(PointerId::finger(1), PointerPhase::Down);
    let button = |phase, button| PointerInput::new(MOUSE, Some(button), phase, None, 1);
    assert!(lead.routes(button(PointerPhase::Down, first)));
    assert!(lead.routes(button(PointerPhase::Down, held)));
    assert!(lead.routes(button(PointerPhase::Down, held)));
    assert!(lead.routes(mouse(PointerPhase::Move, None)));
    assert!(lead.routes(button(release, first)));
    assert!(!lead.routes(finger));
    assert!(lead.routes(button(PointerPhase::Up, held)));
    assert!(lead.routes(finger));
}
