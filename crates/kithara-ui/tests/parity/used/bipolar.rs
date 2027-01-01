use std::cell::Cell;

use iced::{
    mouse::{
        Button::Right,
        Event::{ButtonPressed, ButtonReleased},
    },
    time::Instant,
    window::Event::RedrawRequested,
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Ui},
    builtin,
    draw::Pt,
    interact::{Input, MOUSE, PointerButton, PointerId, PointerInput, PointerPhase, ScrollAxis},
    render::{ReadValue, Reads, ScrollPhase, ScrollSnap, Skin, SnapMode, UiEvent, WriteValue},
};

use super::{
    dial::{
        Act, CLICK, DIAL, Desk, END, ENTER, HOME, LEFT, MODULES, SPACE, UP, WIDE, adaptive,
        documents, published, retained, row, write,
    },
    modal::{Page, Step, WINDOW, both, centre, compiled, laid, page, with_retained},
    press::trigger,
    rack::{app, assert_both, pt},
};
use crate::immediate::Immediate;

fn assert_edits(host: &str, events: &[UiEvent], expected: &[Option<f64>]) {
    assert_eq!(events.len(), expected.len(), "{host}: {events:?}");
    for (event, amount) in events.iter().zip(expected) {
        let same = amount.as_ref().map_or_else(
            || *event == trigger("fixture.show1"),
            |target| {
                matches!(event,
                    UiEvent::Write { key, value: WriteValue::Scalar(value) }
                    if key == "fixture.dial" && (value - target).abs() < 1.0e-5
                        && (*target != 0.0 || *value == 0.0)
                )
            },
        );
        assert!(same, "{host}: {event:?} instead of {amount:?}");
    }
}

fn assert_wrote(fields: &str, start: f64, acts: &[Act], expected: &[Option<f64>]) {
    let node = format!(
        r#"BipolarKnob(id: "dial", read: Model(id: "fixture.dial"),
            write: Parameter(id: "fixture.dial"), {fields})"#
    );
    for module in MODULES {
        let resolver = row(module, 0.0, 30.0, &node);
        for (host, events) in published(&resolver, Desk::at(start), DIAL, acts) {
            assert_edits(host, &events, expected);
        }
    }
}

const PRESS: &str = r#"press: Command(id: "fixture.show1")"#;

#[kithara::test]
fn a_hand_crosses_the_centre_through_an_exact_zero() {
    assert_wrote(
        PRESS,
        -0.35,
        &[
            Act::Press,
            Act::Travel(0.0, 42.0),
            Act::Travel(0.0, 2.8),
            Act::Travel(0.0, 2.8),
            Act::Travel(0.0, 14.0),
            Act::Release,
        ],
        &[None, Some(-0.05), Some(0.0), Some(0.09)],
    );
    let edge = [Act::Press, Act::Travel(0.0, 5.6), Act::Release];
    assert_wrote("", 0.0, &edge, &[Some(0.04)]);
}

#[kithara::test]
fn a_shift_drag_selects_the_row_and_turns_at_quarter_speed() {
    assert_wrote(
        PRESS,
        0.25,
        &[
            Act::Shift(true),
            Act::Press,
            Act::Travel(0.0, 56.0),
            Act::Release,
        ],
        &[None, Some(0.35)],
    );
}

#[kithara::test]
fn a_double_click_resets_and_presses_once() {
    assert_wrote(PRESS, 0.7, &[CLICK, CLICK].concat(), &[None, Some(0.0)]);
}

#[kithara::test]
fn keys_and_the_wheel_step_out_of_the_centre_and_stop_in_it() {
    let acts = [
        &CLICK[..],
        &[UP, LEFT, LEFT, UP, HOME, ENTER, END, SPACE, UP, Act::Zero],
        &[Act::Wheel],
    ]
    .concat();
    assert_wrote(
        "",
        0.0,
        &acts,
        &[0.05, 0.0, -0.05, 0.0, -1.0, 0.0, 1.0, 0.0, 0.05, 0.0, 0.05].map(Some),
    );
}

