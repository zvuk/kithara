use std::cell::Cell;

use iced::keyboard::{
    Modifiers as IcedModifiers,
    key::{Code, Named},
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, RunError, Ui},
    backends::paint_color,
    builtin,
    compile::compile,
    draw::{Pt, Rect},
    error::UiDocError,
    interact::{Input, Key, MOUSE, Modifiers, PointerInput, PointerPhase},
    registry::{
        EndpointCategory::{Command, Model, Parameter},
        EndpointDesc, MapEndpoints, ValueKind,
    },
    render::{ReadValue, Reads, Skin, UiEvent, WriteValue},
    skin::ColorRole,
    source::{MemResolver, UiConfig},
    view,
};

use super::press::trigger;
use crate::immediate::Immediate;

const WINDOW: (u32, u32) = (120, 200);
const DIAL: &str = "demo/dial";
const TAB: &str = "demo/tab";
/// A module whose controls own their input, and one with an engine above them.
pub(super) const MODULES: [&str; 2] = ["page", "app-bar"];
const RANGE: f64 = 140.0;
const BESIDE: f32 = 34.0;

const UP: Act = Act::Key(Key::ArrowUp, Named::ArrowUp, Code::ArrowUp);
const LEFT: Act = Act::Key(Key::ArrowLeft, Named::ArrowLeft, Code::ArrowLeft);
const RIGHT: Act = Act::Key(Key::ArrowRight, Named::ArrowRight, Code::ArrowRight);
const HOME: Act = Act::Key(Key::Home, Named::Home, Code::Home);
const END: Act = Act::Key(Key::End, Named::End, Code::End);
pub(super) const ENTER: Act = Act::Key(Key::Enter, Named::Enter, Code::Enter);
pub(super) const SPACE: Act = Act::Key(Key::Space, Named::Space, Code::Space);

/// One thing the hand does. Points are offsets from the middle of the control.
#[derive(Clone, Copy)]
pub(super) enum Act {
    Blur,
    HoldEnter,
    Press,
    Travel(f32, f32),
    Resize((u32, u32)),
    Release,
    Wheel,
    Shift(bool),
    Key(Key<'static>, Named, Code),
    /// The application turns the dial inert while no hand moves.
    Disable,
}

pub(super) const CLICK: [Act; 2] = [Act::Press, Act::Release];

/// An application that keeps the value its dial writes and resets it itself.
/// It also keeps which of its tabs is in front.
pub(super) struct Desk {
    value: f64,
    /// What it reports after a write instead of the value it was given.
    answer: Option<f64>,
    disabled: Cell<bool>,
    front: usize,
    pub(super) published: Vec<UiEvent>,
}

impl Desk {
    const RESET: f64 = 0.975;

    pub(super) fn at(value: f64) -> Self {
        Self {
            value,
            answer: None,
            disabled: Cell::new(false),
            front: 0,
            published: Vec::new(),
        }
    }
}

impl Reads for Desk {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "fixture.dial" => Some(ReadValue::Scalar(self.value)),
            "fixture.disabled" => Some(ReadValue::Bool(self.disabled.get())),
            "fixture.locked" => Some(ReadValue::Bool(self.value > 0.65)),
            "fixture.front0" => Some(ReadValue::Bool(self.front == 0)),
            "fixture.front1" => Some(ReadValue::Bool(self.front == 1)),
            "fixture.front2" => Some(ReadValue::Bool(self.front == 2)),
            "fixture.title" => Some(ReadValue::Text(match self.value {
                value if value > 0.65 => "",
                value if value > 0.5 => "above",
                _ => "at rest",
            })),
            _ => None,
        }
    }
}

impl App for Desk {
    fn document(&self) -> &str {
        "desk.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        builtin::skin()
    }

    fn update(&mut self, event: UiEvent) {
        if let UiEvent::Write { key, value } = &event {
            match (key.as_str(), value) {
                ("fixture.dial", WriteValue::Scalar(value)) => {
                    self.value = self.answer.unwrap_or(*value);
                }
                ("fixture.reset", WriteValue::Trigger) => self.value = Self::RESET,
                ("fixture.show0", WriteValue::Trigger) => self.front = 0,
                ("fixture.show1", WriteValue::Trigger) => self.front = 1,
                ("fixture.show2", WriteValue::Trigger) => self.front = 2,
                _ => {}
            }
        }
        self.published.push(event);
    }
}

