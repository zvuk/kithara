use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    draw::{DrawCmd, DrawListBuilder, Paint, Pt, Rect},
    interact::{
        Hit, Input, Key, Modifiers, Outcome, PointerButton, PointerId, PointerInput, PointerPhase,
        mouse,
    },
    render::custom::{Axis, CustomWidget, Half, PairAction, Repaint, Size2, Surface, TwoAxis},
};

const BOX: Rect = Rect {
    x: 0.0,
    y: 0.0,
    w: 140.0,
    h: 100.0,
};

fn pad(surface: Surface) -> TwoAxis {
    TwoAxis::new(7, ["First", "Second"], [0.5, 0.5], 0.25, surface).expect("valid pair")
}

fn surface(mode: Option<Half>) -> Surface {
    let area = Surface::rectangle(Size2::new(BOX.w, BOX.h), [5.0; 4], Size2::new(10.0, 10.0))
        .expect("working area");
    mode.map_or(area, |half| {
        let y = if half == Half::Upper { 70.0 } else { 30.0 };
        area.semicircle(half, Pt { y, x: 70.0 }, 20.0, 60.0, Some(10.0))
            .expect("arc")
    })
}

fn point(pad: &mut TwoAxis, phase: PointerPhase, x: f32, y: f32) -> Outcome<PairAction> {
    let at = Pt { x, y };
    let window = Pt {
        x: x.mul_add(2.0, 30.0),
        y: y.mul_add(0.5, 80.0),
    };
    pad.input(
        Input::Pointer(mouse(phase, Some(window))),
        Hit::new(Some(at), BOX),
    )
}

#[kithara::test]
fn absolute_points_follow_the_inset_local_box() {
    let area = Surface::rectangle(Size2::new(120.0, 80.0), [5.0; 4], Size2::new(10.0, 10.0))
        .expect("rectangle");
    let mut control = pad(area);
    let bounds = Rect {
        w: 120.0,
        h: 80.0,
        ..BOX
    };
    for (phase, x, y, pair) in [
        (PointerPhase::Down, 10.0, 10.0, [0.0, 0.0]),
        (PointerPhase::Move, 60.0, 40.0, [0.5, 0.5]),
        (PointerPhase::Move, 110.0, 70.0, [1.0, 1.0]),
        (PointerPhase::Move, -30.0, 100.0, [0.0, 1.0]),
        (PointerPhase::Move, 200.0, -1.0, [1.0, 0.0]),
    ] {
        let hit = Hit::new(Some(Pt { x, y }), bounds);
        let result = control.input(
            Input::Pointer(mouse(phase, Some(Pt { x: 400.0, y: 500.0 }))),
            hit,
        );
        assert_eq!(result.value(), Some(PairAction::Preview(7, pair)));
        let handle = control.handle(bounds).expect("handle");
        assert_eq!(
            (handle.x, handle.y),
            (x.clamp(10.0, 110.0) - 5.0, y.clamp(10.0, 70.0) - 5.0)
        );
    }
}

#[kithara::test]
fn both_arcs_keep_the_angle_at_the_pole_and_clamp_without_wrap() {
    for (half, y, sign) in [(Half::Upper, 70.0, -1.0), (Half::Lower, 30.0, 1.0)] {
        let mut control = pad(surface(Some(half)));
        assert!(!point(&mut control, PointerPhase::Down, 70.0, y - sign * 25.0).is_captured());
        for (phase, dx, dy, pair) in [
            (PointerPhase::Down, 0.0, 40.0, [0.5, 0.5]),
            (PointerPhase::Move, 0.0, 20.0, [0.5, 0.0]),
            (PointerPhase::Move, 0.0, 60.0, [0.5, 1.0]),
            (PointerPhase::Move, -60.0, 0.0, [0.0, 1.0]),
            (PointerPhase::Move, 60.0, 0.0, [1.0, 1.0]),
            (PointerPhase::Move, 0.0, 0.0, [1.0, 0.0]),
            (PointerPhase::Move, 0.0, -40.0, [0.0, 0.5]),
            (PointerPhase::Move, 80.0, -10.0, [1.0, 1.0]),
            (PointerPhase::Move, -10.0, -10.0, [0.0, 0.0]),
        ] {
            assert_eq!(
                point(&mut control, phase, 70.0 + dx, y + dy * sign).value(),
                Some(PairAction::Preview(7, pair))
            );
            let handle = control.handle(BOX).expect("handle");
            assert!((5.0..=125.0).contains(&handle.x));
            assert!((4.999..=85.001).contains(&handle.y));
        }
    }
}