#[kithara::test]
fn a_dial_with_nothing_to_turn_writes_nothing() {
    let acts = [
        &[Act::Wheel, Act::Press, Act::Travel(0.0, 28.0), Act::Release][..],
        &[UP, Act::Zero],
    ]
    .concat();
    assert_wrote(PRESS, 1.5, &acts, &[]);
    assert_wrote(PRESS, f64::NAN, &acts, &[]);
    let disabled = format!(r#"{PRESS}, disabled: Model(id: "fixture.disabled")"#);
    assert_wrote(PRESS, 0.5, &[&[Act::Hide], &acts[..]].concat(), &[]);
    assert_wrote(&disabled, 0.5, &[&[Act::Disable], &acts[..]].concat(), &[]);
}

const DIAL_NODE: &str = r#"BipolarKnob(id: "dial", read: Model(id: "fixture.dial"),
        write: Parameter(id: "fixture.dial"))"#;

#[kithara::test]
fn removing_or_rebinding_a_dial_ends_the_turn_without_a_write() {
    let optional = format!(
        r#"Optional(id: "slot", hidden: Model(id: "fixture.disabled"), child: {DIAL_NODE})"#
    );
    let other = DIAL_NODE.replace("fixture.dial", "fixture.gain");
    for module in MODULES {
        for (resolver, change) in [
            (row(module, 0.0, 30.0, &optional), Act::Disable),
            (adaptive(module, DIAL_NODE, &other), WIDE),
        ] {
            let acts = [Act::Press, TURN, change, TURN, Act::Release, Act::Blur];
            for (host, events) in published(&resolver, Desk::at(0.5), DIAL, &acts) {
                assert_edits(host, &events, &[Some(0.6)]);
            }
        }
    }
}

#[kithara::test]
fn switching_tabs_cannot_write_the_old_value_to_the_new_dial() {
    let mut resolver = documents("page", DIAL_NODE);
    resolver.insert(
        "page.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "tabs",
        root: Tabs(state: "shown", initial: "one", pages: {
            "one": Module(instance: "demo", source: "page.kmodule.ron"),
            "two": Module(instance: "demo", source: "other.kmodule.ron"),
        }))"#,
    );
    let other = DIAL_NODE.replace("fixture.dial", "fixture.gain");
    resolver.insert(
        "other.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1,
        id: "other", chrome: Plain, root: {other})"#
        ),
    );
    retained(
        &resolver,
        Desk::at(0.5),
        DIAL,
        &[Act::Press, TURN],
        |ui, at| {
            ui.stand("shown", "two")
                .expect("the fixture declares both tabs");
            point(ui, MOUSE, None, PointerPhase::Up, at);
            assert_edits("retained", &ui.app().published, &[Some(0.6)]);
        },
    );
}

#[kithara::test]
fn a_dial_of_another_endpoint_does_not_inherit_the_keys() {
    let other = DIAL_NODE.replace("fixture.dial", "fixture.gain");
    for module in MODULES {
        let resolver = adaptive(module, DIAL_NODE, &other);
        let desk = Desk::styled(0.0);
        let acts = [&CLICK[..], &[WIDE, END], &CLICK, &[UP]].concat();
        for (host, events) in published(&resolver, desk, DIAL, &acts) {
            assert_eq!(
                events,
                [write("fixture.gain", WriteValue::Scalar(0.75))],
                "{module} {host}"
            );
        }
    }
}

#[kithara::test]
#[case::second_press(&[Act::Press, TURN, Act::Press, TURN, Act::Blur, TURN, Act::Release], &TURNED)]
#[case::second_press_beside(
    &[Act::Press, TURN, ASIDE, Act::Press, BACK, TURN, Act::Blur],
    &TURNED
)]
#[case::finger_after_a_right_click(
    &[Act::Press, TURN, Act::Secondary, Act::RightUp, Act::Touch, TURN, Act::Blur],
    &TURNED
)]
#[case::finger_after_a_right_press(
    &[Act::Secondary, Act::Press, TURN, Act::RightUp, Act::Touch, TURN, Act::Blur],
    &TURNED
)]
#[case::finger_while_the_right_button_stays_down(
    &[Act::Press, Act::Secondary, Act::Release, UP, Act::Touch, Act::RightUp],
    &[None, Some(0.55)]
)]
#[case::middle_held(&[Act::MiddleDown, Act::Touch, Act::MiddleUp], &[])]
#[case::middle_released(&[Act::MiddleDown, Act::MiddleUp, Act::Touch], &[None])]
#[case::reset_while_right_held(
    &[Act::Press, Act::Secondary, ENTER, Act::Release, Act::Touch, Act::RightUp],
    &[None, Some(0.0)]
)]
#[case::a_double_right_click(
    &[Act::Press, TURN, Act::Secondary, Act::RightUp, Act::RightAgain, TURN, Act::Blur],
    &TURNED
)]
#[case::a_button_without_a_name(&[Act::Press, TURN, Act::Unnamed, TURN, Act::Blur], &TURNED)]
#[case::a_reset_by_a_key(
    &[Act::Press, TURN, ENTER, TURN, Act::Blur, Act::Release],
    &[None, Some(0.6), Some(0.0)]
)]
#[case::keys_after_a_right_click(&[Act::Secondary, Act::RightUp, END], &[Some(1.0)])]
fn one_hand_holds_the_dial(#[case] acts: &[Act], #[case] expected: &[Option<f64>]) {
    assert_wrote(PRESS, 0.5, acts, expected);
}