fn endpoints() -> MapEndpoints {
    let mut endpoints = MapEndpoints::default();
    for (category, id, kind) in [
        (Model, "fixture.range", ValueKind::Range),
        (Model, "fixture.dial", ValueKind::Scalar),
        (Parameter, "fixture.dial", ValueKind::Scalar),
        (Command, "fixture.reset", ValueKind::Trigger),
        (Model, "fixture.disabled", ValueKind::Bool),
        (Model, "fixture.locked", ValueKind::Bool),
        (Model, "fixture.title", ValueKind::Text),
        (Model, "fixture.front0", ValueKind::Bool),
        (Model, "fixture.front1", ValueKind::Bool),
        (Model, "fixture.front2", ValueKind::Bool),
        (Command, "fixture.show0", ValueKind::Trigger),
        (Command, "fixture.show1", ValueKind::Trigger),
        (Command, "fixture.show2", ValueKind::Trigger),
    ] {
        endpoints.insert(category, id, EndpointDesc::new(kind));
    }
    endpoints
}

fn dial(module: &str, fields: &str) -> MemResolver {
    documents(
        module,
        &format!(
            r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 40.0, children: [
                Knob(id: "dial", read: Model(id: "fixture.dial"),
                    write: Parameter(id: "fixture.dial"), {fields}),
            ])"#
        ),
    )
}

/// Two dials of one value, [`BESIDE`] apart. The fields belong to the first.
fn pair(module: &str, fields: &str) -> MemResolver {
    documents(
        module,
        &format!(
            r#"Row(size: (w: Fill, h: Fill), gap: 8.0, pad: 10.0, children: [
                Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"),
                    write: Parameter(id: "fixture.dial"), {fields}),
                Knob(id: "beside", style: Small, read: Model(id: "fixture.dial"),
                    write: Parameter(id: "fixture.dial")),
            ])"#
        ),
    )
}

pub(super) fn documents(module: &str, root: &str) -> MemResolver {
    with_chrome(module, root, "Plain")
}

fn with_chrome(module: &str, root: &str, chrome: &str) -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "desk.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "desk",
            root: Module(instance: "demo", source: "desk.kmodule.ron", size: (w: Fill, h: Fill)))"#,
    );
    resolver.insert(
        "desk.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1, id: "{module}", chrome: {chrome},
                root: {root})"#
        ),
    );
    resolver
}

fn from(middle: Pt, across: f32, up: f32) -> Pt {
    Pt {
        x: middle.x + across,
        y: middle.y - up,
    }
}

fn middle(rect: Rect) -> Pt {
    Pt {
        x: rect.x + rect.w / 2.0,
        y: rect.y + rect.h / 2.0,
    }
}

