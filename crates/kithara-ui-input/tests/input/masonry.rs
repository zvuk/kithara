use kithara_test_utils::kithara;
use kithara_ui_input::{
    MOUSE, PointerId, PointerInput,
    masonry::{masonry_pointer_id, portable_pointer_id},
};
use masonry::ui_events::pointer::{
    PointerEvent, PointerId as MasonryPointerId, PointerInfo, PointerType,
};

fn cancel(pointer_id: Option<MasonryPointerId>) -> PointerEvent {
    PointerEvent::Cancel(PointerInfo {
        pointer_id,
        persistent_device_id: None,
        pointer_type: PointerType::Touch,
    })
}

#[kithara::test]
#[case::primary(1, MOUSE)]
#[case::second(2, PointerId::finger(0))]
#[case::touch(7, PointerId::finger(5))]
#[case::last(u64::MAX, PointerId::finger(u64::MAX - 2))]
fn a_masonry_pointer_keeps_its_identity_both_ways(#[case] number: u64, #[case] neutral: PointerId) {
    let id = MasonryPointerId::new(number);

    assert_eq!(portable_pointer_id(&cancel(id)), neutral);
    assert_eq!(masonry_pointer_id(neutral), id);
}

#[kithara::test]
fn the_primary_pointer_and_an_unnamed_one_are_the_mouse() {
    assert_eq!(
        portable_pointer_id(&cancel(Some(MasonryPointerId::PRIMARY))),
        MOUSE
    );
    let mut unnamed = cancel(None);
    assert_eq!(portable_pointer_id(&unnamed), MOUSE);
    if let PointerEvent::Cancel(info) = &mut unnamed {
        info.pointer_type = PointerType::Unknown;
    }
    assert_eq!(
        portable_pointer_id(&unnamed),
        PointerInput::cancel_every().id
    );
    assert_eq!(masonry_pointer_id(MOUSE), Some(MasonryPointerId::PRIMARY));
}

#[kithara::test]
fn masonry_cannot_spell_the_last_fingers_or_every_pointer() {
    for neutral in [
        PointerId::finger(u64::MAX - 1),
        PointerId::finger(u64::MAX),
        PointerInput::cancel_every().id,
    ] {
        assert_eq!(masonry_pointer_id(neutral), None);
    }
}
