use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{Handled, Ui},
    draw::Pt,
    interact::{
        Input, Key, Modifiers, PointerId, PointerInput, PointerPhase, Scroll, ScrollAxis, mouse,
    },
    render::{ScrollPhase, ScrollSnap, SnapMode, UiEvent},
};

use super::{
    column::{Board, column, mount},
    skin,
};

const COLUMNS: &str = r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
    Scroll(id: "left", size: (w: Fill, h: Fill), child:
        Column(gap: 0.0, pad: 0.0, children: [
            Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(40.0)),
                read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")),
            Spacer(id: "tail", size: Some((w: Fill, h: Fixed(200.0)))),
        ])),
    Scroll(id: "right", size: (w: Fill, h: Fill),
        child: Spacer(id: "rows", size: Some((w: Fill, h: Fixed(240.0))))),
])"#;

fn run(root: &str, snap: ScrollSnap, probe: impl FnOnce(&mut Ui<'_, Board>)) {
    mount(skin(), root, snap, probe);
}

pub(super) fn advance(ui: &mut Ui<'_, Board>, ms: u64) -> bool {
    ui.frame(Duration::from_millis(ms));
    ui.render()
        .unwrap_or_else(|error| panic!("render failed: {error}"));
    ui.complete_frame()
}

pub(super) fn touch(
    ui: &mut Ui<'_, Board>,
    id: u64,
    phase: PointerPhase,
    x: f32,
    y: f32,
) -> Handled {
    ui.input(Input::Pointer(PointerInput::new(
        PointerId::finger(id),
        None,
        phase,
        Some(Pt { x, y }),
        1,
    )))
}

pub(super) fn selections<'a>(ui: &'a Ui<'_, Board>) -> Vec<(&'a str, u64, ScrollPhase)> {
    ui.app()
        .events
        .iter()
        .filter_map(|event| match event {
            UiEvent::Scroll {
                path,
                phase: phase @ (ScrollPhase::Release { .. } | ScrollPhase::Rest { .. }),
                position,
            } => Some((path.as_str(), position.key, *phase)),
            _ => None,
        })
        .collect()
}

#[kithara::test]
fn two_contacts_report_the_nearest_key_before_coasting_and_rest_once() {
    run(COLUMNS, column(), |ui| {
        for (id, x) in [(0, 90.0), (1, 200.0)] {
            assert_eq!(touch(ui, id, PointerPhase::Down, x, 140.0), Handled::Yes);
        }
        advance(ui, 200);
        touch(ui, 0, PointerPhase::Move, 90.0, 40.0);
        touch(ui, 1, PointerPhase::Move, 200.0, 20.0);
        assert_eq!(
            ui.scroll_position("demo/left").map(|p| p.offset),
            Some(100.0)
        );
        assert_eq!(
            ui.scroll_position("demo/right").map(|p| p.offset),
            Some(120.0)
        );
        touch(ui, 0, PointerPhase::Up, 90.0, 40.0);
        let release = ScrollPhase::Release { changed: true };
        assert_eq!(selections(ui), [("demo/left", 3, release)]);
        advance(ui, 120);
        touch(ui, 1, PointerPhase::Up, 200.0, 20.0);
        advance(ui, 240);
        assert!(!advance(ui, 16));
        assert_eq!(
            selections(ui),
            [
                ("demo/left", 3, release),
                ("demo/right", 3, release),
                ("demo/left", 4, ScrollPhase::Rest { changed: true }),
                ("demo/right", 3, ScrollPhase::Rest { changed: false }),
            ]
        );
    });
}

