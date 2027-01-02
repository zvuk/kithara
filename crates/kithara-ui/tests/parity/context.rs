use iced::{
    keyboard::key::{Code, Named},
    time::Instant,
    window::Event::RedrawRequested,
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    capture::Offscreen,
    draw::Pt,
    interact::{Input, Key, Modifiers, PointerId, PointerInput, PointerPhase as P},
    render::{Clock, OpenContext},
};
use num_traits::cast::AsPrimitive;
use vello::peniko::color::palette::css::BLACK;

use super::{
    context_fixture::{
        BARE, Board, EQ, EQ_AT, HOLD, INNER, KEYS, OUTER, PARENT, WINDOW, ZONES, answer, click,
        compiled, finger, item_at, key, keyed, mount, paint, reordered, requests, secondary,
        slotted, try_compile, writes,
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

#[kithara::test(native, timeout(Long))]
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
        (retained.x, retained.y - top, immediate.x, immediate.y - top),
        (EQ_AT.x, EQ_AT.y, EQ_AT.x, EQ_AT.y),
    );
    let (mut ui, mut iced) = both(ZONES, &["inner", "outer"], Board::default());
    let mut camera = Offscreen::new(WINDOW.0, WINDOW.1).unwrap();
    let mut capture = |ui: &mut kithara_ui::app::Ui<'_, Board>| {
        let mut bytes = Vec::<u8>::new();
        camera
            .rasterise(&ui.render().unwrap(), 1.0, BLACK, &mut bytes)
            .unwrap();
        ui.complete_frame();
        bytes
    };
    let before = capture(&mut ui);
    secondary(&mut ui, INNER);
    iced.secondary_at(INNER);
    let after = capture(&mut ui);
    let (left, top, right, bottom) = before
        .as_chunks::<4>()
        .0
        .iter()
        .zip(after.as_chunks::<4>().0.iter())
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(i, _)| {
            (
                u32::try_from(i).unwrap() % WINDOW.0,
                u32::try_from(i).unwrap() / WINDOW.0,
            )
        })
        .fold((WINDOW.0, WINDOW.1, 0, 0), |(l, t, r, b), (x, y)| {
            (l.min(x), t.min(y), r.max(x + 1), b.max(y + 1))
        });
    assert!(
        left < right && top < bottom,
        "menu changes the rendered scene"
    );
    let retained: [f32; 4] = [
        left.as_(),
        top.as_(),
        (right - left).as_(),
        (bottom - top).as_(),
    ];
    let drawn = iced.draw();
    let immediate = drawn
        .layers()
        .iter()
        .flat_map(|l| {
            l.quads
                .iter()
                .map(|(q, _)| q.bounds)
                .chain(l.primitives.iter().flat_map(|p| {
                    p.as_slice()
                        .iter()
                        .map(move |v| v.visible_bounds() * p.transformation())
                }))
        })
        .find(|b| b.x == INNER.x && b.y == INNER.y && b.width > 100.0)
        .expect("drawn menu surface");
    for (a, b) in
        retained
            .into_iter()
            .zip([immediate.x, immediate.y, immediate.width, immediate.height])
    {
        assert!((a - b).abs() <= 1.0, "menu geometry {a} versus {b}");
    }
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
        assert!(writes(ui.app()).is_empty() && writes(iced.app()).is_empty());
        finger(&mut ui, P::Up, INNER);
        iced.finger_at(3, P::Up, INNER);
        assert_eq!(requests(ui.app()).len(), usize::from(ms == 600));
        assert_eq!(requests(iced.app()).len(), usize::from(ms == 600));
        let taps = usize::from(ms == 599);
        assert_eq!(
            (writes(ui.app()).len(), writes(iced.app()).len()),
            (taps, taps)
        );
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

#[kithara::test]
fn scroll_sections_check_context_menus_in_the_header_and_rows() {
    use kithara_ui::error::UiDocError;

    let root = r#"Scroll(id:"list",child:Spacer(id:"lead"),section:Some((
        header:Row(id:"head",context:(menu:"outer",with:{}),children:[]),
        rows:Column(id:"body",context:(menu:"inner",with:{}),children:[])
    )))"#;
    compiled(root, &["outer", "inner"]);
    for (declared, missing) in [("outer", "inner"), ("inner", "outer")] {
        assert!(matches!(
            try_compile(root, &[declared]),
            Err(UiDocError::UnknownContextMenu { menu, .. }) if menu == missing
        ));
    }
}

#[kithara::test]
fn declarations_reject_unknown_ids_and_zero_hold() {
    use kithara_ui::error::UiDocError;

    assert!(matches!(
        try_compile(ZONES, &[]),
        Err(UiDocError::UnknownContextMenu { .. })
    ));
    assert!(matches!(
        try_compile(&HOLD.replace("Some(600)", "Some(0)"), &["row"]),
        Err(UiDocError::InvalidContextHold { .. })
    ));
}

#[kithara::test]
fn blur_waits_for_focus_and_removed_children_return_to_the_parent() {
    let (mut ui, mut iced) = both(KEYS, &["row"], keyed(10, Some(20)));
    secondary(&mut ui, INNER);
    iced.secondary_at(INNER);
    ui.blur();
    iced.window_at(INNER, iced::window::Event::Unfocused);
    ui.input(Input::Pointer(PointerInput::cancel_every()));
    iced.hover_at(INNER);
    key(&mut ui, Key::Enter, Modifiers::default());
    iced.key_at(INNER, iced::keyboard::Key::Named(Named::Enter), Code::Enter);
    assert!(writes(ui.app()).is_empty() && writes(iced.app()).is_empty());
    ui.focus();
    iced.window_at(INNER, iced::window::Event::Focused);
    key(&mut ui, Key::Enter, Modifiers::default());
    iced.key_at(INNER, iced::keyboard::Key::Named(Named::Enter), Code::Enter);
    assert_eq!(
        (writes(ui.app()), writes(iced.app())),
        (vec!["tap-a"], vec!["tap-a"])
    );
    let (mut ui, mut iced) = both(PARENT, &["row"], Board::default());
    secondary(&mut ui, INNER);
    iced.secondary_at(INNER);
    ui.app().open.set(true);
    iced.app().open.set(true);
    paint(&mut ui);
    tick(&mut iced, INNER, 16);
    key(&mut ui, Key::Enter, Modifiers::default());
    iced.key_at(INNER, iced::keyboard::Key::Named(Named::Enter), Code::Enter);
    assert_eq!(
        (writes(ui.app()), writes(iced.app())),
        (vec!["tap-parent"], vec!["tap-parent"])
    );
}

#[kithara::test]
fn retained_retires_stale_answers_and_cancels_captured_presses() {
    let mut ui = mount(keyed(10, Some(20)), KEYS, &["row"]);
    ui.app().rebind(slotted(20, None));
    secondary(&mut ui, INNER);
    assert_eq!(
        requests(ui.app())[0].identity,
        [("demo/list".to_owned(), 10)]
    );
    key(&mut ui, Key::Enter, Modifiers::default());
    assert!(writes(ui.app()).is_empty());
    let mut ui = mount(keyed(10, Some(20)), KEYS, &["row"]);
    finger(&mut ui, P::Down, INNER);
    secondary(&mut ui, INNER);
    ui.input(Input::Pointer(PointerInput::cancel_every()));
    finger(&mut ui, P::Up, INNER);
    assert!(writes(ui.app()).is_empty());
}
