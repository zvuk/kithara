use std::cell::Cell;

use iced::{
    keyboard::{
        Modifiers as IcedModifiers,
        key::{Code, Named},
    },
    mouse::{
        Button::Right,
        Event::{ButtonPressed, ButtonReleased},
    },
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, RunError, Ui},
    backends::paint_color,
    builtin,
    compile::{CompiledUi, compile},
    draw::{Pt, Rect},
    error::UiDocError,
    interact::{Input, InputMethod, Key, MOUSE, Modifiers, PointerId, PointerInput, PointerPhase},
    registry::{
        EndpointCategory::{Command, Model, Parameter},
        EndpointDesc, MapEndpoints, ValueKind,
    },
    render::{ReadValue, Reads, ScalarRange, Skin, UiEvent, WriteValue},
    skin::ColorRole,
    source::{MemResolver, UiConfig},
    view,
};

use self::Act::{
    Blur, Commit, Disable, Hide, HoldEnter, Press, Release, Resize, Shift, Touch, Travel, Wheel,
};
use super::{modal::centre, press::trigger};
use crate::immediate::Immediate;

pub(super) const WINDOW: (u32, u32) = (120, 200);
const WIDE: Act = Resize((240, 200));
const TURN: Act = Travel(0.0, 14.0);
const DIAL: &str = "demo/dial";
const TAB: &str = "demo/tab";

pub(super) const MODULES: [&str; 2] = ["page", "app-bar"];
const RANGE: f64 = 140.0;
const UP: Act = Act::Key(Key::ArrowUp, Named::ArrowUp, Code::ArrowUp);
const LEFT: Act = Act::Key(Key::ArrowLeft, Named::ArrowLeft, Code::ArrowLeft);
const RIGHT: Act = Act::Key(Key::ArrowRight, Named::ArrowRight, Code::ArrowRight);
const HOME: Act = Act::Key(Key::Home, Named::Home, Code::Home);
const END: Act = Act::Key(Key::End, Named::End, Code::End);
pub(super) const ENTER: Act = Act::Key(Key::Enter, Named::Enter, Code::Enter);
pub(super) const SPACE: Act = Act::Key(Key::Space, Named::Space, Code::Space);