#[kithara::test]
fn cancellation_realigns_without_selection_while_a_child_keeps_its_drag() {
    run(COLUMNS, column(), |ui| {
        let dial = ui.rect_of("demo/dial").expect("visible knob");
        let x = dial.x + dial.w / 2.0;
        let y = dial.y + dial.h / 2.0;
        touch(ui, 8, PointerPhase::Down, x, y);
        assert_eq!(touch(ui, 9, PointerPhase::Down, 180.0, 140.0), Handled::Yes);
        touch(ui, 8, PointerPhase::Move, x, y - 25.0);
        touch(ui, 9, PointerPhase::Move, 180.0, 40.0);
        assert_eq!(
            ui.scroll_position("demo/right").map(|p| p.offset),
            Some(100.0)
        );
        touch(ui, 9, PointerPhase::Cancel, 180.0, 40.0);
        touch(ui, 8, PointerPhase::Up, x, y - 25.0);
        advance(ui, 300);
        assert!(selections(ui).is_empty());
        assert!(
            ui.app()
                .events
                .iter()
                .any(|e| matches!(e, UiEvent::Write { key, .. } if key == "fixture.dial"))
        );
        for path in ["demo/left", "demo/right"] {
            assert_eq!(ui.scroll_position(path).map(|p| p.offset), Some(0.0));
        }
    });
}

fn key(ui: &mut Ui<'_, Board>, key: Key<'_>) {
    ui.input(Input::KeyPressed {
        key,
        modifiers: Modifiers::default(),
        text: None,
    });
}

#[kithara::test]
fn focused_steps_keep_both_endpoints_and_ignore_a_wheel_past_the_end() {
    run(COLUMNS, column(), |ui| {
        let at = Pt { x: 200.0, y: 80.0 };
        for phase in [PointerPhase::Down, PointerPhase::Up] {
            ui.input(Input::Pointer(mouse(phase, Some(at))));
        }
        key(ui, Key::ArrowDown);
        key(ui, Key::End);
        ui.input(Input::Wheel(Scroll::lines(-1.0)));
        assert_eq!(
            ui.scroll_position("demo/right").map(|p| p.offset),
            Some(200.0)
        );
        ui.input(Input::Wheel(Scroll::lines(1.0)));
        key(ui, Key::Home);
        key(ui, Key::ArrowUp);
        let rest = ScrollPhase::Rest { changed: true };
        assert_eq!(
            selections(ui),
            [
                ("demo/right", 1, rest),
                ("demo/right", 5, rest),
                ("demo/right", 4, rest),
                ("demo/right", 0, rest),
            ]
        );
        assert_eq!(
            ui.scroll_position("demo/right").map(|p| p.offset),
            Some(0.0)
        );
    });
}

const STRIP: &str = r#"Scroll(id: "strip", size: (w: Fill, h: Fill),
    child: Spacer(id: "content", size: Some((w: Fixed(880.0), h: Fill))))"#;

pub(super) fn horizontal(snap: SnapMode, keys: Vec<u64>) -> ScrollSnap {
    ScrollSnap::builder()
        .axis(ScrollAxis::Horizontal)
        .snap(snap)
        .keys(keys)
        .build()
}

fn swipe(ui: &mut Ui<'_, Board>, distance: f32) {
    touch(ui, 2, PointerPhase::Down, 210.0, 100.0);
    touch(ui, 2, PointerPhase::Move, 210.0 - distance, 100.0);
}

#[kithara::test]
fn horizontal_item_positions_ignore_the_painted_extent() {
    let snap = horizontal(
        SnapMode::Item {
            extent: 100.0,
            band: 0.5,
        },
        vec![10, 11, 12, 13, 14],
    );
    run(STRIP, snap, |ui| {
        swipe(ui, 150.0);
        let drag = ui.scroll_position("demo/strip").expect("five items");
        assert_eq!((drag.key, drag.offset, drag.progress), (12, 150.0, 0.375));
        touch(ui, 2, PointerPhase::Up, 60.0, 100.0);
        assert!(advance(ui, 120));
        let coast = ui.scroll_position("demo/strip").expect("in motion");
        assert!((0.375..0.5).contains(&coast.progress));
        advance(ui, 120);
        let rest = ui.scroll_position("demo/strip").expect("settled");
        assert_eq!((rest.key, rest.offset, rest.progress), (12, 200.0, 0.5));
        assert_eq!(ui.rect_of("demo/content").expect("strip").x, -130.0);
        key(ui, Key::ArrowRight);
        key(ui, Key::End);
        let end = ui.scroll_position("demo/strip").expect("end");
        assert_eq!((end.key, end.offset, end.progress), (14, 400.0, 1.0));
    });
}

