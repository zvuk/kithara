use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    interact::PointerPhase::{Cancel, Down, Move, Up},
    render::{
        ScrollPhase, UiEvent, WriteValue,
        WriteValue::{Index, Scalar},
    },
};

use super::{
    bipolar::routing_page,
    dial::{
        Act::{
            self, Blur, Disable, Finger, HoldEnter, Press, Release, RightUp, Secondary, Touch,
            Travel, Wheel,
        },
        DIAL, DOWN, Desk, END, ENTER, ESC, HOME, MODULES, SPACE, UP, WIDE, adaptive, documents,
        published, row, write,
    },
    modal::{Step, WINDOW, both, centre, compiled, laid, page, with_retained},
    rack::pt,
};
use crate::immediate::Immediate;

const RING: Act = Travel(17.0, 0.0);
const BACK: Act = Travel(-17.0, 0.0);
const SNAP_LIST: &str = r#"Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)),
    child: Column(gap: 0.0, pad: 0.0, children: [
        DualRingKnob(id: "dial", read: Model(id: "fixture.dial"),
            write: Parameter(id: "fixture.dial"), mode: Model(id: "fixture.mode"),
            write_mode: Command(id: "fixture.scope"), selector: Menu,
            items: ["OFF", "SND", "INS"], off_index: Some(0)),
        Spacer(id: "tail", size: Some((w: Fill, h: Fixed(400.0)))),
    ]))"#;

type Case<'case> = (&'case str, &'case [Act], &'case [UiEvent]);

fn check(kind: &str, mode: usize, acts: &[Act], expected: &[WriteValue]) {
    let (control, extra) = match kind {
        "Menu" | "Scroll" => ("DualRingKnob", r#"selector: Menu, title: "ROUTE""#),
        "Step" => ("DualRingKnob", "selector: Step"),
        _ => ("RouteBar", "size: (w: Fixed(112.0), h: Fixed(16.0))"),
    };
    let node = format!(
        r#"{control}(id: "dial", read: Model(id: "fixture.dial"),
        write: Parameter(id: "fixture.dial"), disabled: Model(id: "fixture.disabled"),
        mode: Model(id: "fixture.mode"), write_mode: Command(id: "fixture.mode"),
        items: ["OFF", "SND", "INS"], off_index: Some(0), {extra})"#
    );
    for module in MODULES {
        let resolver = if kind == "Scroll" {
            documents(
                module,
                &format!(
                    r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
                Scroll(id: "list", size: (w: Fill, h: Fill), child:
                    Stage(id: "stage", size: Some((w: Fill, h: Fixed(230.0))), children: [
                        Placed(id: "anchor", at: (2.0, 74.0), child: {node})
                    ]))
            ])"#
                ),
            )
        } else {
            row(module, 0.0, 2.0, &node)
        };
        let mut desk = Desk::at(0.5);
        desk.front = mode;
        for (host, events) in published(&resolver, desk, DIAL, acts) {
            assert_eq!(
                events.len(),
                expected.len(),
                "{module} {host} {kind}: {events:?}, expected {expected:?}"
            );
            for (event, wanted) in events.iter().zip(expected) {
                let UiEvent::Write { key, value } = event else {
                    panic!("{module} {host} {kind}: unexpected {event:?}");
                };
                let matches = match (key.as_str(), value, wanted) {
                    ("fixture.dial", Scalar(v), Scalar(w)) => (v - w).abs() < 1e-5,
                    ("fixture.mode", Index(v), Index(w)) => v == w,
                    _ => false,
                };
                assert!(
                    matches,
                    "{module} {host} {kind}: {event:?} expected {wanted:?}"
                );
            }
        }
    }
}

#[kithara::test]
fn routing_step_wraps_and_held_keys_do_not_repeat() {
    check(
        "Step",
        2,
        &[Press, Release, HoldEnter, HoldEnter, ENTER, SPACE, UP],
        &[Index(0), Index(1), Index(2), Scalar(0.55)],
    );
}

#[kithara::test]
fn a_selector_accepts_one_press_until_release_or_cancel() {
    check(
        "Step",
        1,
        &[Press, Press, Release, Press, Release],
        &[Index(2), Index(0)],
    );
    check(
        "Step",
        1,
        &[
            Press,
            Secondary,
            RightUp,
            RING,
            Press,
            Travel(0.0, 14.0),
            Release,
        ],
        &[Index(2)],
    );
    for kind in ["Menu", "Scroll"] {
        check(kind, 1, &[Press, Press, Release, DOWN, ENTER], &[Index(2)]);
    }
    check(
        "Bar",
        1,
        &[Travel(45.0, 0.0), Press, Press, Blur, Press, Release],
        &[Index(2), Index(2)],
    );
    check(
        "Bar",
        1,
        &[
            Travel(45.0, 0.0),
            Press,
            Travel(-100.0, 0.0),
            Press,
            Release,
        ],
        &[Index(2)],
    );
}