#[derive(Clone, Copy)]
pub(super) enum Act {
    Blur,
    HoldEnter,
    Commit(&'static str),
    Press,
    Travel(f32, f32),
    Resize((u32, u32)),
    Release,
    Wheel,
    Shift(bool),
    Key(Key<'static>, Named, Code),
    Disable,
    Hide,
    Touch,
}

pub(super) const CLICK: [Act; 2] = [Press, Release];

#[derive(Default)]
pub(super) struct Desk {
    value: f64,
    answer: Option<f64>,
    disabled: Cell<bool>,
    gone: Cell<bool>,
    front: usize,
    pub(super) published: Vec<UiEvent>,
}

impl Desk {
    const RESET: f64 = 0.975;

    pub(super) fn at(value: f64) -> Self {
        Self {
            value,
            ..Self::default()
        }
    }
}

impl Reads for Desk {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "ui.preset" => Some(ReadValue::Text(builtin::MICRO_PRESET)),
            "fixture.range" => Some(ReadValue::Range(ScalarRange { min: 0.2, max: 0.8 })),
            "fixture.span" => Some(ReadValue::Range(ScalarRange { min: 0.4, max: 0.6 })),
            "fixture.dial" => (!self.gone.get()).then_some(ReadValue::Scalar(self.value)),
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
        (Parameter, "ui.preset", ValueKind::Text),
        (Model, "fixture.range", ValueKind::Range),
        (Parameter, "fixture.range", ValueKind::Range),
        (Model, "fixture.span", ValueKind::Range),
        (Parameter, "fixture.span", ValueKind::Range),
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

pub(super) fn row(module: &str, gap: f32, pad: f32, children: &str) -> MemResolver {
    let root = format!(
        r#"Row(size: (w: Fill, h: Fill), gap: {gap:?}, pad: {pad:?}, children: [{children}])"#
    );
    documents(module, &root)
}

fn dial(module: &str, fields: &str) -> MemResolver {
    let child = format!(
        r#"Knob(id: "dial", read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"), {fields})"#
    );
    row(module, 0.0, 40.0, &child)
}

fn pair(module: &str, fields: &str) -> MemResolver {
    let children = format!(
        r#"Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"), {fields}),
        Knob(id: "beside", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#
    );
    row(module, 8.0, 10.0, &children)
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

fn toward(origin: Pt, to: Pt) -> Act {
    Travel(to.x - origin.x, origin.y - to.y)
}

fn config<'a>(endpoints: &'a MapEndpoints, resolver: &'a MemResolver) -> Config<'a> {
    Config::builder()
        .endpoints(endpoints)
        .resolver(resolver)
        .text(builtin::text_doc())
        .build()
}

pub(super) fn retained<R>(
    resolver: &MemResolver,
    desk: Desk,
    path: &str,
    acts: &[Act],
    check: impl FnOnce(&mut Ui<'_, Desk>, Pt) -> R,
) -> R {
    let endpoints = endpoints();
    let config = config(&endpoints, resolver);
    let mut ui = Ui::new(desk, config, WINDOW, 1.0).expect("the desk must mount");
    let aim = centre(ui.rect_of(path).expect("the control must be laid out"));
    let mut at = aim;
    play(&mut ui, &mut at, Travel(0.0, 0.0));
    for act in acts {
        play(&mut ui, &mut at, *act);
    }
    check(&mut ui, aim)
}

fn play(ui: &mut Ui<'_, Desk>, at: &mut Pt, act: Act) {
    let point = |id, phase, at| Input::Pointer(PointerInput::new(id, None, phase, Some(at), 1));
    match act {
        Commit(text) => drop(ui.input(Input::InputMethod(InputMethod::Commit(text)))),
        Blur => ui.blur(),
        HoldEnter => drop(ui.input(Input::KeyPressed {
            key: Key::Enter,
            modifiers: Modifiers::default(),
            text: None,
        })),
        Resize(size) => ui.resize(size, 1.0),
        Press => drop(ui.input(point(MOUSE, PointerPhase::Down, *at))),
        Travel(across, up) => {
            *at = from(*at, across, up);
            ui.input(point(MOUSE, PointerPhase::Move, *at));
        }
        Release => drop(ui.input(point(MOUSE, PointerPhase::Up, *at))),
        Wheel => drop(ui.input(Input::Wheel(kithara_ui::interact::Scroll::lines(-1.0)))),
        Shift(held) => drop(ui.input(Input::ModifiersChanged(Modifiers::new(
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
        Disable => {
            ui.app().disabled.set(true);
            ui.frame(Duration::ZERO);
        }
        Hide => {
            ui.app().gone.set(true);
            ui.frame(Duration::ZERO);
        }
        Touch => {
            ui.input(point(PointerId::finger(0), PointerPhase::Down, *at));
            ui.input(point(PointerId::finger(0), PointerPhase::Up, *at));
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
    let ui = compiled(resolver).expect("the desk must compile");
    let mut host = Immediate::mount(desk, &ui, builtin::skin(), WINDOW);
    let mut at = aim;
    host.hover_at(at);
    for act in acts {
        match *act {
            Commit(text) => host.commit_at(at, text),
            Blur => host.window_at(at, iced::window::Event::Unfocused),
            HoldEnter => {
                host.key_down_at(at, iced::keyboard::Key::Named(Named::Enter), Code::Enter)
            }
            Resize(size) => {
                host.resize(size);
                false
            }
            Press => host.press_at(at),
            Travel(across, up) => {
                at = from(at, across, up);
                host.hover_at(at)
            }
            Release => host.release_at(at),
            Wheel => host.wheel_at(at, -1.0),
            Shift(true) => host.modifiers_at(at, IcedModifiers::SHIFT),
            Shift(false) => host.modifiers_at(at, IcedModifiers::empty()),
            Act::Key(_, named, code) => host.key_at(at, iced::keyboard::Key::Named(named), code),
            Disable => host.app().disabled.replace(true),
            Hide => host.app().gone.replace(true),
            Touch => host.touch_at(at),
        };
    }
    check(&mut host)
}

fn written(fields: &str, desk: impl Fn() -> Desk, acts: &[Act]) -> Vec<(String, Vec<UiEvent>)> {
    MODULES
        .into_iter()
        .flat_map(|module| published(module, &dial(module, fields), &desk, DIAL, acts))
        .collect()
}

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

pub(super) fn rings(resolver: &MemResolver, path: &str, acts: &[Act]) -> [usize; 2] {
    let ink = builtin::skin().palette[ColorRole::AccentStrong];
    let (kept, control) = retained(resolver, Desk::at(0.5), path, acts, |ui, _| {
        (
            kept_rings(ui),
            ui.rect_of(path).expect("the control stands"),
        )
    });
    let rebuilt = immediate(resolver, Desk::at(0.5), centre(control), acts, |host| {
        host.quads()
            .into_iter()
            .filter(|(_, quad, _)| quad.border.color == ink.into())
            .inspect(|(_, quad, _)| {
                assert_eq!(quad.border.width, 1.0);
                assert_eq!(Rect::from(quad.bounds.shrink(2.0)), control);
            })
            .count()
    });
    [kept, rebuilt]
}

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
    assert_eq!(events.len(), expected.len(), "{host}: {events:?}");
    for (event, expected) in events.iter().zip(expected) {
        assert!(
            matches!(event, UiEvent::Write { key, value: WriteValue::Scalar(value) }
            if key == "fixture.dial" && (value - expected).abs() < 1.0e-5),
            "{host}: {event:?} instead of {expected}"
        );
    }
}

#[kithara::test]
fn shift_slows_the_drag_from_where_the_value_stands() {
    let coarse = 14.0 / RANGE;
    let fine = coarse / 4.0;
    let acts = [Press, TURN, Shift(true), TURN, Shift(false), TURN, Release];
    let expected = [0.5 + coarse, 0.5 + coarse + fine, 0.5 + coarse * 2.0 + fine];
    assert_values("", || Desk::at(0.5), &acts, &expected);
    let held = [Shift(true), Press, TURN];
    assert_values("", || Desk::at(0.5), &held, &[0.5 + fine]);
    let away = [Travel(40.0, 60.0), Press, Release];
    let back = [Shift(false), Travel(-32.0, -60.0), Press, TURN];
    let acts = [&[Shift(true)][..], &CLICK, &away, &back].concat();
    assert_values("", || Desk::at(0.5), &acts, &[0.5 + coarse]);
}

#[kithara::test]
#[case::refused(0.2)]
#[case::replaced(0.7)]
fn the_next_drag_starts_from_what_the_owner_reports(#[case] answer: f64) {
    let back = Travel(8.0, -14.0);
    assert_values(
        "",
        || Desk {
            answer: Some(answer),
            ..Desk::at(0.2)
        },
        &[Press, TURN, Release, back, Press, TURN, Release],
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
        let children = format!(
            r#"TabLarge(id: "tab", side: Left, label: "MASTER",
                read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1")), {dial}"#
        );
        let resolver = row(module, 8.0, 10.0, &children);
        let acts = shift_before(&resolver, DIAL);
        for (host, events) in published(module, &resolver, || Desk::at(0.2), TAB, &acts) {
            assert_wrote(&host, &events[1..], &[0.225]);
        }
    }
}

#[kithara::test]
fn a_dial_of_another_page_learns_the_shift_that_was_down_before_it_stood() {
    for module in MODULES {
        let tab = r#"TabLarge(id: "tab", side: Left, label: "MASTER",
            read: Page(id: "/page", name: "back"), write: Page(id: "/page", name: "back"))"#;
        let mut resolver = row(module, 0.0, 10.0, tab);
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

fn shift_before(resolver: &MemResolver, dial: &str) -> Vec<Act> {
    let travel = retained(resolver, Desk::at(0.2), TAB, &CLICK, |ui, tab| {
        let dial = centre(ui.rect_of(dial).expect("the tab brings up the dial"));
        toward(tab, dial)
    });
    let turn = [travel, Press, TURN, Release];
    [&[Shift(true)][..], &CLICK, &turn].concat()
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
            assert_eq!(events, [trigger("fixture.reset")], "{host}");
        }
    }
}

#[kithara::test]
fn a_disabled_dial_writes_nothing() {
    let fields = r#"disabled: Model(id: "fixture.disabled"), reset: Command(id: "fixture.reset")"#;
    let drag = [Wheel, Press, TURN, Release];
    let acts = [&drag[..], &CLICK, &CLICK, &[UP, ENTER]].concat();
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
    const BESIDE: f32 = 34.0;

    let across = Travel(BESIDE, -42.0);
    let acts = [Press, TURN, TURN, TURN, across, Wheel, Release, UP];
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
            (&[&CLICK[..], &[UP, Travel(0.0, 9.0)], &CLICK].concat(), 0),
            (&[&CLICK[..], &[UP, Disable]].concat(), 0),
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

#[kithara::test]
fn a_ring_that_comes_or_goes_asks_for_a_repaint() {
    for module in MODULES {
        let resolver = dial(module, "");
        let aim = retained(&resolver, Desk::at(1.0), DIAL, &CLICK, |ui, aim| {
            assert_eq!(kept_rings(ui), 0, "a click alone in {module}");
            for (act, expected) in [(UP, 1), (Press, 0)] {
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
            &[&CLICK[..], &[UP, Press]].concat(),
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
        let turned = [Press, TURN, Release];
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

#[kithara::test]
fn a_hint_that_empties_keeps_the_gesture_and_the_focus() {
    let title = r#"hint: Model(id: "fixture.title")"#;
    let step = Travel(0.0, 7.0);
    assert_values(
        title,
        || Desk::at(0.62),
        &[Press, step, step, Release, UP],
        &[0.67, 0.72, 0.74],
    );
    let reset = trigger("fixture.reset");
    for module in MODULES {
        let child = format!(
            r#"Pressable(id: "button", press: Command(id: "fixture.reset"), {title},
            button: (name: "Reset"), child: Spacer(id: "dial", size: Some((w: Fixed(40.0), h: Fixed(18.0)))))"#
        );
        let button = row(module, 0.0, 10.0, &child);
        let acts = [Press, Release, ENTER];
        for (host, events) in published(module, &button, || Desk::at(0.2), DIAL, &acts) {
            assert_eq!(events, [reset.clone(), reset.clone()], "{host}");
        }
    }
}

const KNOB: &str =
    r#"Knob(id: "dial", read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#;
const RESET_KNOB: &str = r#"Knob(id: "dial", read: Model(id: "fixture.dial"),
    write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.reset"))"#;
const SPACER: &str = r#"Spacer(id: "wide", size: Some((w: Fill, h: Fixed(40.0))))"#;

fn adaptive(module: &str, base: &str, wide: &str) -> MemResolver {
    let root = format!(
        r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Shrink)),
        base: {base}, steps: [(from: 180.0, node: {wide})])"#
    );
    documents(module, &root)
}

#[kithara::test]
fn resize_revokes_keyboard_input_to_the_hidden_branch() {
    let resolver = adaptive("app-bar", RESET_KNOB, SPACER);
    let acts = [Press, Release, HOME, WIDE, END, ENTER];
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
    let child = format!(
        r#"Pressable(id: "switch", press: Command(id: "fixture.show0"), child: {RESET_KNOB})"#
    );
    let resolver = row("page", 0.0, 10.0, &child);
    let acts = [CLICK, CLICK].concat();
    for (host, events) in page(&resolver, DIAL, &acts) {
        assert_eq!(events, [trigger("fixture.reset")], "{host}");
    }
}

#[kithara::test]
fn a_hidden_branch_releases_the_leaf_drag() {
    let resolver = adaptive("page", KNOB, SPACER);
    let half = Travel(0.0, 7.0);
    let acts = [Press, half, WIDE, Release, Resize(WINDOW), half];
    for (host, events) in page(&resolver, DIAL, &acts) {
        assert_wrote(&host, &events, &[0.55]);
    }
}

#[kithara::test]
fn a_disabled_branch_rejects_input_for_a_shared_id() {
    let disabled = r#"Knob(id: "dial", disabled: Model(id: "fixture.front0"),
        read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#;
    let resolver = adaptive("app-bar", KNOB, disabled);
    let acts = [Press, Release, WIDE, END, Press, Travel(0.0, 7.0), Release];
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
    let acts = [Press, Release, ENTER, Resize((80, 200)), ENTER, SPACE];
    for (host, events) in published("app-bar", &resolver, || Desk::at(0.5), "demo/face", &acts) {
        assert_eq!(events.len(), 2, "{host}: {events:?}");
    }
}

#[kithara::test]
#[case(r#"write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.reset")"#)]
#[case(r#"reset: Command(id: "fixture.show1")"#)]
fn conflicting_knob_writes_fail_compilation(#[case] base: &str) {
    let base = format!(r#"Knob(id: "dial", read: Model(id: "fixture.dial"), {base})"#);
    let wide = r#"Knob(id: "dial", disabled: Model(id: "fixture.front0"),
        read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"),
        reset: Command(id: "fixture.show1"))"#;
    let resolver = adaptive("app-bar", &base, wide);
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
        assert_conflicting_write(&adaptive(module, base, RESET_KNOB), DIAL);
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
    let wide = r#"Include(id: "r", source: "child.kmodule.ron")"#;
    let mut resolver = adaptive("page", base, wide);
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
    let acts = [Press, Release, WIDE, END];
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

pub(super) fn compiled(resolver: &MemResolver) -> Result<CompiledUi, UiDocError> {
    compile(
        "desk.klayout.ron",
        resolver,
        &endpoints(),
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
}

fn assert_conflicting_write(resolver: &MemResolver, expected: &str) {
    let endpoints = endpoints();
    let config = config(&endpoints, resolver);
    let retained = Ui::new(Desk::at(0.5), config, WINDOW, 1.0);
    let immediate = compiled(resolver);
    assert!(
        matches!(retained, Err(RunError::Document(UiDocError::ConflictingWrite {path,..})) if path == expected)
    );
    assert!(matches!(immediate, Err(UiDocError::ConflictingWrite {path,..}) if path == expected));
}

#[kithara::test]
fn blur_clears_shift() {
    let acts = [Shift(true), Blur, Press, TURN, Release];
    assert_values("", || Desk::at(0.5), &acts, &[0.6]);
}

#[kithara::test]
fn blur_clears_held_keys_and_rings() {
    let fields = r#"reset: Command(id: "fixture.reset")"#;
    let acts = [Press, Release, HoldEnter, Blur];
    for module in MODULES {
        assert_eq!(rings(&dial(module, fields), DIAL, &acts), [0; 2]);
    }
    for (host, events) in written(fields, || Desk::at(0.5), &[&acts[..], &[ENTER]].concat()) {
        assert_eq!(events, vec![trigger("fixture.reset"); 2], "{host}");
    }
}

#[kithara::test]
fn stage_routes_each_knob_at_its_own_position() {
    let resolver = documents(
        "app-bar",
        r#"Stage(id: "stage", size: Some((w: Fill, h: Fill)), children: [
        Placed(id: "a", at: (8.0,12.0), child: Knob(id: "off", style: Small,
            disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"))),
        Placed(id: "b", at: (64.0,12.0), child: Knob(id: "dial", style: Small,
            read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))),
    ])"#,
    );
    for (path, expected) in [("demo/off", &[][..]), (DIAL, &[1.0])] {
        let acts = [Press, Release, END];
        for (host, events) in published("app-bar", &resolver, || Desk::at(0.5), path, &acts) {
            assert_wrote(&host, &events, expected);
        }
    }
}

#[kithara::test]
fn stage_moves_focus_to_the_pressed_tab() {
    let resolver = stage(
        r#"Placed(id: "a", at: (8.0,12.0), child: Knob(id: "dial", style: Small,
            read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))),
        Placed(id: "b", at: (64.0,12.0), child: TabLarge(id: "tab", side: Left, label: "Mix",
            read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1")))"#,
    );
    let acts = [Press, Release, Travel(56.0, 0.0), Press, Release, END];
    for (host, events) in page(&resolver, DIAL, &acts) {
        assert_eq!(events, [trigger("fixture.show1")], "{host}");
    }
}

#[kithara::test]
fn nested_knob_owns_the_wheel() {
    for module in MODULES {
        let root = format!(
            r#"Row(id: "tempo", size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0,
            write: Parameter(id: "fixture.dial"), children: [{KNOB}])"#
        );
        let resolver = documents(module, &root);
        for (host, events) in published(module, &resolver, || Desk::at(0.5), DIAL, &[Wheel]) {
            assert_wrote(&host, &events, &[0.52]);
        }
    }
}

#[kithara::test]
#[case(
    "app-bar",
    r#"Row(size: (w: Fill, h: Fixed(48.0)), gap: 0.0, pad: 0.0, children: [
        Row(id: "tempo", size: (w: Fixed(60.0), h: Fill), gap: 0.0, pad: 0.0,
            entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [
                Spacer(id: "face", size: Some((w: Fill, h: Fill)))]),"#
)]
#[case(
    "page",
    r#"Row(id: "tempo", size: (w: Fill, h: Fixed(48.0)), gap: 0.0, pad: 0.0,
        entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [
            Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fill))),"#
)]
fn knob_cancels_the_previous_entry(#[case] module: &str, #[case] row: &str) {
    let root = format!(
        r#"{row} Knob(id: "dial", style: Small, disabled: Model(id: "fixture.locked"),
        read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))])"#
    );
    let resolver = documents(module, &root);
    let start = [Press, Release, Press, Release, Commit("128")];
    let turn = [Travel(44.0, 0.0), Press, Release, END, ENTER];
    for (tail, expected) in [(&[ENTER][..], 128.0), (&turn, 1.0)] {
        let acts = [&start[..], tail].concat();
        for (host, events) in published(module, &resolver, || Desk::at(0.5), "demo/face", &acts) {
            assert_wrote(&host, &events, &[expected]);
        }
    }
    let aim = retained(&resolver, Desk::at(0.5), "demo/face", &[], |_, at| at);
    immediate(&resolver, Desk::at(0.5), aim, &start, |host| {
        let at = from(aim, 44.0, 0.0);
        for event in [ButtonPressed(Right), ButtonReleased(Right)] {
            host.play(at.into(), &iced::Event::Mouse(event));
        }
        for (key, code) in [(Named::End, Code::End), (Named::Enter, Code::Enter)] {
            host.key_at(at, iced::keyboard::Key::Named(key), code);
        }
        assert_wrote("secondary", &host.app().published, &[1.0]);
    });
}

const SPAN: &str = r#"Range(id: "span", size: (w: Fixed(100.0), h: Fixed(24.0)),
    read: Model(id: "fixture.range"), write: Parameter(id: "fixture.range"))"#;