#[kithara::test]
fn a_page_uses_one_viewport_per_key_even_after_resize() {
    run(STRIP, horizontal(SnapMode::Page, vec![8, 4, 1]), |ui| {
        swipe(ui, 140.0);
        touch(ui, 2, PointerPhase::Up, 70.0, 100.0);
        advance(ui, 240);
        let rest = ui.scroll_position("demo/strip").expect("second page");
        assert_eq!((rest.key, rest.offset, rest.progress), (4, 240.0, 0.5));
        assert_eq!(ui.rect_of("demo/content").expect("strip").x, -240.0);
        ui.resize((120, 160), 1.0);
        advance(ui, 16);
        let compact = ui.scroll_position("demo/strip").expect("same key");
        assert_eq!(
            (compact.key, compact.offset, compact.progress),
            (4, 120.0, 0.5)
        );
        assert_eq!(
            selections(ui).last(),
            Some(&("demo/strip", 4, ScrollPhase::Rest { changed: false }))
        );
    });
}

#[kithara::test]
fn a_single_page_stays_at_zero_and_an_empty_list_has_no_target() {
    for keys in [vec![17], Vec::new()] {
        let expected = keys.first().copied().map(|key| (key, 0.0, 0.0));
        run(STRIP, horizontal(SnapMode::Page, keys), |ui| {
            swipe(ui, 600.0);
            touch(ui, 2, PointerPhase::Up, -390.0, 100.0);
            assert!(!advance(ui, 300));
            assert_eq!(
                ui.scroll_position("demo/strip")
                    .map(|p| (p.key, p.offset, p.progress)),
                expected
            );
            assert!(selections(ui).is_empty());
        });
    }
}

const NESTED: &str = r#"Scroll(id: "strip", size: (w: Fill, h: Fill),
    child: Column(gap: 0.0, pad: 0.0, children: [
        Chip(id: "tile", label: "A", size: Some((w: Fill, h: Fixed(40.0))),
            read: Model(id: "fixture.flag"), write: Command(id: "fixture.fire")),
        Spacer(id: "tail", size: Some((w: Fill, h: Fixed(200.0)))),
    ]))"#;

fn nested() -> ScrollSnap {
    let mut snap = column();
    snap.slots.insert("demo/tile".to_owned(), 0);
    snap.threshold = 6.0;
    snap.hold = Some(Duration::from_millis(500));
    snap
}

fn phases(ui: &Ui<'_, Board>) -> Vec<ScrollPhase> {
    ui.app()
        .events
        .iter()
        .map(|event| match event {
            UiEvent::Scroll { phase, .. } => *phase,
            other => panic!("a nested item must have one outcome: {other:?}"),
        })
        .collect()
}

fn movement(y: f32) -> Input<'static> {
    Input::Pointer(PointerInput::new(
        PointerId::finger(3),
        None,
        PointerPhase::Move,
        Some(Pt { y, x: 90.0 }),
        1,
    ))
}

#[kithara::test]
fn a_tap_keeps_the_pressed_key_until_release_below_the_axial_threshold() {
    run(NESTED, nested(), |ui| {
        touch(ui, 3, PointerPhase::Down, 90.0, 80.0);
        advance(ui, 100);
        touch(ui, 3, PointerPhase::Move, 130.0, 75.0);
        assert!(phases(ui).is_empty());
        touch(ui, 3, PointerPhase::Up, 130.0, 75.0);
        assert!(!advance(ui, 500));
        assert_eq!(phases(ui), [ScrollPhase::Tap { key: 0 }]);
    });
}

