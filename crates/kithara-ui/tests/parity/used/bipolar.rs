use std::cell::Cell;

use iced::mouse::{
    Button::Right,
    Event::{ButtonPressed, ButtonReleased},
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    interact::{Input, MOUSE, PointerButton, PointerId, PointerInput, PointerPhase, ScrollAxis},
    registry::{
        EndpointCategory::{Command, Model, Parameter},
        EndpointDesc, MapEndpoints, ValueKind,
    },
    render::{ReadValue, Reads, ScrollPhase, ScrollSnap, Skin, SnapMode, UiEvent, WriteValue},
};

use super::{
    dial::{
        Act, CLICK, DIAL, Desk, END, ENTER, HOME, LEFT, MODULES, SPACE, UP, WIDE, adaptive,
        documents, published, write,
    },
    modal::{Page, Step, WINDOW, both, centre, compiled, laid, page, with_retained},
    press::trigger,
    rack::{app, assert_both, pt},
};
use crate::immediate::Immediate;

/// What each host writes for one signed dial, in each module.
fn assert_wrote(fields: &str, start: f64, acts: &[Act], expected: &[Option<f64>]) {
    for module in MODULES {
        let resolver = documents(
            module,
            &format!(
                r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 30.0, children: [
                    BipolarKnob(id: "dial", read: Model(id: "fixture.dial"),
                        write: Parameter(id: "fixture.dial"), {fields}),
                ])"#
            ),
        );
        for (host, events) in published(&resolver, Desk::at(start), DIAL, acts) {
            let same = events.len() == expected.len()
                && events
                    .iter()
                    .zip(expected)
                    .all(|(event, expected)| match (event, expected) {
                        (
                            UiEvent::Write {
                                key,
                                value: WriteValue::Scalar(value),
                            },
                            Some(expected),
                        ) => {
                            key == "fixture.dial"
                                && (*expected == 0.0 || (value - expected).abs() < 1.0e-5)
                                && (*expected != 0.0 || *value == 0.0)
                        }
                        (event, None) => *event == trigger("fixture.show1"),
                        _ => false,
                    });
            assert!(same, "{host}: {events:?} instead of {expected:?}");
        }
    }
}

const PRESS: &str = r#"press: Command(id: "fixture.show1")"#;

/// 280 points carry the dial from one end to the other.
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

/// A disabled dial, and a dial whose owner reports no position on the travel.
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

/// The dial that takes the place of a focused one waits for its own press.
#[kithara::test]
fn a_dial_of_another_endpoint_does_not_inherit_the_keys() {
    const DIAL_NODE: &str = r#"BipolarKnob(id: "dial", read: Model(id: "fixture.dial"),
        write: Parameter(id: "fixture.dial"))"#;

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

/// One press holds the dial until its button lifts or the window loses the
/// focus. A reset ends the turn too, and its value stays. The primary and the
/// secondary button give the dial the keys.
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

#[kithara::test]
fn a_held_middle_button_leaves_the_finger_free() {
    assert_wrote(
        PRESS,
        0.5,
        &[Act::MiddleDown, Act::Touch, Act::MiddleUp],
        &[None],
    );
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

/// A finger that the system takes away gives the position back, and the window
/// around the dial stands where it stood.
#[kithara::test]
fn a_cancelled_finger_restores_the_dial_inside_a_scroll() {
    let write = |value| UiEvent::Write {
        key: "fixture.dial".to_owned(),
        value: WriteValue::Scalar(value),
    };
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
                write(0.25),
                write(0.5),
                trigger("fixture.row0"),
            ],
            module,
        );
    }
}