const TURN: Act = Act::Travel(0.0, 14.0);
const ASIDE: Act = Act::Travel(60.0, 0.0);
const BACK: Act = Act::Travel(-60.0, 0.0);
const TURNED: [Option<f64>; 4] = [None, Some(0.6), Some(0.7), Some(0.5)];

const LIST: &str = r#"Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)),
        child: Column(gap: 0.0, pad: 0.0, children: [
            BipolarKnob(id: "dial", read: Model(id: "fixture.dial"),
                write: Parameter(id: "fixture.dial"), press: Command(id: "fixture.pick")),
            Pressable(id: "row0", press: Command(id: "fixture.row0"),
                child: Spacer(id: "row0-face", size: Some((w: Fill, h: Fixed(20.0))))),
            Spacer(id: "tail", size: Some((w: Fill, h: Fixed(400.0)))),
        ]))"#;

#[kithara::test]
fn a_cancelled_finger_restores_the_dial_inside_a_scroll() {
    let edit = |value| write("fixture.dial", WriteValue::Scalar(value));
    for module in MODULES {
        let resolver = page(module, LIST, false);
        let [dial, row] = with_retained(&resolver, app(), |ui| {
            ["demo/dial", "demo/row0-face"].map(|path| centre(laid(ui, path)))
        });
        let down = pt(dial.x, dial.y + 35.0);
        assert_both(
            &resolver,
            &[
                Step::Touch(1, PointerPhase::Down, dial),
                Step::Touch(1, PointerPhase::Move, down),
                Step::Touch(1, PointerPhase::Cancel, down),
                Step::Touch(1, PointerPhase::Up, down),
                Step::Click(row),
            ],
            &[
                trigger("fixture.pick"),
                edit(0.25),
                edit(0.5),
                trigger("fixture.row0"),
            ],
            module,
        );
    }
}

fn point<A: App>(
    ui: &mut Ui<'_, A>,
    id: PointerId,
    button: Option<PointerButton>,
    phase: PointerPhase,
    at: Pt,
) {
    let pointer = PointerInput::new(id, button, phase, Some(at), 1);
    ui.input(Input::Pointer(pointer));
}

struct RebindingPage {
    page: Page,
    initial: ScrollSnap,
    replacement: ScrollSnap,
    rebound: Cell<bool>,
}

impl RebindingPage {
    fn new() -> Self {
        Self {
            page: Page::default(),
            initial: pages(9),
            replacement: pages(11),
            rebound: Cell::new(false),
        }
    }
}

impl Reads for RebindingPage {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        self.page.get(endpoint)
    }

    fn scroll(&self, _: &str) -> Option<&ScrollSnap> {
        Some(if self.rebound.get() {
            &self.replacement
        } else {
            &self.initial
        })
    }
}

impl App for RebindingPage {
    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    delegate::delegate! {
        to self.page {
            fn document(&self) -> &str;
            fn skin(&self) -> &Skin;
            fn update(&mut self, event: UiEvent);
        }
    }
}

