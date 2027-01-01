use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    draw::Pt,
    interact::{Input, Key, Modifiers, PointerId, PointerInput, PointerPhase as P},
};

use super::context_fixture::{
    Board, HOLD, INNER, KEYS, finger, key, keyed, mount, paint, reordered, requests, secondary,
    slotted, writes,
};

const MS: fn(u64) -> Duration = Duration::from_millis;

#[kithara::test]
fn hold_threshold_move_and_consumed_release() {
    let mut ui = mount(Board::default(), HOLD, &["row"]);
    finger(&mut ui, P::Down, INNER);
    ui.frame(MS(599));
    assert!(requests(ui.app()).is_empty());
    ui.frame(MS(1));
    finger(&mut ui, P::Up, INNER);
    assert_eq!(requests(ui.app()).len(), 1);
    assert!(writes(ui.app()).is_empty());
    let mut ui = mount(Board::default(), HOLD, &["row"]);
    finger(&mut ui, P::Down, INNER);
    let moved = Pt {
        y: INNER.y + 28.0,
        ..INNER
    };
    ui.frame_with_input(
        MS(600),
        [Input::Pointer(PointerInput::new(
            PointerId::finger(3),
            None,
            P::Move,
            Some(moved),
            1,
        ))],
    );
    finger(&mut ui, P::Up, moved);
    assert!(requests(ui.app()).is_empty());
}

#[kithara::test]
fn escape_follows_the_kept_key_and_reuse_stays_inert() {
    let mut ui = mount(keyed(10, Some(20)), KEYS, &["row"]);
    secondary(&mut ui, INNER);
    key(&mut ui, Key::Escape, Modifiers::default());
    ui.app().rebind(reordered());
    paint(&mut ui);
    key(&mut ui, Key::Enter, Modifiers::default());
    assert_eq!(writes(ui.app()), ["tap-a"]);
    let mut ui = mount(keyed(10, Some(20)), KEYS, &["row"]);
    secondary(&mut ui, INNER);
    ui.app().rebind(slotted(20, None));
    paint(&mut ui);
    key(&mut ui, Key::Enter, Modifiers::default());
    assert!(
        !writes(ui.app())
            .iter()
            .any(|k| matches!(*k, "pick" | "tap-a" | "tap-b"))
    );
}