#[kithara::test]
fn routing_ring_keeps_the_hand_across_the_disc_and_restores_the_first_value() {
    for selector in ["Step", "Menu"] {
        check(
            selector,
            1,
            &[
                RING,
                Press,
                BACK,
                Travel(0.0, 14.0),
                Press,
                Travel(0.0, 14.0),
                ENTER,
                Blur,
                Release,
            ],
            &[Scalar(0.6), Scalar(0.7), Scalar(0.5)],
        );
        check(
            selector,
            1,
            &[Secondary, RightUp, END, HOME, Wheel],
            &[Scalar(1.0), Scalar(0.0), Scalar(0.02)],
        );
        check(
            selector,
            0,
            &[RING, Press, Travel(0.0, 14.0), Release, Wheel, UP, END],
            &[],
        );
        check(
            selector,
            1,
            &[Disable, Touch, Press, Release, Wheel, END, ENTER],
            &[],
        );
    }
}

#[kithara::test]
fn routing_touch_uses_the_whole_dial_and_never_resumes_a_tap() {
    check(
        "Step",
        1,
        &[RING, Finger(Down, 0.0), Finger(Move, 4.0), Finger(Up, 0.0)],
        &[Index(2)],
    );
    check(
        "Step",
        1,
        &[
            Finger(Down, 0.0),
            Finger(Move, 5.0),
            Finger(Move, -5.0),
            Finger(Up, 0.0),
        ],
        &[Scalar(0.5 + 5.0 / 140.0), Scalar(0.5)],
    );
    check(
        "Step",
        0,
        &[Finger(Down, 0.0), Finger(Move, 5.0), Finger(Up, 0.0), Touch],
        &[Index(1)],
    );
}

#[kithara::test]
fn routing_menu_uses_the_disc_of_the_visible_branch() {
    const MENU: &str = r#"DualRingKnob(id: "dial", read: Model(id: "fixture.dial"),
        write: Parameter(id: "fixture.dial"), mode: Model(id: "fixture.mode"),
        write_mode: Command(id: "fixture.mode"), items: ["OFF", "SND", "INS"], selector: Menu)"#;
    let wide = MENU.replace("fixture.dial", "fixture.gain");
    for module in MODULES {
        let resolver = adaptive(module, MENU, &wide);
        let acts = [WIDE, Travel(14.0, 0.0), Press, Release, DOWN, ENTER];
        for (host, events) in published(&resolver, Desk::styled(0.5), DIAL, &acts) {
            assert_eq!(events, [write("fixture.mode", Index(1))], "{module} {host}");
        }
    }
}

#[kithara::test]
fn routing_menu_cannot_take_the_release_from_a_turn() {
    check(
        "Menu",
        1,
        &[
            RING,
            Press,
            Travel(0.0, 14.0),
            SPACE,
            Release,
            ESC,
            Travel(0.0, 14.0),
            ENTER,
            DOWN,
            ENTER,
        ],
        &[Scalar(0.6), Index(2)],
    );
}

#[kithara::test]
fn routing_menu_choice_and_dismissal_leave_the_keys_on_the_dial() {
    check(
        "Menu",
        1,
        &[Press, Release, DOWN, ENTER, END],
        &[Index(2), Scalar(1.0)],
    );
    check("Menu", 1, &[Touch, DOWN, ESC, UP], &[Scalar(0.55)]);
    check(
        "Menu",
        1,
        &[
            Press,
            Release,
            WIDE,
            Travel(100.0, 0.0),
            Press,
            Release,
            HOME,
        ],
        &[Scalar(0.0)],
    );
    check("Menu", 1, &[Press, Release, Disable, DOWN, ENTER], &[]);
}

#[kithara::test]
#[case::dial("Menu", -60.0)]
#[case::nested("Scroll", 0.0)]
fn a_menu_dismissal_keeps_the_press_until_release(#[case] kind: &str, #[case] up: f32) {
    check(
        kind,
        1,
        &[
            Act::Resize((240, 320)),
            Travel(0.0, up),
            Press,
            Release,
            Press,
            RING,
            Press,
            Travel(0.0, 14.0),
            Release,
            UP,
            Travel(0.0, -14.0),
            Press,
            Travel(0.0, 14.0),
            Release,
        ],
        &[Scalar(0.55), Scalar(0.65)],
    );
}