pub(super) fn retained<R>(
    resolver: &MemResolver,
    desk: Desk,
    path: &str,
    acts: &[Act],
    check: impl FnOnce(&mut Ui<'_, Desk>, Pt) -> R,
) -> R {
    let endpoints = endpoints();
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(desk, config, WINDOW, 1.0)
        .unwrap_or_else(|error| panic!("the retained host must mount the desk: {error}"));
    let aim = middle(
        ui.rect_of(path)
            .unwrap_or_else(|| panic!("{path} must be laid out")),
    );
    let mut at = aim;
    play(&mut ui, &mut at, Act::Travel(0.0, 0.0));
    for act in acts {
        play(&mut ui, &mut at, *act);
    }
    check(&mut ui, aim)
}

/// Does one act on the retained host.
fn play(ui: &mut Ui<'_, Desk>, at: &mut Pt, act: Act) {
    let point = |phase, at| Input::Pointer(PointerInput::new(MOUSE, None, phase, Some(at), 1));
    match act {
        Act::Blur => ui.blur(),
        Act::HoldEnter => drop(ui.input(Input::KeyPressed {
            key: Key::Enter,
            modifiers: Modifiers::default(),
            text: None,
        })),
        Act::Resize(size) => ui.resize(size, 1.0),
        Act::Press => drop(ui.input(point(PointerPhase::Down, *at))),
        Act::Travel(across, up) => {
            *at = from(*at, across, up);
            ui.input(point(PointerPhase::Move, *at));
        }
        Act::Release => drop(ui.input(point(PointerPhase::Up, *at))),
        Act::Wheel => drop(ui.input(Input::Wheel(kithara_ui::interact::Scroll::lines(-1.0)))),
        Act::Shift(held) => drop(ui.input(Input::ModifiersChanged(Modifiers::new(
            false, false, false, held,
        )))),
        Act::Key(key, ..) => {
            let modifiers = Modifiers::default();
            ui.input(Input::KeyPressed {
                key,
                modifiers,
                text: None,
            });
            ui.input(Input::KeyReleased { key, modifiers });
        }
        Act::Disable => {
            ui.app().disabled.set(true);
            ui.frame(Duration::ZERO);
        }
    }
}

pub(super) fn immediate<R>(
    resolver: &MemResolver,
    desk: Desk,
    aim: Pt,
    acts: &[Act],
    check: impl FnOnce(&mut Immediate<'_, Desk>) -> R,
) -> R {
    let ui = compile(
        "desk.klayout.ron",
        resolver,
        &endpoints(),
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .unwrap_or_else(|error| panic!("the desk must compile: {error}"));
    let mut host = Immediate::mount(desk, &ui, builtin::skin(), WINDOW);
    let mut at = aim;
    host.hover_at(at);
    for act in acts {
        match *act {
            Act::Blur => host.window_at(at, iced::window::Event::Unfocused),
            Act::HoldEnter => {
                host.key_down_at(at, iced::keyboard::Key::Named(Named::Enter), Code::Enter)
            }
            Act::Resize(size) => {
                host.resize(size);
                false
            }
            Act::Press => host.press_at(at),
            Act::Travel(across, up) => {
                at = from(at, across, up);
                host.hover_at(at)
            }
            Act::Release => host.release_at(at),
            Act::Wheel => host.wheel_at(at, -1.0),
            Act::Shift(held) => host.modifiers_at(
                at,
                if held {
                    IcedModifiers::SHIFT
                } else {
                    IcedModifiers::empty()
                },
            ),
            Act::Key(_, named, code) => host.key_at(at, iced::keyboard::Key::Named(named), code),
            Act::Disable => host.app().disabled.replace(true),
        };
    }
    check(&mut host)
}

/// What the dial writes to the application on each host, in each module.
fn written(fields: &str, desk: impl Fn() -> Desk, acts: &[Act]) -> Vec<(String, Vec<UiEvent>)> {
    MODULES
        .into_iter()
        .flat_map(|module| published(module, &dial(module, fields), &desk, DIAL, acts))
        .collect()
}

/// What the application hears from one control on each host.
pub(super) fn published(
    module: &str,
    resolver: &MemResolver,
    desk: impl Fn() -> Desk,
    path: &str,
    acts: &[Act],
) -> [(String, Vec<UiEvent>); 2] {
    let (kept, aim) = retained(resolver, desk(), path, acts, |ui, aim| {
        (ui.app().published.clone(), aim)
    });
    let rebuilt = immediate(resolver, desk(), aim, acts, |host| {
        host.app().published.clone()
    });
    [
        (format!("retained {module}"), kept),
        (format!("immediate {module}"), rebuilt),
    ]
}

/// The boxes in which each host draws a focus ring after these acts.
pub(super) fn rings(resolver: &MemResolver, path: &str, acts: &[Act]) -> [usize; 2] {
    let ink = builtin::skin().palette[ColorRole::AccentStrong];
    let (kept, control) = retained(resolver, Desk::at(0.5), path, acts, |ui, _| {
        (
            kept_rings(ui),
            ui.rect_of(path).expect("the control stands"),
        )
    });
    let rebuilt = immediate(resolver, Desk::at(0.5), middle(control), acts, |host| {
        host.quads()
            .into_iter()
            .filter(|(_, quad, _)| quad.border.color == ink.into())
            .inspect(|(_, quad, _)| {
                assert_eq!(quad.border.width, 1.0);
                assert_eq!(
                    quad.bounds,
                    iced::Rectangle {
                        x: control.x - 2.0,
                        y: control.y - 2.0,
                        width: control.w + 4.0,
                        height: control.h + 4.0,
                    }
                );
            })
            .count()
    });
    [kept, rebuilt]
}

/// The focus rings in the picture that the retained host draws now.
fn kept_rings(ui: &mut Ui<'_, Desk>) -> usize {
    let ink = builtin::skin().palette[ColorRole::AccentStrong];
    let word = paint_color(ink).premultiply().to_rgba8().to_u32();
    let sides = ui
        .scene()
        .unwrap_or_else(|error| panic!("the retained host must draw: {error}"))
        .encoding()
        .draw_data
        .iter()
        .filter(|drawn| **drawn == word)
        .count();
    sides / 4
}

fn assert_values(fields: &str, desk: impl Fn() -> Desk, acts: &[Act], expected: &[f64]) {
    for (host, events) in written(fields, desk, acts) {
        assert_wrote(&host, &events, expected);
    }
}

fn assert_wrote(host: &str, events: &[UiEvent], expected: &[f64]) {
    let values: Vec<f64> = events
        .iter()
        .map(|event| match event {
            UiEvent::Write {
                key,
                value: WriteValue::Scalar(value),
            } if key == "fixture.dial" => *value,
            other => panic!("{host}: a dial must write its value, not {other:?}"),
        })
        .collect();
    assert!(
        values.len() == expected.len()
            && values
                .iter()
                .zip(expected)
                .all(|(value, expected)| (value - expected).abs() < 1.0e-5),
        "{host}: wrote {values:?} instead of {expected:?}"
    );
}

#[kithara::test]
fn shift_slows_the_drag_from_where_the_value_stands() {
    let step = 14.0;
    let coarse = f64::from(step) / RANGE;
    let fine = coarse / 4.0;
    assert_values(
        "",
        || Desk::at(0.5),
        &[
            Act::Press,
            Act::Travel(0.0, step),
            Act::Shift(true),
            Act::Travel(0.0, step),
            Act::Shift(false),
            Act::Travel(0.0, step),
            Act::Release,
        ],
        &[0.5 + coarse, 0.5 + coarse + fine, 0.5 + coarse * 2.0 + fine],
    );
    assert_values(
        "",
        || Desk::at(0.5),
        &[Act::Shift(true), Act::Press, Act::Travel(0.0, step)],
        &[0.5 + fine],
    );
    let away = [Act::Travel(40.0, 60.0), Act::Press, Act::Release];
    let back = [Act::Travel(-32.0, -60.0), Act::Press];
    assert_values(
        "",
        || Desk::at(0.5),
        &[
            &[Act::Shift(true)][..],
            &CLICK,
            &away,
            &[Act::Shift(false)],
            &back,
            &[Act::Travel(0.0, step)],
        ]
        .concat(),
        &[0.5 + coarse],
    );
}

#[kithara::test]
#[case::refused(0.2)]
#[case::replaced(0.7)]
fn the_next_drag_starts_from_what_the_owner_reports(#[case] answer: f64) {
    assert_values(
        "",
        || Desk {
            answer: Some(answer),
            ..Desk::at(0.2)
        },
        &[
            Act::Press,
            Act::Travel(0.0, 14.0),
            Act::Release,
            Act::Travel(8.0, -14.0),
            Act::Press,
            Act::Travel(0.0, 14.0),
            Act::Release,
        ],
        &[0.3, answer + 0.1],
    );
}

#[kithara::test]
#[case::shown(
    r#"Optional(id: "shut", hidden: Model(id: "fixture.front0"), child: Knob(id: "dial",
        style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")))"#
)]
#[case::in_a_popover(
    r#"Popover(id: "menu", open: Model(id: "fixture.front1"), align: Start,
        anchor: Spacer(id: "anchor", size: Some((w: Fixed(20.0), h: Fixed(20.0)))),
        content: Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"),
            write: Parameter(id: "fixture.dial")))"#
)]
fn a_dial_learns_the_shift_that_was_down_before_it_answered(#[case] dial: &str) {
    for module in MODULES {
        let resolver = documents(
            module,
            &format!(
                r#"Row(size: (w: Fill, h: Fill), gap: 8.0, pad: 10.0, children: [
                    TabLarge(id: "tab", side: Left, label: "MASTER",
                        read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1")),
                    {dial},
                ])"#
            ),
        );
        let acts = shift_before(&resolver, DIAL);
        for (host, events) in published(module, &resolver, || Desk::at(0.2), TAB, &acts) {
            assert_wrote(&host, &events[1..], &[0.225]);
        }
    }
}