#[kithara::test]
fn threshold_motion_wins_at_the_deadline_and_cancels_the_item_before_the_pan() {
    run(NESTED, nested(), |ui| {
        touch(ui, 3, PointerPhase::Down, 90.0, 80.0);
        advance(ui, 0);
        ui.frame_with_input(Duration::from_millis(500), [movement(74.0)]);
        assert_eq!(phases(ui).first(), Some(&ScrollPhase::Cancel { key: 0 }));
        assert_eq!(
            ui.scroll_position("demo/strip").map(|p| p.offset),
            Some(6.0)
        );
        touch(ui, 3, PointerPhase::Move, 90.0, 40.0);
        touch(ui, 3, PointerPhase::Up, 90.0, 40.0);
        advance(ui, 250);
        assert_eq!(selections(ui).len(), 2);
        assert!(
            !phases(ui)
                .iter()
                .any(|phase| matches!(phase, ScrollPhase::Tap { .. } | ScrollPhase::Hold { .. }))
        );
    });
}

#[kithara::test]
fn a_hold_suppresses_late_motion_and_activation_even_when_the_clock_skips() {
    for millis in [500, 520] {
        run(NESTED, nested(), |ui| {
            touch(ui, 3, PointerPhase::Down, 90.0, 80.0);
            advance(ui, 0);
            assert!(advance(ui, 499));
            ui.frame_with_input(
                Duration::from_millis(millis - 499),
                [movement(if millis == 500 { 80.0 } else { 35.0 })],
            );
            touch(ui, 3, PointerPhase::Move, 90.0, 10.0);
            touch(ui, 3, PointerPhase::Up, 90.0, 10.0);
            assert!(!advance(ui, 800));
            assert_eq!(phases(ui), [ScrollPhase::Hold { key: 0 }]);
            assert_eq!(
                ui.scroll_position("demo/strip").map(|p| p.offset),
                Some(0.0)
            );
        });
    }
}

#[kithara::test]
fn four_columns_and_a_parent_activation_have_independent_owners() {
    let columns = ["one", "two", "three", "four"];
    let children = columns
        .map(|id| {
            format!(
                r#"Scroll(id: "{id}", size: (w: Fill, h: Fill),
        child: Spacer(id: "{id}-items", size: Some((w: Fill, h: Fixed(240.0)))))"#
            )
        })
        .join(",");
    let root = format!(
        r#"Pressable(id: "menu", press: Command(id: "fixture.fire"),
        child: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [{children}]))"#
    );
    let mut snap = column();
    snap.selected = Some(1);
    run(&root, snap, |ui| {
        let hands = [
            (2, 30.0, 120.0),
            (3, 90.0, 100.0),
            (4, 150.0, 80.0),
            (5, 210.0, 60.0),
        ];
        for (id, x, _) in hands {
            assert_eq!(touch(ui, id, PointerPhase::Down, x, 140.0), Handled::Yes);
        }
        advance(ui, 120);
        for (id, x, y) in hands {
            touch(ui, id, PointerPhase::Move, x, y);
        }
        for (id, x, y) in hands {
            let phase = if id == 5 {
                PointerPhase::Cancel
            } else {
                PointerPhase::Up
            };
            touch(ui, id, phase, x, y);
        }
        assert!(advance(ui, 60));
        assert_eq!(
            ui.scroll_position("demo/four").map(|p| p.offset),
            Some(40.0)
        );
        advance(ui, 180);
        assert!(!advance(ui, 16));
        assert!(!ui.needs_frame());
        let release = ScrollPhase::Release { changed: true };
        let rest = ScrollPhase::Rest { changed: true };
        assert_eq!(
            selections(ui),
            [
                ("demo/one", 2, release),
                ("demo/two", 2, release),
                ("demo/three", 3, release),
                ("demo/one", 2, ScrollPhase::Rest { changed: false }),
                ("demo/two", 3, rest),
                ("demo/three", 4, rest),
            ]
        );
        assert!(
            ui.app()
                .events
                .iter()
                .all(|e| matches!(e, UiEvent::Scroll { .. }))
        );
        ui.resize((240, 80), 1.0);
        advance(ui, 16);
        assert_eq!(ui.scroll_position("demo/three").map(|p| p.key), Some(4));
        ui.app().replace.set(Some(
            ScrollSnap::builder()
                .axis(ScrollAxis::Vertical)
                .snap(SnapMode::Item {
                    extent: 40.0,
                    band: 0.5,
                })
                .keys(Vec::new())
                .build(),
        ));
        advance(ui, 16);
        assert_eq!(ui.scroll_position("demo/three"), None);
        key(ui, Key::Home);
        assert_eq!(selections(ui).len(), 6);
    });
}