#[kithara::test]
fn an_outside_press_dismisses_the_menu_while_the_opening_button_is_down() {
    for kind in ["Menu", "Scroll"] {
        check(
            kind,
            1,
            &[
                WIDE,
                Press,
                Travel(120.0, 0.0),
                Secondary,
                Release,
                RightUp,
                END,
            ],
            &[Scalar(1.0)],
        );
        check(
            kind,
            1,
            &[
                WIDE,
                Press,
                Travel(120.0, 0.0),
                Secondary,
                RightUp,
                Travel(-103.0, 0.0),
                Press,
                Travel(0.0, 14.0),
                Release,
                END,
            ],
            &[Scalar(1.0)],
        );
        check(
            kind,
            1,
            &[
                WIDE,
                Press,
                Travel(120.0, 0.0),
                Act::MiddleDown,
                Act::MiddleUp,
                Release,
                HOME,
            ],
            &[Scalar(0.0)],
        );
    }
}

#[kithara::test]
fn a_middle_click_can_dismiss_a_menu_but_cannot_select_a_row() {
    check(
        "Scroll",
        1,
        &[
            WIDE,
            Press,
            Release,
            Travel(42.0, 7.0),
            Act::MiddleDown,
            Act::MiddleUp,
            DOWN,
            ENTER,
        ],
        &[Index(2)],
    );
    check(
        "Scroll",
        1,
        &[
            WIDE,
            Press,
            Travel(42.0, 7.0),
            Act::MiddleDown,
            Act::MiddleUp,
            Release,
            DOWN,
            ENTER,
        ],
        &[Index(2)],
    );
    check(
        "Menu",
        1,
        &[
            WIDE,
            Press,
            Release,
            Travel(120.0, 0.0),
            Act::MiddleDown,
            Act::MiddleUp,
            END,
        ],
        &[Scalar(1.0)],
    );
}

#[kithara::test]
fn a_secondary_press_outside_the_menu_dismisses_it_without_a_write() {
    check(
        "Menu",
        1,
        &[
            Press,
            Release,
            WIDE,
            Travel(100.0, 0.0),
            Secondary,
            RightUp,
            END,
        ],
        &[Scalar(1.0)],
    );
}

#[kithara::test]
fn a_repeated_press_keeps_the_selected_bar_button_focused() {
    check(
        "Bar",
        1,
        &[Travel(45.0, 0.0), Press, Press, Release, SPACE],
        &[Index(2), Index(2)],
    );
}

#[kithara::test]
fn a_secondary_press_focuses_the_part_of_the_bar_it_hits() {
    check(
        "Bar",
        1,
        &[Travel(-55.0, 0.0), Secondary, RightUp, END],
        &[Scalar(1.0)],
    );
    for (across, mode) in [(0.0, 0), (22.0, 1), (45.0, 2)] {
        check(
            "Bar",
            1,
            &[Travel(across, 0.0), Secondary, RightUp, SPACE],
            &[Index(mode)],
        );
    }
}

#[kithara::test]
fn routing_bar_selects_directly_and_stops_at_its_ends() {
    let last = Travel(45.0, 0.0);
    let first = Travel(-55.0, 0.0);
    check("Bar", 0, &[first, Press, Release, Wheel, END], &[]);
    check(
        "Bar",
        0,
        &[last, Press, Release, SPACE],
        &[Index(2), Index(2)],
    );
    check(
        "Bar",
        1,
        &[first, Press, Travel(110.0, 0.0), Blur, Release],
        &[Scalar(0.0), Scalar(1.0), Scalar(0.5)],
    );
    check("Bar", 1, &[Disable, last, Press, Release, ENTER], &[]);
}

#[kithara::test]
fn routing_menu_follows_the_dial_when_its_parent_scrolls() {
    check(
        "Scroll",
        0,
        &[
            Press,
            Release,
            Travel(92.0, 0.0),
            Wheel,
            Travel(-70.0, -79.0),
            Press,
            Release,
        ],
        &[Index(2)],
    );
}

fn advanced(events: &[UiEvent]) -> bool {
    matches!(events,
        [UiEvent::Scroll { path, phase: ScrollPhase::Rest { changed: true }, position, .. }]
        if path == "demo/list" && position.key == 9)
}