#[kithara::test]
#[case::same(false)]
#[case::rebound(true)]
fn a_scroll_leaves_the_other_button_free_to_lift(#[case] rebound: bool) {
    let expected = [trigger("fixture.pick"), trigger("fixture.pick")];
    for module in MODULES {
        let resolver = page(module, LIST, false);
        let (dial, surface, finger) = with_retained(&resolver, RebindingPage::new(), |ui| {
            let dial = centre(laid(ui, DIAL));
            let tail = laid(ui, "demo/tail");
            let surface = pt(dial.x, tail.y + 4.0);
            let finger = pt(dial.x + 10.0, dial.y);
            let primary = Some(PointerButton::Primary);
            let secondary = Some(PointerButton::Secondary);
            for (button, phase, at) in [
                (None, PointerPhase::Move, dial),
                (primary, PointerPhase::Down, dial),
                (secondary, PointerPhase::Down, dial),
                (primary, PointerPhase::Up, dial),
            ] {
                point(ui, MOUSE, button, phase, at);
            }
            point(ui, PointerId::finger(2), None, PointerPhase::Down, finger);
            assert_eq!(ui.app().page.published, expected[..1], "{module} retained");
            point(ui, MOUSE, None, PointerPhase::Move, surface);
            point(ui, MOUSE, primary, PointerPhase::Down, surface);
            if rebound {
                ui.app().rebound.set(true);
                ui.frame(Duration::ZERO);
            }
            point(ui, MOUSE, secondary, PointerPhase::Up, surface);
            point(ui, MOUSE, primary, PointerPhase::Up, surface);
            point(ui, PointerId::finger(1), None, PointerPhase::Down, finger);
            assert_eq!(ui.app().page.published, expected, "{module} retained");
            (dial, surface, finger)
        });
        let document = compiled(&resolver);
        let mut host = Immediate::mount(RebindingPage::new(), &document, builtin::skin(), WINDOW);
        host.press_at(dial);
        host.play(dial.into(), &iced::Event::Mouse(ButtonPressed(Right)));
        host.release_at(dial);
        host.finger_at(2, PointerPhase::Down, finger);
        assert_eq!(host.app().page.published, expected[..1], "{module}");
        host.press_at(surface);
        host.app().rebound.set(rebound);
        let secondary_taken = host.play(surface.into(), &iced::Event::Mouse(ButtonReleased(Right)));
        let primary_taken = host.release_at(surface);
        host.finger_at(1, PointerPhase::Down, finger);

        assert_eq!(host.app().page.published, expected, "{module} immediate");
        assert!(!secondary_taken, "{module} secondary release");
        assert!(primary_taken, "{module} primary release");
    }
}

fn pages(last: u64) -> ScrollSnap {
    ScrollSnap::builder()
        .axis(ScrollAxis::Vertical)
        .snap(SnapMode::Page)
        .keys(vec![7, last])
        .build()
}

pub(super) fn routing_page(slot: Option<&str>) -> Page {
    let mut snap = pages(9);
    if let Some(path) = slot {
        snap.slots.insert(path.to_owned(), 7);
    }
    Page {
        snap: Some(snap),
        ..Page::default()
    }
}