/// The retained host builds a new root for a page.
#[kithara::test]
fn a_dial_of_another_page_learns_the_shift_that_was_down_before_it_stood() {
    for module in MODULES {
        let mut resolver = documents(
            module,
            r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 10.0, children: [
                TabLarge(id: "tab", side: Left, label: "MASTER",
                    read: Page(id: "/page", name: "back"), write: Page(id: "/page", name: "back")),
            ])"#,
        );
        resolver.insert(
            "desk.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "desk",
                root: Tabs(state: "/page", initial: "front", pages: {
                    "front": Module(instance: "demo", source: "desk.kmodule.ron", size: (w: Fill, h: Fill)),
                    "back": Module(instance: "back", source: "back.kmodule.ron", size: (w: Fill, h: Fill)),
                }))"#,
        );
        resolver.insert(
            "back.kmodule.ron",
            &format!(
                r#"(schema: "kithara.module", version: 1, id: "{module}", chrome: Plain,
                    root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 40.0, children: [
                        Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"),
                            write: Parameter(id: "fixture.dial")),
                    ]))"#
            ),
        );
        let acts = shift_before(&resolver, "back/dial");
        let events = retained(&resolver, Desk::at(0.2), TAB, &acts, |ui, _| {
            ui.app().published.clone()
        });
        assert_wrote(module, &events, &[0.225]);
    }
}