#[kithara::test]
fn a_recycled_slot_cancels_the_old_key_once_before_late_input() {
    run(NESTED, nested(), |ui| {
        touch(ui, 3, PointerPhase::Down, 90.0, 80.0);
        let mut replacement = nested();
        replacement.keys[0] = 90;
        replacement.slots.insert("demo/tile".to_owned(), 90);
        ui.app().replace.set(Some(replacement));
        advance(ui, 20);
        assert_eq!(phases(ui), [ScrollPhase::Cancel { key: 0 }]);
        touch(ui, 3, PointerPhase::Up, 90.0, 80.0);
        advance(ui, 600);
        assert_eq!(phases(ui), [ScrollPhase::Cancel { key: 0 }]);
        touch(ui, 4, PointerPhase::Down, 90.0, 80.0);
        touch(ui, 4, PointerPhase::Up, 90.0, 80.0);
        assert_eq!(phases(ui).last(), Some(&ScrollPhase::Tap { key: 90 }));
    });
}

#[kithara::test]
fn losing_focus_releases_every_pending_item_and_pan() {
    run(COLUMNS, column(), |ui| {
        touch(ui, 1, PointerPhase::Down, 90.0, 110.0);
        touch(ui, 2, PointerPhase::Down, 200.0, 110.0);
        touch(ui, 1, PointerPhase::Move, 90.0, -20.0);
        touch(ui, 2, PointerPhase::Move, 200.0, -40.0);
        ui.blur();
        touch(ui, 1, PointerPhase::Up, 90.0, 80.0);
        touch(ui, 2, PointerPhase::Up, 200.0, 80.0);
        advance(ui, 500);
        for path in ["demo/left", "demo/right"] {
            assert_eq!(ui.scroll_position(path).map(|p| p.offset), Some(0.0));
        }
        assert!(selections(ui).is_empty());
    });
}

#[kithara::test]
fn the_front_card_wins_in_the_displayed_overlap_without_changing_travel() {
    let root = r#"Scroll(id: "strip", size: (w: Fill, h: Fill),
        child: Stage(id: "cards", size: (w: Fixed(500.0), h: Fill), children: [
            Chip(id: "back", label: "BACK", size: (w: Fixed(100.0), h: Fixed(100.0)),
                read: Model(id: "fixture.flag"), write: Command(id: "fixture.fire")),
            Object(id: "pose", transform: (position: (50.0, 0.0), scale: (0.8, 1.0)),
                child: Chip(id: "front", label: "FRONT", size: (w: Fixed(100.0), h: Fixed(100.0)),
                    read: Model(id: "fixture.flag"), write: Command(id: "fixture.fire"))),
        ]))"#;
    let mut snap = horizontal(
        SnapMode::Item {
            extent: 100.0,
            band: 0.5,
        },
        vec![10, 11, 12, 13, 14],
    );
    snap.slots = [("demo/back".to_owned(), 10), ("demo/front".to_owned(), 11)].into();
    run(root, snap, |ui| {
        let front = ui.rect_of("demo/front").expect("visible card");
        assert_eq!((front.x, front.w), (120.0, 80.0));
        for x in [130.0, 90.0] {
            touch(ui, 0, PointerPhase::Down, x, 50.0);
            touch(ui, 0, PointerPhase::Up, x, 50.0);
        }
        assert_eq!(
            phases(ui),
            [ScrollPhase::Tap { key: 11 }, ScrollPhase::Tap { key: 10 }]
        );
        swipe(ui, 150.0);
        assert_eq!(
            ui.scroll_position("demo/strip").map(|p| p.progress),
            Some(0.375)
        );
        touch(ui, 2, PointerPhase::Up, 60.0, 100.0);
        advance(ui, 240);
        let rest = ui.scroll_position("demo/strip").expect("center card");
        assert_eq!((rest.key, rest.offset, rest.progress), (12, 200.0, 0.5));
        assert_eq!(
            selections(ui).last(),
            Some(&("demo/strip", 12, ScrollPhase::Rest { changed: false }))
        );
    });
}