#[kithara::test]
fn a_menu_dismissal_blocks_a_second_pan_until_release() {
    for module in MODULES {
        let resolver = page(module, SNAP_LIST, false);
        let (dial, tail) = with_retained(&resolver, routing_page(None), |ui| {
            let dial = centre(laid(ui, DIAL));
            (dial, pt(dial.x, laid(ui, "demo/tail").y + 6.0))
        });
        let pan = pt(tail.x, tail.y - 12.0);
        let steps = [
            Step::Touch(0, Down, dial),
            Step::Touch(0, Up, dial),
            Step::Touch(1, Down, dial),
            Step::Touch(2, Down, tail),
            Step::Touch(2, Move, pan),
            Step::Touch(2, Up, pan),
            Step::Touch(1, Up, dial),
            Step::Wheel(tail, -1.0),
        ];
        let events = both(&resolver, || routing_page(None), &steps);
        assert!(
            events.iter().all(|trace| advanced(trace)),
            "{module}: {events:?}"
        );
    }
}

#[kithara::test]
#[case::dismiss(false)]
#[case::next_finger(true)]
fn a_menu_dismissal_in_one_frame_releases_the_viewport(#[case] next_finger: bool) {
    for module in MODULES {
        let resolver = page(module, SNAP_LIST, false);
        let dial = with_retained(&resolver, routing_page(None), |ui| centre(laid(ui, DIAL)));
        let document = compiled(&resolver);
        for end in [Up, Cancel] {
            let mut host = Immediate::mount(routing_page(None), &document, builtin::skin(), WINDOW);
            assert!(host.touch_at(dial), "{module}");
            if next_finger {
                host.fingers_before_redraw([(1, Down, dial), (1, end, dial), (2, Down, dial)]);
                host.finger_at(2, Cancel, dial);
            } else {
                host.fingers_before_redraw([(1, Down, dial), (1, end, dial)]);
            }
            host.wheel_at(pt(dial.x + 160.0, dial.y), -1.0);
            assert!(advanced(&host.app().published), "{module} {end:?}");
        }
    }
}

#[kithara::test]
fn a_menu_leaves_the_wheel_outside_its_rows_to_the_snap_viewport() {
    for module in MODULES {
        let resolver = page(module, SNAP_LIST, false);
        let dial = with_retained(&resolver, routing_page(None), |ui| centre(laid(ui, DIAL)));
        let free = pt(dial.x + 160.0, dial.y);
        let steps = [
            Step::Touch(0, Down, dial),
            Step::Touch(0, Up, dial),
            Step::Wheel(free, -1.0),
        ];
        let events = both(&resolver, || routing_page(None), &steps);
        assert!(
            events.iter().all(|trace| advanced(trace)),
            "{module}: {events:?}"
        );
    }
}

#[kithara::test]
#[case::row("Menu", 34.0, 34.0)]
#[case::title(r#"Menu, title: "ROUTE""#, 27.0, 54.0)]
fn the_wheel_over_a_menu_cannot_turn_the_page(
    #[case] menu: &str,
    #[case] wheel: f32,
    #[case] row: f32,
) {
    for module in MODULES {
        let resolver = page(module, &SNAP_LIST.replace("Menu", menu), false);
        let dial = with_retained(&resolver, routing_page(None), |ui| centre(laid(ui, DIAL)));
        let over = |offset| pt(dial.x + 42.0, dial.y + offset);
        let steps = [
            Step::Click(dial),
            Step::Wheel(over(wheel), -1.0),
            Step::Click(over(row)),
        ];
        for events in both(&resolver, || routing_page(None), &steps) {
            assert_eq!(events, [write("fixture.scope", Index(0))], "{module}");
        }
    }
}

#[kithara::test]
#[case::over_visible_row(7.0)]
#[case::below_flipped_menu(-79.0)]
fn a_resized_menu_blocks_the_wheel_only_over_its_visible_rows(#[case] up: f32) {
    check(
        "Scroll",
        0,
        &[
            Press,
            Release,
            Act::Resize((160, 200)),
            Travel(42.0, up),
            Wheel,
            Press,
            Release,
        ],
        &[Index(2)],
    );
}

#[kithara::test]
#[case::below((240, 320), -169.0)]
#[case::small_window((80, 70), 40.0)]
fn routing_menu_hit_follows_the_visible_list_after_resize(
    #[case] size: (u32, u32),
    #[case] up: f32,
) {
    check(
        "Menu",
        0,
        &[
            Press,
            Release,
            Act::Resize(size),
            Travel(12.0, up),
            Press,
            Release,
            UP,
        ],
        &[Index(2), Scalar(0.55)],
    );
}

#[kithara::test]
fn routing_off_keeps_the_amount_until_the_mode_changes() {
    check(
        "Step",
        0,
        &[RING, Wheel, Press, Release, END, BACK, Press, Release, UP],
        &[Index(1), Scalar(0.55)],
    );
    check(
        "Menu",
        0,
        &[Touch, WIDE, DOWN, SPACE, UP],
        &[Index(1), Scalar(0.55)],
    );
    for control in ["Step", "Menu", "Bar"] {
        check(control, 3, &[Touch, Press, Release, END, ENTER, Wheel], &[]);
    }
}