#[kithara::test]
#[case::stationary(false)]
#[case::turned(true)]
fn a_held_dial_stops_its_coast_and_blocks_a_second_pan(#[case] turn: bool) {
    let elapsed = Duration::from_secs(1);
    for module in MODULES {
        let resolver = page(module, LIST, false);
        let document = compiled(&resolver);
        let mut host = Immediate::mount(routing_page(None), &document, builtin::skin(), WINDOW);
        with_retained(&resolver, routing_page(None), |ui| {
            let dial = centre(laid(ui, DIAL));
            let tail = pt(dial.x, laid(ui, "demo/tail").y + 6.0);
            let pan = pt(tail.x, tail.y - 12.0);
            for (phase, at) in [(PointerPhase::Down, tail), (PointerPhase::Move, pan)] {
                point(ui, PointerId::finger(1), None, phase, at);
                host.finger_at(1, phase, at);
            }
            point(ui, PointerId::finger(1), None, PointerPhase::Up, pan);
            host.fingers_before_redraw([(1, PointerPhase::Up, pan)]);
            let starts = [&ui.app().published, &host.app().published].map(|events| {
                let phases = events.iter().map(|event| match event {
                    UiEvent::Scroll { path, phase, .. } if path == "demo/list" => Some(*phase),
                    _ => None,
                });
                let expected = [ScrollPhase::Motion, ScrollPhase::Release { changed: false }];
                assert!(phases.eq(expected.map(Some)), "{module}: {events:?}");
                events.len()
            });
            for (id, phase, at) in [
                (2, PointerPhase::Down, dial),
                (3, PointerPhase::Down, tail),
                (3, PointerPhase::Move, pan),
                (3, PointerPhase::Up, pan),
            ] {
                point(ui, PointerId::finger(id), None, phase, at);
                host.finger_at(id, phase, at);
            }
            ui.frame(elapsed);
            let now = Instant::now();
            for frame in [now, now + elapsed] {
                host.window_at(dial, RedrawRequested(frame));
            }
            let mut end = dial;
            if turn {
                end.y += 35.0;
                point(ui, PointerId::finger(2), None, PointerPhase::Move, end);
                host.finger_at(2, PointerPhase::Move, end);
            }
            let frames = host.frames();
            point(ui, PointerId::finger(2), None, PointerPhase::Up, end);
            host.finger_at(2, PointerPhase::Up, end);
            assert!(host.frames() > frames, "{module} did not redraw on release");
            let edits = [
                trigger("fixture.pick"),
                write("fixture.dial", WriteValue::Scalar(0.25)),
            ];
            for (events, start) in [&ui.app().published, &host.app().published]
                .into_iter()
                .zip(starts)
            {
                assert_eq!(&events[start..], &edits[..=usize::from(turn)], "{module}");
            }
            ui.frame(elapsed);
            host.window_at(end, RedrawRequested(now + elapsed * 2));
            for events in [&ui.app().published, &host.app().published] {
                assert!(
                    matches!(events.last(), Some(UiEvent::Scroll {
                        phase: ScrollPhase::Rest { changed: false }, position, ..
                    }) if position.key == 7),
                    "{module}: {events:?}"
                );
            }
        });
    }
}

#[kithara::test]
fn a_slotted_pressable_leaves_the_next_finger_free_to_turn_a_dial() {
    for module in MODULES {
        let resolver = page(module, LIST, false);
        let aligned = || routing_page(Some("demo/row0"));
        let [row, dial] = with_retained(&resolver, aligned(), |ui| {
            ["demo/row0-face", DIAL].map(|path| centre(laid(ui, path)))
        });
        let steps = [
            Step::Touch(1, PointerPhase::Down, row),
            Step::Touch(1, PointerPhase::Up, row),
            Step::Touch(2, PointerPhase::Down, dial),
            Step::Touch(2, PointerPhase::Up, dial),
        ];
        for events in both(&resolver, aligned, &steps) {
            assert!(
                matches!(events.as_slice(),
                    [UiEvent::Scroll {path, phase: ScrollPhase::Tap { key: 7 }, ..}, picked]
                    if path == "demo/list" && *picked == trigger("fixture.pick")
                ),
                "{module}: {events:?}"
            );
        }
    }
}

#[kithara::test]
fn a_covered_slot_cannot_admit_a_finger_to_the_front_dial() {
    const OVERLAP: &str = r#"Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)),
    child: Stage(id: "stage", size: Some((w: Fill, h: Fixed(240.0))), children: [
        Chip(id: "rear", label: "REAR", size: (w: Fixed(200.0), h: Fixed(200.0)),
            read: Model(id: "fixture.open"), write: Command(id: "fixture.row0")),
        BipolarKnob(id: "dial", read: Model(id: "fixture.dial"),
            write: Parameter(id: "fixture.dial"), press: Command(id: "fixture.pick")),
    ]))"#;

    for module in MODULES {
        let resolver = page(module, OVERLAP, false);
        let aligned = || routing_page(Some("demo/rear"));
        let (dial, retained) = with_retained(&resolver, aligned(), |ui| {
            let dial = centre(laid(ui, DIAL));
            assert!(laid(ui, "demo/rear").contains(dial), "{module}");
            let secondary = Some(PointerButton::Secondary);
            let finger = PointerId::finger(1);
            for (id, button, phase, at) in [
                (MOUSE, None, PointerPhase::Move, dial),
                (MOUSE, secondary, PointerPhase::Down, dial),
                (finger, None, PointerPhase::Down, dial),
                (finger, None, PointerPhase::Up, dial),
            ] {
                point(ui, id, button, phase, at);
            }
            assert!(ui.app().published.is_empty(), "{module}");
            let next = PointerId::finger(2);
            for (id, button, phase, at) in [
                (MOUSE, secondary, PointerPhase::Up, dial),
                (next, None, PointerPhase::Down, dial),
                (next, None, PointerPhase::Up, dial),
            ] {
                point(ui, id, button, phase, at);
            }
            (dial, ui.app().published.clone())
        });

        let document = compiled(&resolver);
        let mut host = Immediate::mount(aligned(), &document, builtin::skin(), WINDOW);
        host.hover_at(dial);
        host.play(dial.into(), &iced::Event::Mouse(ButtonPressed(Right)));
        host.finger_at(1, PointerPhase::Down, dial);
        host.finger_at(1, PointerPhase::Up, dial);
        assert!(
            host.app().published.is_empty(),
            "{module}: {:?}",
            host.app().published
        );
        host.play(dial.into(), &iced::Event::Mouse(ButtonReleased(Right)));
        host.finger_at(2, PointerPhase::Down, dial);
        host.finger_at(2, PointerPhase::Up, dial);

        let expected = [trigger("fixture.pick")];
        assert_eq!(retained, expected, "{module} retained");
        assert_eq!(host.app().published, expected, "{module} immediate");
    }
}