#[kithara::test]
fn a_control_owns_its_swipe_and_a_cancel_returns_to_the_settled_page() {
    let root = r#"Scroll(id: "strip", size: (w: Fill, h: Fill),
        child: Row(gap: 0.0, pad: 0.0, size: (w: Fixed(720.0), h: Fill), children: [
            Knob(id: "dial", size: (w: Fixed(40.0), h: Fixed(40.0)),
                read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")),
            Spacer(id: "free", size: Some((w: Fixed(680.0), h: Fill))),
        ]))"#;
    run(root, horizontal(SnapMode::Page, vec![61, 43, 82]), |ui| {
        let dial = ui.rect_of("demo/dial").expect("page child");
        let from = dial.y + dial.h / 2.0;
        touch(ui, 1, PointerPhase::Down, 20.0, from);
        touch(ui, 1, PointerPhase::Move, -120.0, from - 15.0);
        touch(ui, 1, PointerPhase::Up, -120.0, from - 15.0);
        assert!(
            ui.app()
                .events
                .iter()
                .any(|e| matches!(e, UiEvent::Write { key, .. } if key == "fixture.dial"))
        );
        assert_eq!(
            ui.scroll_position("demo/strip").map(|p| p.offset),
            Some(0.0)
        );
        swipe(ui, 140.0);
        touch(ui, 2, PointerPhase::Up, 70.0, 100.0);
        advance(ui, 240);
        swipe(ui, 190.0);
        touch(ui, 2, PointerPhase::Cancel, 20.0, 100.0);
        advance(ui, 240);
        assert_eq!(
            selections(ui),
            [
                ("demo/strip", 43, ScrollPhase::Release { changed: true }),
                ("demo/strip", 43, ScrollPhase::Rest { changed: false }),
            ]
        );
        assert_eq!(
            ui.scroll_position("demo/strip")
                .map(|p| (p.offset, p.progress)),
            Some((240.0, 0.5))
        );
        assert!(!ui.needs_frame());
    });
}

#[kithara::test]
fn an_empty_column_retires_the_pending_key_and_hides_its_activation() {
    run(NESTED, nested(), |ui| {
        touch(ui, 3, PointerPhase::Down, 90.0, 80.0);
        let mut empty = nested();
        empty.keys.clear();
        empty.slots.clear();
        ui.app().replace.set(Some(empty));
        advance(ui, 20);
        touch(ui, 3, PointerPhase::Up, 90.0, 80.0);
        touch(ui, 4, PointerPhase::Down, 90.0, 80.0);
        touch(ui, 4, PointerPhase::Up, 90.0, 80.0);
        assert!(ui.scroll_position("demo/strip").is_none());
        assert_eq!(phases(ui), [ScrollPhase::Cancel { key: 0 }]);
    });
}

#[kithara::test]
fn a_stationary_press_during_coast_returns_to_the_accepted_key() {
    run(COLUMNS, column(), |ui| {
        touch(ui, 0, PointerPhase::Down, 90.0, 140.0);
        advance(ui, 200);
        touch(ui, 0, PointerPhase::Move, 90.0, 40.0);
        touch(ui, 0, PointerPhase::Up, 90.0, 40.0);
        advance(ui, 60);
        touch(ui, 1, PointerPhase::Down, 90.0, 100.0);
        touch(ui, 1, PointerPhase::Up, 90.0, 100.0);
        assert!(!advance(ui, 240));
        assert_eq!(
            ui.scroll_position("demo/left").map(|p| p.offset),
            Some(120.0)
        );
        assert_eq!(
            selections(ui).last(),
            Some(&("demo/left", 3, ScrollPhase::Rest { changed: false }))
        );
    });
}