#[kithara::test]
fn routing_step_that_replaced_a_menu_selects_at_once() {
    const MENU: &str = r#"DualRingKnob(id: "dial", read: Model(id: "fixture.dial"),
        write: Parameter(id: "fixture.dial"), mode: Model(id: "fixture.mode"),
        write_mode: Command(id: "fixture.mode"), items: ["OFF", "SND", "INS"], selector: Menu)"#;
    let step = MENU.replace("selector: Menu", "selector: Step");
    for module in MODULES {
        let resolver = adaptive(module, MENU, &step);
        let acts = [
            Press,
            Release,
            DOWN,
            WIDE,
            Travel(8.0, 0.0),
            Press,
            Release,
            ENTER,
        ];
        for (host, events) in published(&resolver, Desk::styled(0.5), DIAL, &acts) {
            assert_eq!(
                events,
                [
                    write("fixture.mode", Index(1)),
                    write("fixture.mode", Index(2))
                ],
                "{module} {host}"
            );
        }
    }
}

#[kithara::test]
fn routing_a_dial_that_writes_elsewhere_ends_the_gesture() {
    const STEP: &str = r#"DualRingKnob(id: "dial", read: Model(id: "fixture.dial"),
        write: Parameter(id: "fixture.dial"), mode: Model(id: "fixture.mode"),
        write_mode: Command(id: "fixture.mode"), items: ["OFF", "SND", "INS"], selector: Step)"#;
    let amount = STEP.replace(
        "write: Parameter(id: \"fixture.dial\")",
        "write: Parameter(id: \"fixture.gain\")",
    );
    let mode = STEP.replace(
        "write_mode: Command(id: \"fixture.mode\")",
        "write_mode: Command(id: \"fixture.select\")",
    );
    let tap = [Finger(Down, 0.0), WIDE, Finger(Up, 0.0)];
    let cases: [Case<'_>; 3] = [
        (
            &amount,
            &[
                RING,
                Press,
                Travel(0.0, 14.0),
                WIDE,
                Travel(0.0, 14.0),
                Release,
            ],
            &[write("fixture.dial", Scalar(0.6))],
        ),
        (&amount, &tap, &[]),
        (&mode, &tap, &[]),
    ];
    for (moved, acts, expected) in cases {
        for module in MODULES {
            let resolver = adaptive(module, STEP, moved);
            for (host, events) in published(&resolver, Desk::styled(0.5), DIAL, acts) {
                assert_eq!(events.len(), expected.len(), "{module} {host}");
                for (event, wanted) in events.iter().zip(expected) {
                    let UiEvent::Write { key, value } = event else {
                        panic!("{module} {host}: unexpected {event:?}");
                    };
                    let matches = match (key.as_str(), value, wanted) {
                        (
                            "fixture.dial",
                            Scalar(v),
                            UiEvent::Write {
                                value: Scalar(w), ..
                            },
                        ) => (v - w).abs() < 1e-5,
                        _ => event == wanted,
                    };
                    assert!(matches, "{module} {host}: {event:?} expected {wanted:?}");
                }
            }
        }
    }
}

#[kithara::test]
#[case::dial("Menu")]
#[case::nested("Scroll")]
fn an_unnamed_press_dismisses_the_menu_before_or_after_release(#[case] kind: &str) {
    check(
        kind,
        1,
        &[WIDE, Press, Travel(120.0, 0.0), Act::Unnamed, Release, END],
        &[Scalar(1.0)],
    );
    check(
        kind,
        1,
        &[WIDE, Press, Release, Travel(120.0, 0.0), Act::Unnamed, END],
        &[Scalar(1.0)],
    );
}

#[kithara::test]
fn an_unnamed_press_cannot_select_a_menu_row() {
    check(
        "Scroll",
        1,
        &[
            WIDE,
            Press,
            Release,
            Travel(42.0, 7.0),
            Act::Unnamed,
            DOWN,
            ENTER,
        ],
        &[Index(2)],
    );
}

#[kithara::test]
fn the_mouse_keeps_the_lead_until_the_last_button_lifts_after_menu_dismissal() {
    check(
        "Menu",
        1,
        &[
            Act::Resize((240, 320)),
            Travel(0.0, -60.0),
            Press,
            Release,
            Press,
            Secondary,
            Release,
            Finger(Down, 0.0),
            Finger(Move, 14.0),
            Finger(Up, 0.0),
            RightUp,
        ],
        &[],
    );
}