fn stage(children: &str) -> MemResolver {
    documents(
        "page",
        &format!(r#"Stage(id: "stage", size: Some((w: Fill, h: Fill)), children: [{children}])"#),
    )
}

const SMALL: &str = r#"Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#;
const GRAB: Act = Travel(-30.0, 0.0);

fn layer(axis: &str, child: &str) -> MemResolver {
    if axis == "Stage" {
        return stage(child);
    }
    let root = format!(
        r#"{axis}(id: "group", size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0,
        write: Parameter(id: "fixture.dial"), children: [{child}])"#
    );
    documents("page", &root)
}

fn page(resolver: &MemResolver, path: &str, acts: &[Act]) -> [(String, Vec<UiEvent>); 2] {
    published("page", resolver, || Desk::at(0.5), path, acts)
}

#[kithara::test]
#[case("Stage")]
#[case("Row")]
#[case("Column")]
fn preset_selection(#[case] axis: &str) {
    const PICK: &str = r#"PresetSelector(id: "dial", size: Some((w: Fixed(110.0), h: Fixed(36.0))), write: Parameter(id: "ui.preset"))"#;

    let acts = [Travel(24.0, 0.0), Press, Release];
    let value = WriteValue::Text(builtin::PLAYER_PRESET.into());
    let picked = UiEvent::Write {
        value,
        key: "ui.preset".into(),
    };
    for (host, events) in page(&layer(axis, PICK), DIAL, &acts) {
        assert_eq!(events, std::slice::from_ref(&picked), "{host}");
    }
}