#[kithara::test]
fn remounting_the_same_path_retires_the_previous_contact() {
    run(NESTED, nested(), |ui| {
        touch(ui, 3, PointerPhase::Down, 90.0, 80.0);
        ui.app().document.set("next.klayout.ron");
        advance(ui, 50);
        touch(ui, 3, PointerPhase::Up, 90.0, 80.0);
        advance(ui, 600);
        assert_eq!(phases(ui), [ScrollPhase::Cancel { key: 0 }]);
        assert!(!ui.needs_frame());
    });
}

#[kithara::test]
fn a_stationary_lift_at_the_deadline_completes_the_hold_once() {
    run(NESTED, nested(), |ui| {
        touch(ui, 3, PointerPhase::Down, 90.0, 80.0);
        advance(ui, 0);
        let lift = Input::Pointer(PointerInput::new(
            PointerId::finger(3),
            None,
            PointerPhase::Up,
            Some(Pt { x: 90.0, y: 80.0 }),
            1,
        ));
        ui.frame_with_input(Duration::from_millis(500), [lift]);
        advance(ui, 16);
        assert_eq!(phases(ui), [ScrollPhase::Hold { key: 0 }]);
        assert!(!ui.needs_frame());
    });
}

#[kithara::test]
fn snap_uses_the_first_interval_after_down_for_inertia() {
    run(NESTED, nested(), |ui| {
        touch(ui, 3, PointerPhase::Down, 90.0, 80.0);
        advance(ui, 120);
        touch(ui, 3, PointerPhase::Move, 90.0, 40.0);
        touch(ui, 3, PointerPhase::Up, 90.0, 40.0);
        advance(ui, 240);
        assert_eq!(phases(ui).first(), Some(&ScrollPhase::Cancel { key: 0 }));
        assert_eq!(
            selections(ui),
            [
                ("demo/strip", 1, ScrollPhase::Release { changed: true }),
                ("demo/strip", 2, ScrollPhase::Rest { changed: true }),
            ]
        );
    });
}

#[kithara::test]
fn idle_before_down_does_not_count_toward_a_hold() {
    run(NESTED, nested(), |ui| {
        for id in [3, 4] {
            touch(ui, id, PointerPhase::Down, 90.0, 80.0);
            ui.frame(Duration::from_secs(2));
            if id == 4 {
                advance(ui, 499);
                assert_eq!(phases(ui), [ScrollPhase::Tap { key: 0 }]);
                advance(ui, 1);
            }
            touch(ui, id, PointerPhase::Up, 90.0, 80.0);
            if id == 3 {
                assert_eq!(phases(ui), [ScrollPhase::Tap { key: 0 }]);
            }
        }
        assert_eq!(
            phases(ui),
            [ScrollPhase::Tap { key: 0 }, ScrollPhase::Hold { key: 0 }]
        );
    });
}

#[kithara::test]
fn recycling_slots_preserves_press_drag_and_coast() {
    run(NESTED, nested(), |ui| {
        let recycle = |ui: &mut Ui<'_, Board>, key, ms| {
            let mut snap = nested();
            let path = if key == 1 { "demo/tail" } else { "demo/tile" };
            snap.slots.insert(path.to_owned(), key);
            ui.app().replace.set(Some(snap));
            advance(ui, ms);
        };
        touch(ui, 3, PointerPhase::Down, 90.0, 80.0);
        recycle(ui, 1, 0);
        assert!(phases(ui).is_empty());
        touch(ui, 3, PointerPhase::Move, 90.0, 50.0);
        recycle(ui, 2, 100);
        assert_eq!(
            ui.scroll_position("demo/strip")
                .expect("active column")
                .offset,
            30.0
        );
        touch(ui, 3, PointerPhase::Move, 90.0, 0.0);
        touch(ui, 3, PointerPhase::Up, 90.0, 0.0);
        recycle(ui, 3, 120);
        assert_eq!(
            ui.scroll_position("demo/strip")
                .expect("active column")
                .offset,
            140.0
        );
        advance(ui, 120);
        assert_eq!(
            selections(ui),
            [
                ("demo/strip", 2, ScrollPhase::Release { changed: true }),
                ("demo/strip", 4, ScrollPhase::Rest { changed: true })
            ]
        );
    });
}