#[kithara::test]
fn a_scroll_keeps_its_press_when_the_other_button_lifts() {
    let aligned = || Page {
        snap: Some(
            ScrollSnap::builder()
                .axis(ScrollAxis::Vertical)
                .snap(SnapMode::Page)
                .keys(vec![7, 9])
                .build(),
        ),
        ..Page::default()
    };
    let expected = [trigger("fixture.pick"), trigger("fixture.pick")];
    for module in MODULES {
        let resolver = page(module, LIST, false);
        let (dial, surface, finger, retained) = with_retained(&resolver, aligned(), |ui| {
            let dial = centre(laid(ui, DIAL));
            let tail = laid(ui, "demo/tail");
            let surface = pt(dial.x, tail.y + 4.0);
            let finger = pt(dial.x + 10.0, dial.y);
            let primary = Some(PointerButton::Primary);
            let secondary = Some(PointerButton::Secondary);
            for (id, button, phase, at) in [
                (MOUSE, None, PointerPhase::Move, dial),
                (MOUSE, primary, PointerPhase::Down, dial),
                (MOUSE, secondary, PointerPhase::Down, dial),
                (MOUSE, primary, PointerPhase::Up, dial),
                (MOUSE, None, PointerPhase::Move, surface),
                (MOUSE, primary, PointerPhase::Down, surface),
                (MOUSE, secondary, PointerPhase::Up, surface),
                (MOUSE, primary, PointerPhase::Up, surface),
                (PointerId::finger(1), None, PointerPhase::Down, finger),
            ] {
                ui.input(Input::Pointer(PointerInput::new(
                    id,
                    button,
                    phase,
                    Some(at),
                    1,
                )));
            }
            (dial, surface, finger, ui.app().published.clone())
        });
        let document = compiled(&resolver);
        let mut host = Immediate::mount(aligned(), &document, builtin::skin(), WINDOW);
        host.press_at(dial);
        host.play(dial.into(), &iced::Event::Mouse(ButtonPressed(Right)));
        host.release_at(dial);
        host.press_at(surface);
        let secondary_taken = host.play(surface.into(), &iced::Event::Mouse(ButtonReleased(Right)));
        let primary_taken = host.release_at(surface);
        host.finger_at(1, PointerPhase::Down, finger);
        assert_eq!(retained, expected, "{module} retained");
        assert_eq!(host.app().published, expected, "{module} immediate");
        assert!(!secondary_taken, "{module} secondary release");
        assert!(primary_taken, "{module} primary release");
    }
}

struct RebindingPage {
    page: Page,
    initial: ScrollSnap,
    replacement: ScrollSnap,
    rebound: Cell<bool>,
}