#[kithara::test]
fn invalid_surfaces_cannot_claim_input() {
    const POLE: Pt = Pt { x: 70.0, y: 70.0 };

    for margin in [-1.0, f32::NAN, f32::INFINITY, 45.0] {
        assert!(
            Surface::rectangle(
                Size2::new(140.0, 100.0),
                [margin; 4],
                Size2::new(10.0, 10.0)
            )
            .is_none()
        );
    }
    for (pole, inner, outer, center) in [
        (POLE, -1.0, 60.0, None),
        (POLE, 20.0, 20.0, None),
        (POLE, 0.0, 61.0, None),
        (POLE, 20.0, 60.0, Some(20.0)),
        (POLE, 20.0, f32::NAN, None),
        (Pt { x: 70.0, y: 69.0 }, 20.0, 60.0, None),
        (
            Pt {
                x: f32::NAN,
                y: 70.0,
            },
            20.0,
            60.0,
            None,
        ),
    ] {
        assert!(
            surface(None)
                .semicircle(Half::Upper, pole, inner, outer, center)
                .is_none()
        );
    }
}

#[kithara::test]
fn center_activates_only_on_press() {
    let mut control = pad(surface(Some(Half::Upper)));
    assert_eq!(
        point(&mut control, PointerPhase::Down, 70.0, 70.0).value(),
        Some(PairAction::Activate(7))
    );
    for phase in [PointerPhase::Move, PointerPhase::Up] {
        let out = point(&mut control, phase, 70.0, 10.0);
        assert!(out.is_captured() && !out.has_value());
    }
}

#[kithara::test]
fn cancellation_retires_the_owner_and_restores_the_last_commit() {
    let mut control = pad(surface(None));
    point(&mut control, PointerPhase::Down, 10.0, 10.0);
    assert_eq!(
        point(&mut control, PointerPhase::Up, 130.0, 90.0).value(),
        Some(PairAction::Commit(7, [1.0, 1.0]))
    );
    point(&mut control, PointerPhase::Down, 10.0, 10.0);
    assert_eq!(
        point(&mut control, PointerPhase::Cancel, 0.0, 0.0).value(),
        Some(PairAction::Cancel(7, [1.0, 1.0]))
    );
    assert_eq!(control.values(), [1.0, 1.0]);
    for phase in [PointerPhase::Cancel, PointerPhase::Move, PointerPhase::Up] {
        assert_eq!(point(&mut control, phase, 90.0, 10.0), Outcome::IGNORED);
    }
}

#[kithara::test]
fn keyboard_steps_match_absolute_edits_and_expose_each_axis() {
    for mode in [None, Some(Half::Upper), Some(Half::Lower)] {
        let mut keys = pad(surface(mode));
        let mut pointer = pad(surface(mode));
        for (key, axis, name, pair) in [
            (Key::ArrowDown, Axis::Second, "Second", [0.5, 0.75]),
            (Key::ArrowRight, Axis::First, "First", [0.75, 0.75]),
        ] {
            let input = Input::KeyPressed {
                key,
                modifiers: Modifiers::default(),
                text: None,
            };
            keys.focus_axis(axis);
            let out = keys.input(input, Hit::new(None, BOX));
            assert_eq!(out.value(), Some(PairAction::Commit(7, pair)));
            assert_eq!(keys.axis(axis), (name, 0.75, true));
            let reading = keys
                .axes()
                .expect("axes")
                .into_iter()
                .find(|a| a.focused)
                .expect("focus");
            assert_eq!(
                (reading.name, reading.value, reading.step),
                (name, 0.75, 0.25)
            );
            let handle = keys.handle(BOX).expect("handle");
            for phase in [PointerPhase::Down, PointerPhase::Up] {
                let action = point(&mut pointer, phase, handle.x + 5.0, handle.y + 5.0).value();
                assert!(action.is_some());
            }
            for (actual, expected) in pointer.values().into_iter().zip(pair) {
                assert!((actual - expected).abs() < 1e-5);
            }
            for control in [&mut keys, &mut pointer] {
                assert_eq!(control.repaint(), Repaint::NextFrame);
                assert_eq!(control.frame(Duration::ZERO), None);
                assert_eq!(control.repaint(), Repaint::None);
            }
        }
        let mut fresh = pad(surface(mode));
        assert_eq!(
            point(&mut fresh, PointerPhase::Up, 50.0, 40.0),
            Outcome::IGNORED
        );
        assert_eq!(fresh.values(), [0.5, 0.5]);
    }
}

#[path = "pair_skins.rs"]
mod pair_skins;