#[kithara::test]
fn a_hidden_column_cancels_the_contact_before_it_returns() {
    let root = format!(
        r#"Adaptive(id: "bank", measure: Width, size: (w: Fill, h: Fill),
        base: Spacer(id: "empty", size: Some((w: Fill, h: Fill))),
        steps: [(from: 200.0, node: {NESTED})])"#
    );
    for end in [PointerPhase::Up, PointerPhase::Cancel] {
        run(&root, nested(), |ui| {
            touch(ui, 3, PointerPhase::Down, 90.0, 80.0);
            advance(ui, 0);
            ui.resize((160, 160), 1.0);
            advance(ui, 0);
            touch(ui, 3, end, 90.0, 80.0);
            ui.resize((240, 160), 1.0);
            advance(ui, 500);
            assert_eq!(phases(ui), [ScrollPhase::Cancel { key: 0 }]);
            touch(ui, 4, PointerPhase::Down, 90.0, 80.0);
            touch(ui, 4, PointerPhase::Up, 90.0, 80.0);
            assert_eq!(phases(ui).last(), Some(&ScrollPhase::Tap { key: 0 }));
        });
    }
}

#[kithara::test]
fn adaptive_branches_share_one_hold_and_coast_clock() {
    let root = format!(
        r#"Adaptive(id: "bank", measure: Width, size: (w: Fill, h: Fill),
        base: {NESTED}, steps: [(from: 200.0, node: {NESTED})])"#
    );
    run(&root, nested(), |ui| {
        touch(ui, 3, PointerPhase::Down, 90.0, 80.0);
        advance(ui, 0);
        advance(ui, 499);
        assert!(phases(ui).is_empty());
        advance(ui, 1);
        assert_eq!(phases(ui), [ScrollPhase::Hold { key: 0 }]);
        touch(ui, 3, PointerPhase::Up, 90.0, 80.0);
        touch(ui, 4, PointerPhase::Down, 90.0, 140.0);
        advance(ui, 0);
        advance(ui, 200);
        touch(ui, 4, PointerPhase::Move, 90.0, 40.0);
        touch(ui, 4, PointerPhase::Up, 90.0, 40.0);
        advance(ui, 120);
        assert_eq!(
            ui.scroll_position("demo/strip")
                .expect("active column")
                .offset,
            145.0
        );
        advance(ui, 120);
        assert_eq!(
            ui.scroll_position("demo/strip")
                .expect("active column")
                .offset,
            160.0
        );
        assert_eq!(selections(ui).len(), 2);
    });
}

#[kithara::test]
fn duplicate_keys_disable_selection() {
    run(STRIP, horizontal(SnapMode::Page, vec![1, 2, 1]), |ui| {
        assert!(ui.scroll_position("demo/strip").is_none());
        swipe(ui, 500.0);
        touch(ui, 2, PointerPhase::Up, 0.0, 100.0);
        advance(ui, 240);
        assert!(selections(ui).is_empty());
    });
}

#[kithara::test]
fn a_missing_explicit_key_has_no_position_until_it_appears() {
    let mut snap = column();
    snap.selected = Some(6);
    run(NESTED, snap.clone(), |ui| {
        assert!(ui.scroll_position("demo/strip").is_none());
        snap.keys.push(6);
        ui.app().replace.set(Some(snap));
        advance(ui, 0);
        assert_eq!(
            ui.scroll_position("demo/strip")
                .expect("selected column")
                .key,
            6
        );
    });
}