/// Shift goes down, the tab brings up the dial, the hand turns the dial.
fn shift_before(resolver: &MemResolver, dial: &str) -> Vec<Act> {
    let (across, up) = retained(resolver, Desk::at(0.2), TAB, &CLICK, |ui, tab| {
        let dial = middle(ui.rect_of(dial).expect("the tab brings up the dial"));
        (dial.x - tab.x, tab.y - dial.y)
    });
    let turn = [
        Act::Travel(across, up),
        Act::Press,
        Act::Travel(0.0, 14.0),
        Act::Release,
    ];
    [&[Act::Shift(true)][..], &CLICK, &turn].concat()
}

#[kithara::test]
fn a_pressed_dial_answers_the_keys_of_a_slider() {
    const DOWN: Act = Act::Key(Key::ArrowDown, Named::ArrowDown, Code::ArrowDown);

    let keys = [
        UP, RIGHT, DOWN, LEFT, HOME, DOWN, UP, END, UP, ENTER, UP, SPACE,
    ];
    assert_values(
        "",
        || Desk::at(0.6),
        &[&CLICK[..], &keys].concat(),
        &[0.62, 0.64, 0.62, 0.6, 0.0, 0.02, 1.0, 0.5, 0.52, 0.5],
    );
    assert_values("", || Desk::at(0.6), &keys, &[]);
}

#[kithara::test]
fn a_reset_command_leaves_the_value_to_its_owner() {
    let reset = r#"reset: Command(id: "fixture.reset")"#;
    for acts in [
        &[CLICK, CLICK].concat()[..],
        &[&CLICK[..], &[ENTER]].concat(),
        &[&CLICK[..], &[SPACE]].concat(),
    ] {
        for (host, events) in written(reset, || Desk::at(0.2), acts) {
            assert_eq!(
                events,
                [trigger("fixture.reset")],
                "{host}: a reset is one command and no value"
            );
        }
    }
}

#[kithara::test]
fn a_disabled_dial_writes_nothing() {
    let fields = r#"disabled: Model(id: "fixture.disabled"), reset: Command(id: "fixture.reset")"#;
    let acts = [
        &[Act::Wheel, Act::Press, Act::Travel(0.0, 14.0), Act::Release][..],
        &CLICK,
        &CLICK,
        &[UP, ENTER],
    ]
    .concat();
    let disabled = || Desk {
        disabled: Cell::new(true),
        ..Desk::at(0.5)
    };
    for (host, events) in written(fields, disabled, &acts) {
        assert_eq!(events, [], "{host}: a disabled dial must stay silent");
    }
    for (host, events) in written(fields, || Desk::at(0.5), &acts) {
        assert!(!events.is_empty(), "{host}: an enabled dial must answer");
    }
}

#[kithara::test]
fn a_dial_that_turns_inert_lets_go_of_the_hand_and_the_keys() {
    let step = Act::Travel(0.0, 14.0);
    let acts = [
        Act::Press,
        step,
        step,
        step,
        Act::Travel(BESIDE, -42.0),
        Act::Wheel,
        Act::Release,
        UP,
    ];
    for module in MODULES {
        let resolver = pair(module, r#"disabled: Model(id: "fixture.locked")"#);
        for (host, events) in published(module, &resolver, || Desk::at(0.5), DIAL, &acts) {
            assert_wrote(&host, &events, &[0.6, 0.7, 0.72]);
        }
    }
}

#[kithara::test]
fn a_ring_stands_while_the_keys_drive_the_dial() {
    for module in MODULES {
        let resolver = dial(module, r#"disabled: Model(id: "fixture.disabled")"#);
        for (acts, expected) in [
            (&CLICK[..], 0),
            (&[&CLICK[..], &[UP]].concat(), 1),
            (
                &[&CLICK[..], &[UP, Act::Travel(0.0, 9.0)], &CLICK].concat(),
                0,
            ),
            (&[&CLICK[..], &[UP, Act::Disable]].concat(), 0),
        ] {
            assert_eq!(rings(&resolver, DIAL, acts), [expected; 2], "in {module}");
        }
    }
}

#[kithara::test]
fn a_window_that_hides_a_part_of_the_dial_hides_its_ring() {
    let driven = [&CLICK[..], &[UP]].concat();
    for module in MODULES {
        for (window, expected) in [(60.0, 1), (45.0, 0)] {
            let resolver = documents(
                module,
                &format!(
                    r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
                        Scroll(id: "list", size: (w: Fill, h: Fixed({window:?})),
                            child: Column(gap: 0.0, pad: 10.0, children: [
                                Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(40.0)),
                                    read: Model(id: "fixture.dial"),
                                    write: Parameter(id: "fixture.dial")),
                            ])),
                    ])"#
                ),
            );
            assert_eq!(
                rings(&resolver, DIAL, &driven),
                [expected; 2],
                "in a window of {window} in {module}"
            );
        }
    }
}

