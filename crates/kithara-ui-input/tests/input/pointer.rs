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
        assert!(lead.admits(input));
    }
    assert_eq!(lead.held(), [PointerButton::Primary]);
    assert!(!lead.admits(finger));
    assert!(lead.admits(left(PointerPhase::Up)));
    assert!(lead.admits(finger));
}