#[kithara::test]
#[case(true)]
#[case(false)]
fn foreground_owns_the_press(#[case] shield: bool) {
    const SHIELD: &str = r#"Pressable(id: "switch", press: Command(id: "fixture.show1"), child: Spacer(id: "face", size: Some((w: Fixed(26.0), h: Fixed(26.0)))))"#;

    let mut children = [SMALL, SHIELD];
    if !shield {
        children.reverse();
    }
    for (host, events) in page(&stage(&children.join(",")), DIAL, &[Press, Release, END]) {
        if shield {
            assert_eq!(events, [trigger("fixture.show1")], "{host}");
        } else {
            assert_wrote(&host, &events, &[1.0]);
        }
    }
}

fn range(event: Option<&UiEvent>, low: f64, high: f64) -> bool {
    matches!(event, Some(UiEvent::Write {key,value:WriteValue::Range(a,b)})
        if key=="fixture.range" && (a-low).abs()<1.0e-5 && (b-high).abs()<1.0e-5)
}

#[kithara::test]
#[case("Row")]
#[case("Column")]
#[case("Stage")]
fn range_owns_the_drag(#[case] axis: &str) {
    let children = if axis == "Stage" {
        format!("{SMALL},{SPAN}")
    } else {
        SPAN.into()
    };
    let acts = [GRAB, Press, Travel(10.0, 4.0), Release];
    for (host, events) in page(&layer(axis, &children), "demo/span", &acts) {
        let [start, end] = events.as_slice() else {
            panic!("{host}: {events:?}")
        };
        assert!(range(Some(start), 0.2, 0.8), "{host}: {events:?}");
        assert!(range(Some(end), 0.3, 0.8), "{host}: {events:?}");
    }
}

