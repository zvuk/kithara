#[path = "../../../tests/support/column.rs"]
mod column;

use kithara_platform::time::Duration;
use kithara_test_utils::kithara;

use self::column::{Board, column, mount};
use crate::{
    self as ui, builtin,
    draw::Pt,
    interact::{Input, PointerId, PointerInput, PointerPhase as P, mouse},
    render::{
        ScrollPhase::{self, Motion, Release, Rest},
        UiEvent,
    },
};

fn last(board: &Board) -> Option<&ScrollPhase> {
    board.events.iter().rev().find_map(|e| match e {
        UiEvent::Scroll { phase, .. } => Some(phase),
        _ => None,
    })
}

#[kithara::test]
#[case::coasting(0)]
#[case::before_release(250)]
fn native_input_preserves_coast_time(#[case] delay: u64) {
    let ms = Duration::from_millis;
    let root = r#"Scroll(id:"strip",size:(w:Fill,h:Fill),child:Spacer(id:"rows",size:Some((w:Fill,h:Fixed(240.)))))"#;
    let finger = PointerId::finger(1);
    mount(builtin::skin(), root, column(), |ui| {
        let end = if delay == 0 { 40. } else { 80. };
        for (phase, y) in [(P::Down, 140.), (P::Move, end), (P::Up, end)] {
            if phase == P::Move {
                ui.frame(ms(200));
            } else if phase == P::Up {
                ui.advance_input(ms(delay));
            }
            let at = Some(Pt { y, x: 90. });
            ui.input(Input::Pointer(PointerInput::new(
                finger, None, phase, at, 1,
            )));
        }
        assert!(matches!(last(ui.app()), Some(Release { .. })));
        if delay > 0 {
            ui.frame(ms(1));
            assert!(matches!(last(ui.app()), Some(Motion)));
            assert_eq!(ui.clock().elapsed, ms(201 + delay));
            return;
        }
        for step in 1..=16 {
            ui.advance_input(ms(15));
            ui.input(Input::Pointer(mouse(P::Move, Some(Pt { x: 90., y: 40. }))));
            ui.frame(ms(1));
            assert_eq!(ui.clock().elapsed, ms(200 + step * 16));
        }
        assert!(
            matches!(last(ui.app()), Some(Rest { .. })),
            "{:?}",
            ui.app().events
        );
    });
}