#[kithara::test]
fn skins_preserve_the_external_pair_trace() {
    let mut control = pad(surface(Some(Half::Upper)));
    for (count, skin) in pair_skins::skins().into_iter().enumerate() {
        let skin = skin.custom("two-axis");
        let mut list = DrawListBuilder::default();
        control.draw(&mut list, BOX, skin);
        let drawing = list.finish();
        assert_eq!(drawing.commands().len(), 4);
        assert!(matches!(
            &drawing.commands()[2],
            DrawCmd::Fill { paint: Paint::Solid(ink), .. } if Some(*ink) == skin.color("ink")
        ));
        assert_eq!(
            control.handle(BOX),
            Some(Rect {
                x: 65.0,
                y: if count == 0 { 25.0 } else { 5.0 },
                w: 10.0,
                h: 10.0
            })
        );
        let mut trace = Vec::new();
        for (phase, x, y) in [
            (PointerPhase::Down, 70.0, 70.0),
            (PointerPhase::Up, 130.0, 70.0),
            (PointerPhase::Down, 10.0, 70.0),
            (PointerPhase::Move, 70.0, 10.0),
            (PointerPhase::Up, 70.0, 10.0),
            (PointerPhase::Down, 130.0, 70.0),
            (PointerPhase::Cancel, 130.0, 70.0),
        ] {
            trace.extend(point(&mut control, phase, x, y).value());
        }
        assert_eq!(
            trace,
            [
                PairAction::Activate(7),
                PairAction::Preview(7, [0.0, 1.0]),
                PairAction::Preview(7, [0.5, 1.0]),
                PairAction::Commit(7, [0.5, 1.0]),
                PairAction::Preview(7, [1.0, 1.0]),
                PairAction::Cancel(7, [0.5, 1.0]),
            ]
        );
    }
}

#[kithara::test]
fn secondary_button_cannot_finish_a_primary_drag() {
    let mut control = pad(surface(None));
    let mut trace = Vec::new();
    for (phase, button, x) in [
        (PointerPhase::Down, PointerButton::Primary, 10.0),
        (PointerPhase::Move, PointerButton::Primary, 70.0),
        (PointerPhase::Down, PointerButton::Secondary, 70.0),
        (PointerPhase::Up, PointerButton::Secondary, 70.0),
        (PointerPhase::Move, PointerButton::Primary, 200.0),
        (PointerPhase::Up, PointerButton::Primary, 200.0),
    ] {
        let at = Some(Pt { x, y: 50.0 });
        let mut pointer = mouse(phase, at);
        if phase != PointerPhase::Move {
            pointer.button = Some(button);
        }
        trace.extend(
            control
                .input(Input::Pointer(pointer), Hit::new(at, BOX))
                .value(),
        );
    }
    assert_eq!(
        trace,
        [
            PairAction::Preview(7, [0.0, 0.5]),
            PairAction::Preview(7, [0.5, 0.5]),
            PairAction::Preview(7, [1.0, 0.5]),
            PairAction::Commit(7, [1.0, 0.5]),
        ]
    );
}

#[kithara::test]
#[case::mouse(PointerPhase::DoubleClick, true, true)]
#[case::implicit_click(PointerPhase::DoubleClick, true, false)]
#[case::explicit_click(PointerPhase::DoubleClick, false, true)]
#[case::implicit_up(PointerPhase::Up, true, false)]
#[case::explicit_up(PointerPhase::Up, false, true)]
fn primary_release_commits_and_releases_the_pad(
    #[case] phase: PointerPhase,
    #[case] press: bool,
    #[case] explicit: bool,
) {
    let mut control = pad(surface(None));
    let start = Some(Pt { x: 10.0, y: 50.0 });
    let mut down = mouse(PointerPhase::Down, start);
    down.button = press.then_some(PointerButton::Primary);
    assert!(
        control
            .input(Input::Pointer(down), Hit::new(start, BOX))
            .is_captured()
    );
    let at = Some(Pt { x: 70.0, y: 50.0 });
    let mut end = mouse(phase, at);
    end.button = explicit.then_some(PointerButton::Primary);
    assert_eq!(
        control
            .input(Input::Pointer(end), Hit::new(at, BOX))
            .value(),
        Some(PairAction::Commit(7, [0.5; 2]))
    );
    let at = Some(Pt { x: 130.0, y: 50.0 });
    let press = PointerInput::new(PointerId::finger(1), None, PointerPhase::Down, at, 1);
    assert_eq!(
        control
            .input(Input::Pointer(press), Hit::new(at, BOX))
            .value(),
        Some(PairAction::Preview(7, [1.0, 0.5]))
    );
}