const COLUMNS: &str = r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
    Scroll(id: "a", size: (w: Fill, h: Fixed(80.0)),
        child: Column(gap: 0.0, pad: 0.0, children: [
            BipolarKnob(id: "dial", read: Model(id: "fixture.dial"),
                write: Parameter(id: "fixture.dial"), press: Command(id: "fixture.pick")),
            Spacer(id: "a0", size: (w: Fill, h: Fixed(400.0))),
        ])),
    Scroll(id: "b", size: (w: Fill, h: Fixed(80.0)),
        child: Spacer(id: "b0", size: (w: Fill, h: Fixed(400.0)))),
])"#;

fn assert_routing_columns(events: &[UiEvent], module: &str, mouse_first: bool) {
    let mut edits = Vec::new();
    let mut releases = Vec::new();
    for event in events {
        if let UiEvent::Scroll {
            path,
            phase,
            position,
        } = event
        {
            assert_eq!(path, "demo/b", "{module} {mouse_first}");
            if let ScrollPhase::Release { changed: true } = phase {
                releases.push(position.key);
            }
        } else {
            edits.push(event);
        }
    }
    assert_eq!(releases, [9], "{module} {mouse_first}: {events:?}");
    assert!(
        matches!(edits.as_slice(), [pick, UiEvent::Write { key, .. }]
            if **pick == trigger("fixture.pick") && key == "fixture.dial"),
        "{module} {mouse_first}: {events:?}"
    );
}

#[kithara::test]
fn a_mouse_pan_and_a_finger_turn_in_separate_columns() {
    for module in MODULES {
        for mouse_first in [true, false] {
            let resolver = page(module, COLUMNS, false);
            let aligned = || routing_page(None);
            let (dial, start, end, turned, retained) = with_retained(&resolver, aligned(), |ui| {
                let dial = centre(laid(ui, DIAL));
                let free = laid(ui, "demo/b0");
                let start = pt(free.x + free.w * 0.5, free.y + 70.0);
                let end = pt(start.x, start.y - 60.0);
                let turned = pt(dial.x, dial.y + 35.0);
                let primary = Some(PointerButton::Primary);
                let finger = PointerId::finger(1);
                let mouse_down = (MOUSE, primary, PointerPhase::Down, start);
                let finger_down = (finger, None, PointerPhase::Down, dial);
                let [first, second] = if mouse_first {
                    [mouse_down, finger_down]
                } else {
                    [finger_down, mouse_down]
                };
                for (id, button, phase, at) in [
                    (MOUSE, None, PointerPhase::Move, start),
                    first,
                    second,
                    (MOUSE, None, PointerPhase::Move, end),
                    (MOUSE, primary, PointerPhase::Up, end),
                    (finger, None, PointerPhase::Move, turned),
                    (finger, None, PointerPhase::Up, turned),
                ] {
                    point(ui, id, button, phase, at);
                }
                (dial, start, end, turned, ui.app().published.clone())
            });

            let document = compiled(&resolver);
            let mut host = Immediate::mount(aligned(), &document, builtin::skin(), WINDOW);
            host.hover_at(start);
            if mouse_first {
                host.press_at(start);
                host.finger_at(1, PointerPhase::Down, dial);
            } else {
                host.finger_at(1, PointerPhase::Down, dial);
                host.press_at(start);
            }
            host.hover_at(end);
            host.release_at(end);
            host.finger_at(1, PointerPhase::Move, turned);
            host.finger_at(1, PointerPhase::Up, turned);

            assert_routing_columns(&retained, module, mouse_first);
            assert_routing_columns(&host.app().published, module, mouse_first);
        }
    }
}