impl RebindingPage {
    fn new() -> Self {
        let snap = |keys| {
            ScrollSnap::builder()
                .axis(ScrollAxis::Vertical)
                .snap(SnapMode::Page)
                .keys(keys)
                .build()
        };
        Self {
            page: Page::default(),
            initial: snap(vec![7, 9]),
            replacement: snap(vec![7, 11]),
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
    fn document(&self) -> &str {
        self.page.document()
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        self.page.skin()
    }

    fn update(&mut self, event: UiEvent) {
        self.page.update(event);
    }
}

fn list_endpoints() -> MapEndpoints {
    let mut endpoints = MapEndpoints::default();
    for category in [Model, Parameter] {
        endpoints.insert(
            category,
            "fixture.dial",
            EndpointDesc::new(ValueKind::Scalar),
        );
    }
    for key in ["fixture.pick", "fixture.row0"] {
        endpoints.insert(Command, key, EndpointDesc::new(ValueKind::Trigger));
    }
    endpoints
}

#[kithara::test]
fn a_rebound_scroll_leaves_the_other_button_free_to_lift() {
    let expected = [trigger("fixture.pick"), trigger("fixture.pick")];
    let endpoints = list_endpoints();
    for module in MODULES {
        let resolver = page(module, LIST, false);
        let mut ui = Ui::new(
            RebindingPage::new(),
            Config::builder()
                .endpoints(&endpoints)
                .resolver(&resolver)
                .text(builtin::text_doc())
                .build(),
            WINDOW,
            1.0,
        )
        .unwrap_or_else(|error| panic!("the list must mount: {error}"));
        let dial = centre(
            ui.rect_of(DIAL)
                .unwrap_or_else(|| panic!("the dial must be laid out")),
        );
        let tail = ui
            .rect_of("demo/tail")
            .unwrap_or_else(|| panic!("the tail must be laid out"));
        let surface = pt(dial.x, tail.y + 4.0);
        let finger = pt(dial.x + 10.0, dial.y);
        let primary = Some(PointerButton::Primary);
        let secondary = Some(PointerButton::Secondary);
        for (button, phase, at) in [
            (None, PointerPhase::Move, dial),
            (primary, PointerPhase::Down, dial),
            (secondary, PointerPhase::Down, dial),
            (primary, PointerPhase::Up, dial),
            (None, PointerPhase::Move, surface),
            (primary, PointerPhase::Down, surface),
        ] {
            ui.input(Input::Pointer(PointerInput::new(
                MOUSE,
                button,
                phase,
                Some(at),
                1,
            )));
        }
        ui.app().rebound.set(true);
        ui.frame(Duration::ZERO);
        for (id, button, phase, at) in [
            (MOUSE, secondary, PointerPhase::Up, surface),
            (MOUSE, primary, PointerPhase::Up, surface),
            (PointerId::finger(1), None, PointerPhase::Down, finger),
        ] {
            ui.input(Input::Pointer(PointerInput::new(
                id,
                button,
                phase,
                Some(at),
                1,
            )));
        }

        let document = compiled(&resolver);
        let mut host = Immediate::mount(RebindingPage::new(), &document, builtin::skin(), WINDOW);
        host.press_at(dial);
        host.play(dial.into(), &iced::Event::Mouse(ButtonPressed(Right)));
        host.release_at(dial);
        host.press_at(surface);
        host.app().rebound.set(true);
        let secondary_taken = host.play(surface.into(), &iced::Event::Mouse(ButtonReleased(Right)));
        let primary_taken = host.release_at(surface);
        host.finger_at(1, PointerPhase::Down, finger);

        assert_eq!(ui.app().page.published, expected, "{module} retained");
        assert_eq!(host.app().page.published, expected, "{module} immediate");
        assert!(!secondary_taken, "{module} secondary release");
        assert!(primary_taken, "{module} primary release");
    }
}

#[kithara::test]
fn a_held_secondary_button_keeps_a_finger_off_the_dial_inside_a_scroll() {
    let aligned = || Page {
        snap: Some(
            ScrollSnap::builder()
                .axis(ScrollAxis::Vertical)
                .snap(SnapMode::Page)
                .keys(vec![7, 9])
                .build(),
        ),
        ..Page::default()
    };
    let expected = [trigger("fixture.pick")];
    for module in MODULES {
        let resolver = page(module, LIST, false);
        let (dial, finger, retained) = with_retained(&resolver, aligned(), |ui| {
            let dial = centre(laid(ui, DIAL));
            let finger = pt(dial.x + 10.0, dial.y);
            let primary = Some(PointerButton::Primary);
            let secondary = Some(PointerButton::Secondary);
            for (id, button, phase, at) in [
                (MOUSE, None, PointerPhase::Move, dial),
                (MOUSE, primary, PointerPhase::Down, dial),
                (MOUSE, secondary, PointerPhase::Down, dial),
                (MOUSE, primary, PointerPhase::Up, dial),
                (PointerId::finger(1), None, PointerPhase::Down, finger),
            ] {
                ui.input(Input::Pointer(PointerInput::new(
                    id,
                    button,
                    phase,
                    Some(at),
                    1,
                )));
            }
            (dial, finger, ui.app().published.clone())
        });

        let document = compiled(&resolver);
        let mut host = Immediate::mount(aligned(), &document, builtin::skin(), WINDOW);
        host.press_at(dial);
        host.play(dial.into(), &iced::Event::Mouse(ButtonPressed(Right)));
        host.release_at(dial);
        host.finger_at(1, PointerPhase::Down, finger);

        assert_eq!(retained, expected, "{module} retained");
        assert_eq!(host.app().published, expected, "{module} immediate");
    }
}

fn routing_page(slot: Option<&str>) -> Page {
    let mut snap = ScrollSnap::builder()
        .axis(ScrollAxis::Vertical)
        .snap(SnapMode::Page)
        .keys(vec![7, 9])
        .build();
    if let Some(path) = slot {
        snap.slots.insert(path.to_owned(), 7);
    }
    Page {
        snap: Some(snap),
        ..Page::default()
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
            let [
                UiEvent::Scroll {
                    path,
                    phase: ScrollPhase::Tap { key: 7 },
                    ..
                },
                picked,
            ] = events.as_slice()
            else {
                panic!("{module}: {events:?}");
            };
            assert_eq!(path, "demo/list");
            assert_eq!(*picked, trigger("fixture.pick"), "{module}");
        }
    }
}

const OVERLAP: &str = r#"Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)),
    child: Stage(id: "stage", size: Some((w: Fill, h: Fixed(240.0))), children: [
        Chip(id: "rear", label: "REAR", size: (w: Fixed(200.0), h: Fixed(200.0)),
            read: Model(id: "fixture.open"), write: Command(id: "fixture.row0")),
        BipolarKnob(id: "dial", read: Model(id: "fixture.dial"),
            write: Parameter(id: "fixture.dial"), press: Command(id: "fixture.pick")),
    ]))"#;