/// The dial stands at its end, so the key and the press move the ring alone.
/// The retained host keeps the picture it drew, so the ring must change in it.
#[kithara::test]
fn a_ring_that_comes_or_goes_asks_for_a_repaint() {
    for module in MODULES {
        let resolver = dial(module, "");
        let aim = retained(&resolver, Desk::at(1.0), DIAL, &CLICK, |ui, aim| {
            assert_eq!(kept_rings(ui), 0, "a click alone in {module}");
            for (act, expected) in [(UP, 1), (Act::Press, 0)] {
                ui.complete_frame();
                assert!(!ui.needs_frame(), "a dial at rest in {module}");
                play(ui, &mut { aim }, act);
                assert!(ui.needs_frame(), "the retained host in {module}");
                assert_eq!(kept_rings(ui), expected, "in {module}");
            }
            assert_eq!(ui.app().published, []);
            aim
        });
        let frames = |acts: &[Act]| {
            immediate(&resolver, Desk::at(1.0), aim, acts, |host| {
                assert_eq!(host.app().published, []);
                host.frames()
            })
        };
        let [clicked, driven, pressed] = [
            &CLICK[..],
            &[&CLICK[..], &[UP]].concat(),
            &[&CLICK[..], &[UP, Act::Press]].concat(),
        ]
        .map(frames);
        assert!(clicked < driven, "the ring comes in {module}");
        assert!(driven < pressed, "the ring goes in {module}");
    }
}

#[kithara::test]
fn a_hint_reads_the_live_value() {
    let pill = builtin::skin().palette[builtin::skin().pop.background];
    let shown = |host: &mut Immediate<'_, Desk>| {
        host.quads()
            .iter()
            .filter(|(_, _, background)| *background == iced::Background::Color(pill.into()))
            .count()
    };
    for module in MODULES {
        let resolver = dial(module, r#"hint: Model(id: "fixture.title")"#);
        let turned = [Act::Press, Act::Travel(0.0, 14.0), Act::Release];
        let aim = retained(&resolver, Desk::at(0.5), DIAL, &[], |ui, aim| {
            let (text, _) = ui.hovered_hint().expect("a hovered dial shows its hint");
            assert_eq!(text, "at rest", "in {module}");
            aim
        });
        for (from, expected) in [(0.5, Some("above")), (0.6, None)] {
            retained(&resolver, Desk::at(from), DIAL, &turned, |ui, _| {
                assert_eq!(ui.hint_of(DIAL).as_deref(), expected, "in {module}");
            });
        }
        let bare = immediate(&dial(module, ""), Desk::at(0.5), aim, &[], shown);
        for (value, pills) in [(0.5, 1), (0.7, 0)] {
            let drawn = immediate(&resolver, Desk::at(value), aim, &[], shown);
            assert_eq!(drawn, bare + pills, "at {value} in {module}");
        }
    }
}

/// The title is empty above 0.65, so the first turn and the first press empty it.
#[kithara::test]
fn a_hint_that_empties_keeps_the_gesture_and_the_focus() {
    let title = r#"hint: Model(id: "fixture.title")"#;
    let step = Act::Travel(0.0, 7.0);
    assert_values(
        title,
        || Desk::at(0.62),
        &[Act::Press, step, step, Act::Release, UP],
        &[0.67, 0.72, 0.74],
    );
    let reset = trigger("fixture.reset");
    for module in MODULES {
        let button = documents(
            module,
            &format!(
                r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 10.0, children: [
                    Pressable(id: "button", press: Command(id: "fixture.reset"), {title},
                        button: (name: "Reset"),
                        child: Spacer(id: "dial", size: Some((w: Fixed(40.0), h: Fixed(18.0))))),
                ])"#
            ),
        );
        let acts = [Act::Press, Act::Release, ENTER];
        for (host, events) in published(module, &button, || Desk::at(0.2), DIAL, &acts) {
            assert_eq!(events, [reset.clone(), reset.clone()], "{host}");
        }
    }
}