#[kithara::test]
fn hiding_a_dragged_range_does_not_write_the_slot_occupant() {
    let second = SPAN
        .replace("fixture.range", "fixture.span")
        .replace("id: \"span\"", "id: \"b\"");
    let root = format!(
        r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
        Optional(id: "hold", hidden: Model(id: "fixture.disabled"),child:{SPAN}), {second}])"#
    );
    let acts = [GRAB, Press, Disable, Travel(10.0, 0.0), Release];
    for (host, events) in page(&documents("page", &root), "demo/span", &acts) {
        assert!(
            events.len() == 1 && range(events.last(), 0.2, 0.8),
            "{host}: {events:?}"
        );
    }
}

#[kithara::test]
fn missing_value_revokes_input() {
    for (host, events) in page(&dial("page", ""), DIAL, &[Press, Release, Hide, END, Wheel]) {
        assert!(events.is_empty(), "{host}: {events:?}");
    }
}

#[kithara::test]
fn adaptive_releases_the_range_drag() {
    let resolver = adaptive("app-bar", SPAN, SPACER);
    let hover = Travel(10.0, 0.0);
    let acts = [GRAB, Press, WIDE, Release, Resize(WINDOW), hover];
    for (host, events) in published("app-bar", &resolver, || Desk::at(0.5), "demo/span", &acts) {
        assert!(
            events.len() == 1 && range(events.last(), 0.2, 0.8),
            "{host}: {events:?}"
        );
    }
}

