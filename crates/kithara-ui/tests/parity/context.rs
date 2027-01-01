use iced::{
    keyboard::key::{Code, Named},
    time::Instant,
    window::Event::RedrawRequested,
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    draw::{Pt, Rect},
    interact::{Input, Key, Modifiers, PointerId, PointerInput, PointerPhase as P},
    render::{Clock, OpenContext},
};

use super::{
    context_fixture::{
        BARE, Board, EQ, EQ_AT, HOLD, INNER, KEYS, OUTER, WINDOW, ZONES, answer, click, compiled,
        finger, item_at, key, keyed, mount, paint, reordered, requests, secondary, slotted, writes,
    },
    immediate::Immediate,
};

const MS: fn(u64) -> Duration = Duration::from_millis;
const SHIFT: Modifiers = Modifiers::new(false, false, false, true);

fn immediate(root: &str, menus: &[&str], board: Board) -> Immediate<'static, Board> {
    Immediate::mount(
        board,
        Box::leak(Box::new(compiled(root, menus))),
        builtin::skin(),
        WINDOW,
    )
}

fn both(
    root: &str,
    menus: &[&str],
    board: Board,
) -> (
    kithara_ui::app::Ui<'static, Board>,
    Immediate<'static, Board>,
) {
    (
        mount(board.clone(), root, menus),
        immediate(root, menus, board),
    )
}

fn tick(iced: &mut Immediate<'_, Board>, at: Pt, ms: u64) {
    iced.clock = Clock::new(iced.clock.frame.saturating_add(1), MS(ms));
    iced.window_at(at, RedrawRequested(Instant::now()));
}

#[kithara::test]
fn popover_menu_hit_enablement_and_keyboard_agree() {
    let (mut ui, mut iced) = both(EQ, &[], Board::default());
    click(&mut ui, EQ_AT);
    paint(&mut ui);
    iced.click_at(EQ_AT);
    let retained = ui.rect_of("demo/eq-menu-content").expect("retained eq");
    let immediate = iced
        .semantics()
        .bounds("demo/eq-menu-content")
        .expect("iced eq");
    let frame = builtin::skin().pop.frame.border_width;
    let top = frame + builtin::skin().pop.cap_height;
    assert_eq!(
        (
            retained.x - frame,
            retained.y - top,
            immediate.x - frame,
            immediate.y - top
        ),
        (EQ_AT.x, EQ_AT.y, EQ_AT.x, EQ_AT.y),
    );
    let (mut ui, mut iced) = both(ZONES, &["inner", "outer"], Board::default());
    secondary(&mut ui, INNER);
    iced.secondary_at(INNER);
    iced.draw();
    assert!(iced.quads().iter().any(|(_, quad, _)| {
        let bounds = Rect::from(quad.bounds);
        bounds.x == INNER.x && bounds.y == INNER.y
    }));
    assert_eq!(requests(ui.app())[0].menu, "inner");
    assert_eq!(
        requests(ui.app())[0].scope.get("deck").map(String::as_str),
        Some("a")
    );
    secondary(&mut ui, BARE);
    iced.secondary_at(BARE);
    assert_eq!(
        (requests(ui.app()).len(), requests(iced.app()).len()),
        (1, 1)
    );
    secondary(&mut ui, INNER);
    iced.secondary_at(INNER);
    click(&mut ui, item_at(INNER, 0));
    iced.click_at(item_at(INNER, 0));
    assert_eq!(
        (writes(ui.app()), writes(iced.app())),
        (vec!["pick"], vec!["pick"])
    );
    secondary(&mut ui, INNER);
    iced.secondary_at(INNER);
    click(&mut ui, OUTER);
    iced.click_at(OUTER);
    assert!(!writes(ui.app()).contains(&"tap-under") && !writes(iced.app()).contains(&"tap-under"));
    let (mut ui, mut iced) = both(KEYS, &["row"], keyed(10, Some(20)));
    secondary(&mut ui, INNER);
    iced.secondary_at(INNER);
    click(&mut ui, item_at(INNER, 0));
    iced.click_at(item_at(INNER, 0));
    assert!(writes(ui.app()).is_empty() && writes(iced.app()).is_empty());
    click(&mut ui, item_at(INNER, 1));
    iced.click_at(item_at(INNER, 1));
    assert_eq!(
        (writes(ui.app()), writes(iced.app())),
        (vec!["pick"], vec!["pick"])
    );
    click(&mut ui, INNER);
    iced.click_at(INNER);
    key(&mut ui, Key::ContextMenu, Modifiers::default());
    iced.key_at(
        INNER,
        iced::keyboard::Key::Named(Named::ContextMenu),
        Code::ContextMenu,
    );
    key(&mut ui, Key::Escape, Modifiers::default());
    iced.key_at(
        INNER,
        iced::keyboard::Key::Named(Named::Escape),
        Code::Escape,
    );
    key(&mut ui, Key::F10, SHIFT);
    iced.shift_f10_at(INNER);
    assert_eq!(
        (requests(ui.app()).len(), requests(iced.app()).len()),
        (3, 3)
    );
    assert_eq!(
        requests(ui.app())[0].identity,
        [("demo/list".to_owned(), 10)]
    );
}