#[kithara::test]
fn resize_revokes_keyboard_input_to_the_hidden_branch() {
    let resolver = documents(
        "app-bar",
        r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Shrink)),
            base: Knob(id: "dial", read: Model(id: "fixture.dial"),
                write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.reset")),
            steps: [(from: 180.0, node: Spacer(id: "wide", size: Some((w: Fill, h: Fixed(40.0)))))])"#,
    );
    let acts = [
        Act::Press,
        Act::Release,
        HOME,
        Act::Resize((240, 200)),
        END,
        ENTER,
    ];
    let aim = retained(&resolver, Desk::at(0.5), DIAL, &acts, |ui, aim| {
        assert_wrote("retained app-bar", &ui.app().published, &[0.0]);
        aim
    });
    immediate(&resolver, Desk::at(0.5), aim, &CLICK, |host| {
        assert!(host.key_at(aim, iced::keyboard::Key::Named(Named::Home), Code::Home));
        let count = host.app().published.len();
        host.resize((240, 200));
        for (key, code) in [(Named::End, Code::End), (Named::Enter, Code::Enter)] {
            assert!(!host.key_at(aim, iced::keyboard::Key::Named(key), code));
        }
        assert_eq!(host.app().published.len(), count);
    });
}

#[kithara::test]
fn a_nested_knob_consumes_its_reset_press() {
    let resolver = documents(
        "page",
        r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 10.0, children: [
            Pressable(id: "switch", press: Command(id: "fixture.show0"),
            child: Knob(id: "dial", read: Model(id: "fixture.dial"),
                write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.reset"))),
        ])"#,
    );
    for (host, events) in published(
        "page",
        &resolver,
        || Desk::at(0.5),
        DIAL,
        &[CLICK, CLICK].concat(),
    ) {
        assert_eq!(events, [trigger("fixture.reset")], "{host}");
    }
}

#[kithara::test]
fn a_hidden_branch_releases_the_leaf_drag() {
    let resolver = documents(
        "page",
        r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Shrink)),
            base: Knob(id: "dial", read: Model(id: "fixture.dial"),
                write: Parameter(id: "fixture.dial")),
            steps: [(from: 180.0, node: Spacer(id: "wide", size: Some((w: Fill, h: Fixed(40.0)))))])"#,
    );
    let acts = [
        Act::Press,
        Act::Travel(0.0, 7.0),
        Act::Resize((240, 200)),
        Act::Release,
        Act::Resize(WINDOW),
        Act::Travel(0.0, 7.0),
    ];
    for (host, events) in published("page", &resolver, || Desk::at(0.5), DIAL, &acts) {
        assert_wrote(&host, &events, &[0.55]);
    }
}

#[kithara::test]
fn a_disabled_branch_rejects_input_for_a_shared_id() {
    let resolver = documents(
        "app-bar",
        r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Shrink)),
            base: Knob(id: "dial", read: Model(id: "fixture.dial"),
                write: Parameter(id: "fixture.dial")),
            steps: [(from: 180.0, node: Knob(id: "dial", disabled: Model(id: "fixture.front0"),
                read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")))])"#,
    );
    let acts = [
        Act::Press,
        Act::Release,
        Act::Resize((240, 200)),
        END,
        Act::Press,
        Act::Travel(0.0, 7.0),
        Act::Release,
    ];
    for (host, events) in published("app-bar", &resolver, || Desk::at(0.5), DIAL, &acts) {
        assert!(events.is_empty(), "{host}: {events:?}");
    }
}

#[kithara::test]
fn a_hidden_reveal_button_loses_keyboard_focus() {
    let resolver = documents(
        "app-bar",
        r#"Row(id: "bar", measure: Width, size: (w: Fill, h: Fixed(42.0)), pad: 0.0, gap: 0.0, children: [
            Reveal(from: 100.0, child: Pressable(id: "switch", press: Command(id: "fixture.show1"),
                button: (name: "Switch"), child: Row(pad: 0.0, gap: 0.0, children: [
                    Spacer(id: "face", size: Some((w: Fixed(40.0), h: Fixed(18.0)))),
                ]))),
        ])"#,
    );
    let acts = [
        Act::Press,
        Act::Release,
        ENTER,
        Act::Resize((80, 200)),
        ENTER,
        SPACE,
    ];
    for (host, events) in published("app-bar", &resolver, || Desk::at(0.5), "demo/face", &acts) {
        assert_eq!(events.len(), 2, "{host}: {events:?}");
    }
}

#[kithara::test]
#[case(r#"write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.reset")"#)]
#[case(r#"reset: Command(id: "fixture.show1")"#)]
fn conflicting_knob_writes_fail_compilation(#[case] base: &str) {
    let resolver = documents(
        "app-bar",
        &format!(
            r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Shrink)),
            base: Knob(id: "dial", read: Model(id: "fixture.dial"),
                {base}),
            steps: [(from: 180.0, node: Knob(id: "dial", disabled: Model(id: "fixture.front0"),
                read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"),
                reset: Command(id: "fixture.show1")))])"#
        ),
    );
    assert_conflicting_write(&resolver, DIAL);
}