#[kithara::test]
fn a_covered_slot_cannot_admit_a_finger_to_the_front_dial() {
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
                ui.input(Input::Pointer(PointerInput::new(
                    id,
                    button,
                    phase,
                    Some(at),
                    1,
                )));
            }
            assert!(ui.app().published.is_empty(), "{module}");
            let next = PointerId::finger(2);
            for (id, button, phase, at) in [
                (MOUSE, secondary, PointerPhase::Up, dial),
                (next, None, PointerPhase::Down, dial),
                (next, None, PointerPhase::Up, dial),
            ] {
                ui.input(Input::Pointer(PointerInput::new(
                    id,
                    button,
                    phase,
                    Some(at),
                    1,
                )));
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
    let others: Vec<_> = events
        .iter()
        .filter(|event| !matches!(event, UiEvent::Scroll { .. }))
        .cloned()
        .collect();
    assert_eq!(
        others.len(),
        2,
        "{module} mouse_first={mouse_first}: {events:?}"
    );
    assert_eq!(
        others[0],
        trigger("fixture.pick"),
        "{module} mouse_first={mouse_first}"
    );
    assert!(
        matches!(&others[1], UiEvent::Write { key, .. } if key == "fixture.dial"),
        "{module} mouse_first={mouse_first}: {events:?}"
    );
    let releases: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            UiEvent::Scroll {
                path,
                phase: ScrollPhase::Release { changed: true },
                position,
            } => Some((path.as_str(), position.key)),
            _ => None,
        })
        .collect();
    assert_eq!(
        releases,
        [("demo/b", 9)],
        "{module} mouse_first={mouse_first}: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, UiEvent::Scroll { path, .. } if path == "demo/a")),
        "{module} mouse_first={mouse_first}: {events:?}"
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
                    ui.input(Input::Pointer(PointerInput::new(
                        id,
                        button,
                        phase,
                        Some(at),
                        1,
                    )));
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
    boundary: usize,
    during: &[UiEvent],
    same: &[UiEvent],
    fresh: &[UiEvent],
) {
    let writes = |events: &[UiEvent]| {
        events
            .iter()
            .filter_map(|event| match event {
                UiEvent::Write {
                    key,
                    value: WriteValue::Scalar(value),
                } if key == "fixture.dial" => Some(*value),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let before = writes(&during[..boundary]);
    let after = writes(&during[boundary..]);
    assert!(
        !during
            .iter()
            .any(|event| matches!(event, UiEvent::Scroll { .. })),
        "{module} {name} moved the window under a captured pointer: {during:?}"
    );
    assert!(
        !before.is_empty(),
        "{module} {name} lost the drag before the repeated press: {during:?}"
    );
    assert!(
        !after.is_empty(),
        "{module} {name} lost the drag after the repeated press: {during:?}"
    );
    assert_ne!(
        before.last(),
        after.last(),
        "{module} {name} repeated the same value after the repeated press: {during:?}"
    );
    assert!(
        same[during.len()..]
            .iter()
            .any(|event| matches!(event, UiEvent::Scroll { .. })),
        "{module} {name} kept the capture after the release: {same:?}"
    );
    assert!(
        fresh[same.len()..]
            .iter()
            .any(|event| matches!(event, UiEvent::Scroll { .. })),
        "{module} {name} refused a fresh finger: {fresh:?}"
    );
}

#[kithara::test]
fn a_pointer_that_drags_a_dial_cannot_start_a_scroll_over_free_content() {
    for module in MODULES {
        for (source, window) in [(LIST, "demo/list"), (COLUMNS, "demo/b")] {
            let resolver = page(module, source, false);
            let aligned = || routing_page(None);
            let (dial, free, first, second, boundary, during, same, fresh) =
                with_retained(&resolver, aligned(), |ui| {
                    let dial = centre(laid(ui, DIAL));
                    let area = laid(ui, window);
                    let free = pt(area.x + area.w * 0.5, area.y + area.h - 8.0);
                    let first = pt(dial.x, dial.y + 35.0);
                    let second = pt(dial.x, dial.y + 20.0);
                    let lifted = pt(free.x, free.y - 40.0);
                    let primary = Some(PointerButton::Primary);
                    for (button, phase, at) in [
                        (primary, PointerPhase::Down, dial),
                        (None, PointerPhase::Move, first),
                        (primary, PointerPhase::Down, free),
                    ] {
                        ui.input(Input::Pointer(PointerInput::new(
                            MOUSE,
                            button,
                            phase,
                            Some(at),
                            1,
                        )));
                    }
                    let boundary = ui.app().published.len();
                    for (button, phase, at) in [
                        (None, PointerPhase::Move, second),
                        (primary, PointerPhase::Up, second),
                    ] {
                        ui.input(Input::Pointer(PointerInput::new(
                            MOUSE,
                            button,
                            phase,
                            Some(at),
                            1,
                        )));
                    }
                    let during = ui.app().published.clone();
                    for (button, phase, at) in [
                        (primary, PointerPhase::Down, free),
                        (None, PointerPhase::Move, lifted),
                        (primary, PointerPhase::Up, lifted),
                    ] {
                        ui.input(Input::Pointer(PointerInput::new(
                            MOUSE,
                            button,
                            phase,
                            Some(at),
                            1,
                        )));
                    }
                    let same = ui.app().published.clone();
                    let finger = PointerId::finger(1);
                    for (phase, at) in [(PointerPhase::Down, free), (PointerPhase::Move, lifted)] {
                        ui.input(Input::Pointer(PointerInput::new(
                            finger,
                            None,
                            phase,
                            Some(at),
                            1,
                        )));
                    }
                    (
                        dial,
                        free,
                        first,
                        second,
                        boundary,
                        during,
                        same,
                        ui.app().published.clone(),
                    )
                });
            assert_capture_kept(module, "retained", boundary, &during, &same, &fresh);

            let document = compiled(&resolver);
            let mut host = Immediate::mount(aligned(), &document, builtin::skin(), WINDOW);
            let lifted = pt(free.x, free.y - 40.0);
            host.press_at(dial);
            host.hover_at(first);
            host.press_at(free);
            let boundary = host.app().published.len();
            host.hover_at(second);
            host.release_at(second);
            let during = host.app().published.clone();
            host.press_at(free);
            host.hover_at(lifted);
            host.release_at(lifted);
            let same = host.app().published.clone();
            host.finger_at(1, PointerPhase::Down, free);
            host.finger_at(1, PointerPhase::Move, lifted);
            let fresh = host.app().published.clone();
            assert_capture_kept(module, "immediate", boundary, &during, &same, &fresh);
        }
    }
}