#[kithara::test]
fn hold_scroll_reorder_reuse_and_late_answer_agree() {
    for ms in [599, 600] {
        let (mut ui, mut iced) = both(HOLD, &["row"], Board::default());
        finger(&mut ui, P::Down, INNER);
        iced.finger_at(3, P::Down, INNER);
        ui.frame(MS(ms));
        tick(&mut iced, INNER, ms);
        assert_eq!(requests(ui.app()).len(), usize::from(ms == 600));
        assert_eq!(requests(iced.app()).len(), usize::from(ms == 600));
    }
    let (mut ui, mut iced) = both(HOLD, &["row"], Board::default());
    finger(&mut ui, P::Down, INNER);
    iced.finger_at(3, P::Down, INNER);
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
    iced.finger_at(3, P::Move, moved);
    tick(&mut iced, moved, 600);
    finger(&mut ui, P::Up, moved);
    iced.finger_at(3, P::Up, moved);
    assert!(requests(ui.app()).is_empty() && requests(iced.app()).is_empty());
    let (mut ui, mut iced) = both(HOLD, &["row"], Board::default());
    finger(&mut ui, P::Down, INNER);
    iced.finger_at(3, P::Down, INNER);
    ui.frame(MS(600));
    tick(&mut iced, INNER, 600);
    finger(&mut ui, P::Up, INNER);
    iced.finger_at(3, P::Up, INNER);
    assert_eq!(
        (requests(ui.app()).len(), requests(iced.app()).len()),
        (1, 1)
    );
    assert!(writes(ui.app()).is_empty() && writes(iced.app()).is_empty());
    let (mut ui, mut iced) = both(KEYS, &["row"], keyed(10, Some(20)));
    secondary(&mut ui, INNER);
    iced.secondary_at(INNER);
    key(&mut ui, Key::Escape, Modifiers::default());
    iced.key_at(
        INNER,
        iced::keyboard::Key::Named(Named::Escape),
        Code::Escape,
    );
    ui.app().rebind(reordered());
    iced.app().rebind(reordered());
    paint(&mut ui);
    tick(&mut iced, INNER, 16);
    key(&mut ui, Key::Enter, Modifiers::default());
    iced.key_at(INNER, iced::keyboard::Key::Named(Named::Enter), Code::Enter);
    assert_eq!(writes(ui.app()).last().copied(), Some("tap-a"));
    assert_eq!(writes(iced.app()).last().copied(), Some("tap-a"));
    let (mut ui, mut iced) = both(KEYS, &["row"], keyed(10, Some(20)));
    secondary(&mut ui, INNER);
    iced.secondary_at(INNER);
    ui.app().rebind(slotted(20, None));
    iced.app().rebind(slotted(20, None));
    paint(&mut ui);
    tick(&mut iced, INNER, 32);
    key(&mut ui, Key::Enter, Modifiers::default());
    iced.key_at(INNER, iced::keyboard::Key::Named(Named::Enter), Code::Enter);
    assert!(writes(ui.app()).is_empty() && writes(iced.app()).is_empty());
    let mut iced = immediate(ZONES, &["inner", "outer"], Board::default());
    iced.defer_open = true;
    iced.secondary_at(INNER);
    let first = requests(iced.app())[0].clone();
    iced.secondary_at(OUTER);
    iced.open = Some(OpenContext::new(first, answer("inner")));
    iced.click_at(item_at(INNER, 0));
    assert!(!writes(iced.app()).contains(&"pick"));
}