#[kithara::test]
#[case(r#"TabLarge(id: "dial", side: Left, label: "Mix", read: Model(id: "fixture.front1"))"#)]
#[case(r#"Row(id: "dial", write: Parameter(id: "fixture.dial"), children: [])"#)]
#[case(
    r#"Popover(id: "dial", open: Model(id: "fixture.front1"), align: Start,
    anchor: Spacer(id: "anchor"), content: Spacer(id: "content"))"#
)]
fn unbound_press_conflicts_with_reset(#[case] base: &str) {
    for module in MODULES {
        let resolver = documents(
            module,
            &format!(
                r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Shrink)),
            base: {base},
            steps: [(from: 180.0, node: Knob(id: "dial", read: Model(id: "fixture.dial"),
                write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.reset")))])"#
            ),
        );
        assert_conflicting_write(&resolver, DIAL);
    }
}

#[kithara::test]
#[case("Range", "min")]
#[case("Range", "max")]
#[case("Wave", "loop_start")]
#[case("Wave", "loop_end")]
#[case("Wave", "zoom")]
fn unbound_child_conflicts_with_knob(#[case] control: &str, #[case] child: &str) {
    let base = match control {
        "Range" => r#"Range(id: "r", read: Model(id: "fixture.range"))"#,
        _ => r#"Wave(id: "r", style: Hero)"#,
    };
    let mut resolver = documents(
        "page",
        &format!(
            r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Shrink)), base: {base},
            steps: [(from: 180.0, node: Include(id: "r", source: "child.kmodule.ron"))])"#
        ),
    );
    resolver.insert(
        "child.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1, id: "child", chrome: Plain,
            root: Knob(id: "{child}", disabled: Model(id: "fixture.front0"),
                read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")))"#
        ),
    );
    assert_conflicting_write(&resolver, &format!("demo/r/{child}"));
}

#[kithara::test]
fn resize_does_not_transfer_tab_focus_to_a_knob() {
    let resolver = documents(
        "app-bar",
        r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Fixed(60.0))),
        base: Row(size: (w: Fill, h: Fixed(60.0)), gap: 0.0, pad: 0.0, children: [
            TabLarge(id: "dial", side: Left, label: "Mix",
            read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1"))]),
        steps: [(from: 180.0, node: Knob(id: "dial", read: Model(id: "fixture.dial"),
            write: Parameter(id: "fixture.dial")))])"#,
    );
    let acts = [Act::Press, Act::Release, Act::Resize((240, 200)), END];
    for (host, events) in published("app-bar", &resolver, || Desk::at(0.5), DIAL, &acts) {
        assert_eq!(events, [trigger("fixture.show1")], "{host}");
    }
}

#[kithara::test]
fn unbound_header_conflicts_with_reset() {
    let resolver = with_chrome(
        "page",
        r#"Knob(id: "header", disabled: Model(id: "fixture.front1"),
            read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"),
            reset: Command(id: "fixture.reset"))"#,
        "Full",
    );
    assert_conflicting_write(&resolver, "demo/header");
}

fn assert_conflicting_write(resolver: &MemResolver, expected: &str) {
    let endpoints = endpoints();
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(resolver)
        .text(builtin::text_doc())
        .build();
    let retained = Ui::new(Desk::at(0.5), config, WINDOW, 1.0);
    let immediate = compile(
        "desk.klayout.ron",
        resolver,
        &endpoints,
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    );
    assert!(
        matches!(retained, Err(RunError::Document(UiDocError::ConflictingWrite {path,..})) if path == expected)
    );
    assert!(matches!(immediate, Err(UiDocError::ConflictingWrite {path,..}) if path == expected));
}

#[kithara::test]
fn blur_clears_shift() {
    assert_values(
        "",
        || Desk::at(0.5),
        &[
            Act::Shift(true),
            Act::Blur,
            Act::Press,
            Act::Travel(0.0, 14.0),
            Act::Release,
        ],
        &[0.6],
    );
}

#[kithara::test]
fn blur_clears_held_keys_and_rings() {
    let fields = r#"reset: Command(id: "fixture.reset")"#;
    let acts = [Act::Press, Act::Release, Act::HoldEnter, Act::Blur];
    for module in MODULES {
        assert_eq!(rings(&dial(module, fields), DIAL, &acts), [0; 2]);
    }
    for (host, events) in written(fields, || Desk::at(0.5), &[&acts[..], &[ENTER]].concat()) {
        assert_eq!(events, vec![trigger("fixture.reset"); 2], "{host}");
    }
}