#[kithara::test]
#[case("page", true, false)]
#[case("app-bar", true, false)]
#[case("page", false, false)]
#[case("app-bar", false, false)]
#[case("page", true, true)]
#[case("app-bar", true, true)]
#[case("page", false, true)]
#[case("app-bar", false, true)]
fn popover_releases_anchor_focus(#[case] module: &str, #[case] inside: bool, #[case] spacer: bool) {
    let pick = r#"Pressable(id: "switch", press: Command(id: "fixture.show1"), button: (name: "Pick"),
        child: Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fixed(32.0)))))"#;
    let anchor = r#"Spacer(id: "anchor", size: Some((w: Fixed(20.0), h: Fixed(20.0))))"#;
    let (anchor, tail) = if spacer {
        (anchor, format!(", {KNOB}"))
    } else {
        (KNOB, String::new())
    };
    let menu = format!(
        r#"Popover(id: "menu", open: Model(id: "fixture.locked"), align: Start, anchor: {anchor}, content: {pick}){tail}"#
    );
    let resolver = row(module, 0.0, 10.0, &menu);
    let start = [Press, Release, END];
    let to = retained(&resolver, Desk::at(0.5), DIAL, &start, |ui, at| {
        ui.frame(Duration::ZERO);
        let face = centre(ui.rect_of("demo/face").expect("open popover"));
        if inside {
            toward(at, face)
        } else {
            Travel(75.0, 0.0)
        }
    });
    let acts = [&start[..], &[to, Press, Release, HOME]].concat();
    for (host, events) in published(module, &resolver, || Desk::at(0.5), DIAL, &acts) {
        assert_wrote(&host, &events[..1], &[1.0]);
        let expected = inside.then(|| trigger("fixture.show1"));
        assert_eq!(&events[1..], expected.as_slice(), "{host}");
    }
}