fn assert_capture_kept(
    module: &str,
    name: &str,
    events: &[UiEvent],
    [repeat, up, pan]: [usize; 3],
) {
    let last = |events: &[UiEvent]| {
        events.iter().rev().find_map(|event| match event {
            UiEvent::Write {
                key,
                value: WriteValue::Scalar(value),
            } if key == "fixture.dial" => Some(*value),
            _ => None,
        })
    };
    let moved = |events: &[UiEvent]| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::Scroll { .. }))
    };
    let before = last(&events[..repeat]);
    let after = last(&events[repeat..up]);
    assert!(
        before.is_some() && after.is_some(),
        "{module} {name} lost the drag: {events:?}"
    );
    assert_ne!(before, after, "{module} {name} stopped turning: {events:?}");
    assert_eq!(
        [&events[..up], &events[up..pan], &events[pan..]].map(moved),
        [false, true, true],
        "{module} {name} scroll during capture, mouse pan and finger pan: {events:?}"
    );
}

#[kithara::test]
fn a_pointer_that_drags_a_dial_cannot_start_a_scroll_over_free_content() {
    for module in MODULES {
        for (source, window) in [(LIST, "demo/list"), (COLUMNS, "demo/b")] {
            let resolver = page(module, source, false);
            let aligned = || routing_page(None);
            let (dial, free, first, second) = with_retained(&resolver, aligned(), |ui| {
                let dial = centre(laid(ui, DIAL));
                let area = laid(ui, window);
                let free = pt(area.x + area.w * 0.5, area.y + area.h - 8.0);
                let first = pt(dial.x, dial.y + 35.0);
                let second = pt(dial.x, dial.y + 20.0);
                let lifted = pt(free.x, free.y - 40.0);
                let primary = Some(PointerButton::Primary);
                point(ui, MOUSE, primary, PointerPhase::Down, dial);
                point(ui, MOUSE, None, PointerPhase::Move, first);
                point(ui, MOUSE, primary, PointerPhase::Down, free);
                let boundary = ui.app().published.len();
                point(ui, MOUSE, None, PointerPhase::Move, second);
                point(ui, MOUSE, primary, PointerPhase::Up, second);
                let up = ui.app().published.len();
                point(ui, MOUSE, primary, PointerPhase::Down, free);
                point(ui, MOUSE, None, PointerPhase::Move, lifted);
                point(ui, MOUSE, primary, PointerPhase::Up, lifted);
                let pan = ui.app().published.len();
                let finger = PointerId::finger(1);
                for (phase, at) in [(PointerPhase::Down, free), (PointerPhase::Move, lifted)] {
                    point(ui, finger, None, phase, at);
                }
                assert_capture_kept(module, "retained", &ui.app().published, [boundary, up, pan]);
                (dial, free, first, second)
            });

            let document = compiled(&resolver);
            let mut host = Immediate::mount(aligned(), &document, builtin::skin(), WINDOW);
            let lifted = pt(free.x, free.y - 40.0);
            host.press_at(dial);
            host.hover_at(first);
            host.press_at(free);
            let boundary = host.app().published.len();
            host.hover_at(second);
            host.release_at(second);
            let up = host.app().published.len();
            host.press_at(free);
            host.hover_at(lifted);
            host.release_at(lifted);
            let pan = host.app().published.len();
            host.finger_at(1, PointerPhase::Down, free);
            host.finger_at(1, PointerPhase::Move, lifted);
            assert_capture_kept(
                module,
                "immediate",
                &host.app().published,
                [boundary, up, pan],
            );
        }
    }
}