#[kithara::test]
#[case("{span}")]
#[case(r#"Pressable(id: "switch", press: Command(id: "fixture.show0"), child: {span})"#)]
fn stage_keeps_range_handles_draggable(#[case] layer: &str) {
    let resolver = stage(&layer.replace("{span}", SPAN));
    for (side, low, high) in [(-1.0_f32, 0.3, 0.8), (1.0, 0.2, 0.7)] {
        let across = |dx: f32| Travel(side * dx, 0.0);
        let acts = [across(30.0), Press, across(-10.0), Release];
        for (host, events) in page(&resolver, "demo/span", &acts) {
            assert!(!events.contains(&trigger("fixture.show0")), "{host}");
            assert!(range(events.last(), low, high), "{host}: {events:?}");
        }
    }
}

#[kithara::test]
fn header_takes_focus_from_the_knob() {
    let resolver = with_chrome("page", KNOB, "Full");
    let up = retained(&resolver, Desk::at(0.5), DIAL, &[], |_, at| at.y - 10.0);
    let acts = [Press, Release, HOME, Travel(0.0, up), Press, Release, END];
    for (host, events) in page(&resolver, DIAL, &acts) {
        assert_wrote(&host, &events, &[0.0]);
    }
}

#[kithara::test]
fn a_view_popover_touch_outside_closes_without_the_tab() {
    let resolver = documents(
        "page",
        r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
            Popover(id: "menu", open: View(id: "menu"), dismiss: OnTapOutside, align: Start,
                anchor: Pressable(id: "burger", press: View(id: "menu"),
                    child: Spacer(id: "icon", size: Some((w: Fixed(20.0), h: Fixed(20.0))))),
                content: Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fixed(32.0))))),
            TabLarge(id: "tab", side: Left, label: "WAVES",
                read: Model(id: "fixture.front0"), write: Command(id: "fixture.show0")),
        ])"#,
    );
    let acts = retained(&resolver, Desk::at(0.5), "demo/icon", &CLICK, |ui, icon| {
        ui.frame(Duration::ZERO);
        let tab = centre(ui.rect_of(TAB).expect("the tab stands"));
        vec![Press, Release, toward(icon, tab), Touch]
    });
    let (kept, aim) = retained(&resolver, Desk::at(0.5), "demo/icon", &acts, |ui, at| {
        assert!(!ui.view().flag("demo/menu"));
        (ui.app().published.clone(), at)
    });

    let rebuilt = immediate(&resolver, Desk::at(0.5), aim, &acts, |host| {
        assert!(!host.view().flag("demo/menu"));
        host.app().published.clone()
    });
    for (host, events) in [("retained", kept), ("immediate", rebuilt)] {
        assert!(
            !events.contains(&trigger("fixture.show0")),
            "{host}: {events:?}"
        );
    }
}
