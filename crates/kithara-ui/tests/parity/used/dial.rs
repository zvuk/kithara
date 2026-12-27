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
    interact::{
        Input, InputMethod, Key, MOUSE, Modifiers, PointerButton, PointerId, PointerInput,
        PointerPhase,
    },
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
const DOWN: Act = Act::Key(Key::ArrowDown, Named::ArrowDown, Code::ArrowDown);
const KEYS: [Act; 12] = [
    UP, RIGHT, DOWN, LEFT, HOME, DOWN, UP, END, UP, ENTER, UP, SPACE,
];
const TITLE: &str = r#"hint: Model(id: "fixture.title")"#;
const UP: Act = Act::Key(Key::ArrowUp, Named::ArrowUp, Code::ArrowUp);
const LEFT: Act = Act::Key(Key::ArrowLeft, Named::ArrowLeft, Code::ArrowLeft);
const RIGHT: Act = Act::Key(Key::ArrowRight, Named::ArrowRight, Code::ArrowRight);
const HOME: Act = Act::Key(Key::Home, Named::Home, Code::Home);
const ESC: Act = Act::Key(Key::Escape, Named::Escape, Code::Escape);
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
    Enable,
    Secondary,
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

    pub(super) fn mid() -> Self {
        Self::at(0.5)
    }
}

impl Reads for Desk {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "ui.preset" => Some(ReadValue::Text(builtin::MICRO_PRESET)),
            "fixture.range" => Some(ReadValue::Range(ScalarRange { min: 0.2, max: 0.8 })),
            "fixture.span" => Some(ReadValue::Range(ScalarRange { min: 0.4, max: 0.6 })),
            "fixture.gain" => Some(ReadValue::Scalar(0.5)),
            "fixture.dial" => (!self.gone.get()).then_some(ReadValue::Scalar(self.value)),
            "fixture.disabled" => Some(ReadValue::Bool(self.disabled.get())),
            "fixture.locked" => Some(ReadValue::Bool(self.value > 0.65)),
            "fixture.front0" => Some(ReadValue::Bool(self.front == 0)),
            "fixture.front1" => Some(ReadValue::Bool(self.front == 1)),
            "fixture.front2" => (!self.gone.get()).then_some(ReadValue::Bool(self.front == 2)),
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
        (Parameter, "fixture.at", ValueKind::Point),
        (Model, "fixture.at", ValueKind::Point),
        (Parameter, "ui.preset", ValueKind::Text),
        (Model, "fixture.range", ValueKind::Range),
        (Parameter, "fixture.range", ValueKind::Range),
        (Model, "fixture.span", ValueKind::Range),
        (Parameter, "fixture.span", ValueKind::Range),
        (Model, "fixture.gain", ValueKind::Scalar),
        (Parameter, "fixture.gain", ValueKind::Scalar),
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

pub(super) fn documents(module: &str, root: &str) -> MemResolver {
    with_chrome(module, root, "Plain")
}

fn with_chrome(module: &str, root: &str, chrome: &str) -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "desk.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "desk", root: Module(instance: "demo", source: "desk.kmodule.ron", size: (w: Fill, h: Fill)))"#,
    );
    resolver.insert(
        "desk.kmodule.ron",
        &format!(r#"(schema: "kithara.module", version: 1, id: "{module}", chrome: {chrome}, root: {root})"#),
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
    let modifiers = Modifiers::default();
    let down = |key| Input::KeyPressed {
        key,
        modifiers,
        text: None,
    };
    let button = matches!(act, Act::Secondary).then_some(PointerButton::Secondary);
    let point = |id, phase, at| Input::Pointer(PointerInput::new(id, button, phase, Some(at), 1));
    match act {
        Commit(text) => drop(ui.input(Input::InputMethod(InputMethod::Commit(text)))),
        Blur => ui.blur(),
        HoldEnter => drop(ui.input(down(Key::Enter))),
        Resize(size) => ui.resize(size, 1.0),
        Press | Act::Secondary => drop(ui.input(point(MOUSE, PointerPhase::Down, *at))),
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
            ui.input(down(key));
            ui.input(Input::KeyReleased { key, modifiers });
        }
        Disable | Act::Enable => {
            ui.app().disabled.set(matches!(act, Disable));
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
            Act::Secondary => host.play(at.into(), &iced::Event::Mouse(ButtonPressed(Right))),
            Disable | Act::Enable => host.app().disabled.replace(matches!(act, Disable)),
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
    let (kept, control) = retained(resolver, Desk::mid(), path, acts, |ui, _| {
        (kept_rings(ui), ui.rect_of(path).expect("control"))
    });
    let rebuilt = immediate(resolver, Desk::mid(), centre(control), acts, |host| {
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
    let scene = ui.scene().expect("knob scene");
    let data = &scene.encoding().draw_data;
    data.iter().filter(|x| **x == word).count() / 4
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
#[case::blur_clears_shift(|module| dial(module, ""), 0.5, None, &[Shift(true), Blur, Press, TURN, Release], &[0.6])]
#[case::a_hidden_branch_releases_the_leaf_drag(|module| adaptive(module, KNOB, SPACER), 0.5, None, &[Press, HALF, WIDE, Release, Resize(WINDOW), HALF], &[0.55])]
#[case::a_dial_that_turns_inert_lets_go_of_the_hand_and_the_keys(|module| row(module, 8.0, 10.0, PAIR), 0.5, None, &[Press, TURN, TURN, TURN, Travel(34.0, -42.0), Wheel, Release, UP], &[0.6, 0.7, 0.72])]
#[case::nested_knob_owns_the_wheel(|module| documents(module, &format!(r#"Row(id: "tempo", size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, write: Parameter(id: "fixture.dial"), children: [{KNOB}])"#)), 0.5, None, &[Wheel], &[0.52])]
#[case::shift_during_drag(|m| dial(m, ""), 0.5, None, &[Press, TURN, Shift(true), TURN, Shift(false), TURN, Release], &[0.6, 0.625, 0.725])]
#[case::held_shift(|m| dial(m, ""), 0.5, None, &[Shift(true), Press, TURN], &[0.525])]
#[case::released_shift(|m| dial(m, ""), 0.5, None, &[Shift(true), Press, Release, Travel(40.0, 60.0), Press, Release, Shift(false), Travel(-32.0, -60.0), Press, TURN], &[0.6])]
#[case::refused(|m| dial(m, ""), 0.2, Some(0.2), &[Press, TURN, Release, Travel(8.0, -14.0), Press, TURN, Release], &[0.3, 0.3])]
#[case::replaced(|m| dial(m, ""), 0.2, Some(0.7), &[Press, TURN, Release, Travel(8.0, -14.0), Press, TURN, Release], &[0.3, 0.8])]
#[case::focused(|m| dial(m, ""), 0.6, None, &[&CLICK[..], &KEYS].concat(), &[0.62, 0.64, 0.62, 0.6, 0.0, 0.02, 1.0, 0.5, 0.52, 0.5])]
#[case::unfocused(|m| dial(m, ""), 0.6, None, &KEYS, &[])]
#[case::hint_clears(|m| dial(m, TITLE), 0.62, None, &[Press, HALF, HALF, Release, UP], &[0.67, 0.72, 0.74])]
fn dial_values(
    #[case] build: fn(&str) -> MemResolver,
    #[case] value: f64,
    #[case] answer: Option<f64>,
    #[case] acts: &[Act],
    #[case] expected: &[f64],
) {
    let desk = || Desk {
        answer,
        ..Desk::at(value)
    };
    for module in MODULES {
        for (host, events) in published(module, &build(module), desk, DIAL, acts) {
            assert_wrote(&host, &events, expected);
        }
    }
}

#[kithara::test]
#[case::shown(
    r#"Optional(id: "shut", hidden: Model(id: "fixture.front0"), child: Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")))"#
)]
#[case::in_a_popover(
    r#"Popover(id: "menu", open: Model(id: "fixture.front1"), align: Start, anchor: Spacer(id: "anchor", size: Some((w: Fixed(20.0), h: Fixed(20.0)))), content: Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")))"#
)]
fn a_dial_learns_the_shift_that_was_down_before_it_answered(#[case] dial: &str) {
    for module in MODULES {
        let children = format!(
            r#"TabLarge(id: "tab", side: Left, label: "MASTER", read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1")), {dial}"#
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
        let tab = r#"TabLarge(id: "tab", side: Left, label: "MASTER", read: Page(id: "/page", name: "back"), write: Page(id: "/page", name: "back"))"#;
        let mut resolver = row(module, 0.0, 10.0, tab);
        resolver.insert(
            "desk.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "desk", root: Tabs(state: "/page", initial: "front", pages: { "front": Module(instance: "demo", source: "desk.kmodule.ron", size: (w: Fill, h: Fill)), "back": Module(instance: "back", source: "back.kmodule.ron", size: (w: Fill, h: Fill)), }))"#,
        );
        resolver.insert(
            "back.kmodule.ron",
            &format!(r#"(schema: "kithara.module", version: 1, id: "{module}", chrome: Plain, root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 40.0, children: [ Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")), ]))"#),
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
    vec![Shift(true), Press, Release, travel, Press, TURN, Release]
}

#[kithara::test]
#[case(&[Press, Release, Press, Release])]
#[case(&[Press, Release, ENTER])]
#[case(&[Press, Release, SPACE])]
fn a_reset_command_leaves_the_value_to_its_owner(#[case] acts: &[Act]) {
    let reset = r#"reset: Command(id: "fixture.reset")"#;
    for (host, events) in written(reset, || Desk::at(0.2), acts) {
        assert_eq!(events, [trigger("fixture.reset")], "{host}");
    }
}

#[kithara::test]
fn a_disabled_dial_writes_nothing() {
    let fields = r#"disabled: Model(id: "fixture.disabled"), reset: Command(id: "fixture.reset")"#;
    let acts = [
        Wheel, Press, TURN, Release, Press, Release, Press, Release, UP, ENTER,
    ];
    for disabled in [true, false] {
        let desk = || Desk {
            disabled: Cell::new(disabled),
            ..Desk::mid()
        };
        for (host, events) in written(fields, desk, &acts) {
            assert_eq!(events.is_empty(), disabled, "{host}: {events:?}");
        }
    }
}

#[kithara::test]
#[case::click(&CLICK, 0)]
#[case::key(&[Press, Release, UP], 1)]
#[case::press_again(&[Press, Release, UP, Travel(0.0, 9.0), Press, Release], 0)]
#[case::disabled(&[Press, Release, UP, Disable], 0)]
fn keyboard_ring(#[case] acts: &[Act], #[case] expected: usize) {
    for module in MODULES {
        let doc = dial(module, r#"disabled: Model(id: "fixture.disabled")"#);
        assert_eq!(rings(&doc, DIAL, acts), [expected; 2], "{module}");
    }
}

#[kithara::test]
#[case(60.0, 1)]
#[case(45.0, 0)]
fn clipped_ring(#[case] window: f32, #[case] expected: usize) {
    for module in MODULES {
        let resolver = documents(
            module,
            &format!(
                r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [ Scroll(id: "list", size: (w: Fill, h: Fixed({window:?})), child: Column(gap: 0.0, pad: 10.0, children: [ Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(40.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")), ])), ])"#
            ),
        );
        let acts = [Press, Release, UP];
        assert_eq!(rings(&resolver, DIAL, &acts), [expected; 2], "{module}");
    }
}

#[kithara::test]
fn a_ring_that_comes_or_goes_asks_for_a_repaint() {
    for module in MODULES {
        let resolver = dial(module, "");
        let aim = retained(&resolver, Desk::at(1.0), DIAL, &CLICK, |ui, aim| {
            assert_eq!(kept_rings(ui), 0, "a click alone in {module}");
            let face = ui.scene().expect("knob face").encoding().draw_data.clone();
            assert!(!face.is_empty());
            for (act, expected) in [(UP, 1), (Press, 0)] {
                ui.complete_frame();
                assert!(!ui.needs_frame(), "a dial at rest in {module}");
                play(ui, &mut { aim }, act);
                assert!(ui.needs_frame(), "the retained host in {module}");
                assert_eq!(kept_rings(ui), expected, "in {module}");
                let scene = ui.scene().expect("knob face");
                assert!(scene.encoding().draw_data.starts_with(&face));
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
        let acts = [Press, Release, UP, Press];
        let [clicked, driven, pressed] = [2, 3, 4].map(|n| frames(&acts[..n]));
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
        let resolver = dial(module, TITLE);
        let turned = [Press, TURN, Release];
        let aim = retained(&resolver, Desk::mid(), DIAL, &[], |ui, aim| {
            let (text, _) = ui.hovered_hint().expect("a hovered dial shows its hint");
            assert_eq!(text, "at rest", "in {module}");
            aim
        });
        for (from, expected) in [(0.5, Some("above")), (0.6, None)] {
            retained(&resolver, Desk::at(from), DIAL, &turned, |ui, _| {
                assert_eq!(ui.hint_of(DIAL).as_deref(), expected, "in {module}");
            });
        }
        let bare = immediate(&dial(module, ""), Desk::mid(), aim, &[], shown);
        for (value, pills) in [(0.5, 1), (0.7, 0)] {
            let drawn = immediate(&resolver, Desk::at(value), aim, &[], shown);
            assert_eq!(drawn, bare + pills, "at {value} in {module}");
        }
    }
}

#[kithara::test]
fn a_hint_that_empties_keeps_the_gesture_and_the_focus() {
    let reset = trigger("fixture.reset");
    for module in MODULES {
        let child = format!(
            r#"Pressable(id: "button", press: Command(id: "fixture.reset"), {TITLE}, button: (name: "Reset"), child: Spacer(id: "dial", size: Some((w: Fixed(40.0), h: Fixed(18.0)))))"#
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
const RESET_KNOB: &str = r#"Knob(id: "dial", read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.reset"))"#;
const SPACER: &str = r#"Spacer(id: "wide", size: Some((w: Fill, h: Fixed(40.0))))"#;

fn adaptive(module: &str, base: &str, wide: &str) -> MemResolver {
    let root = format!(
        r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Shrink)), base: {base}, steps: [(from: 180.0, node: {wide})])"#
    );
    documents(module, &root)
}

#[kithara::test]
fn resize_revokes_keyboard_input_to_the_hidden_branch() {
    let resolver = adaptive("app-bar", RESET_KNOB, SPACER);
    let acts = [Press, Release, HOME, WIDE, END, ENTER];
    let aim = retained(&resolver, Desk::mid(), DIAL, &acts, |ui, aim| {
        assert_wrote("retained app-bar", &ui.app().published, &[0.0]);
        aim
    });
    immediate(&resolver, Desk::mid(), aim, &CLICK, |host| {
        assert!(host.key_at(aim, iced::keyboard::Key::Named(Named::Home), Code::Home));
        let count = host.app().published.len();
        host.resize((240, 200));
        for (key, code) in [(Named::End, Code::End), (Named::Enter, Code::Enter)] {
            assert!(!host.key_at(aim, iced::keyboard::Key::Named(key), code));
        }
        assert_eq!(host.app().published.len(), count);
    });
}

const WIDE_DIAL: &str = r#"Knob(id: "dial", disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.show1"))"#;
const HEADER: &str = r#"Knob(id: "header", disabled: Model(id: "fixture.front1"), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.reset"))"#;
const UNBOUND_DIAL: &str =
    r#"Knob(id: "dial", read: Model(id: "fixture.dial"), reset: Command(id: "fixture.show1"))"#;
const UNBOUND_TAB: &str =
    r#"TabLarge(id: "dial", side: Left, label: "Mix", read: Model(id: "fixture.front1"))"#;
const UNBOUND_ROW: &str = r#"Row(id: "dial", write: Parameter(id: "fixture.dial"), children: [])"#;
const UNBOUND_MENU: &str = r#"Popover(id: "dial", open: Model(id: "fixture.front1"), align: Start, anchor: Spacer(id: "anchor"), content: Spacer(id: "content"))"#;

#[kithara::test]
#[case::reset(adaptive("app-bar", RESET_KNOB, WIDE_DIAL), DIAL)]
#[case::write(adaptive("app-bar", UNBOUND_DIAL, WIDE_DIAL), DIAL)]
#[case::header(with_chrome("page", HEADER, "Full"), "demo/header")]
#[case::tab(adaptive("page", UNBOUND_TAB, RESET_KNOB), DIAL)]
#[case::bar_tab(adaptive("app-bar", UNBOUND_TAB, RESET_KNOB), DIAL)]
#[case::row(adaptive("page", UNBOUND_ROW, RESET_KNOB), DIAL)]
#[case::bar_row(adaptive("app-bar", UNBOUND_ROW, RESET_KNOB), DIAL)]
#[case::menu(adaptive("page", UNBOUND_MENU, RESET_KNOB), DIAL)]
#[case::bar_menu(adaptive("app-bar", UNBOUND_MENU, RESET_KNOB), DIAL)]
fn conflicting_writes(#[case] doc: MemResolver, #[case] path: &str) {
    assert_conflicting_write(&doc, path);
}

#[kithara::test]
#[case(r#"Range(id: "r", read: Model(id: "fixture.range"))"#, "min")]
#[case(r#"Range(id: "r", read: Model(id: "fixture.range"))"#, "max")]
#[case(r#"Wave(id: "r", style: Hero)"#, "loop_start")]
#[case(r#"Wave(id: "r", style: Hero)"#, "loop_end")]
#[case(r#"Wave(id: "r", style: Hero)"#, "zoom")]
fn unbound_child_conflicts_with_knob(#[case] base: &str, #[case] child: &str) {
    let wide = r#"Include(id: "r", source: "child.kmodule.ron")"#;
    let mut resolver = adaptive("page", base, wide);
    resolver.insert(
        "child.kmodule.ron",
        &format!(r#"(schema: "kithara.module", version: 1, id: "child", chrome: Plain, root: Knob(id: "{child}", disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")))"#),
    );
    assert_conflicting_write(&resolver, &format!("demo/r/{child}"));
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
    let retained = Ui::new(Desk::mid(), config, WINDOW, 1.0);
    let immediate = compiled(resolver);
    assert!(
        matches!(retained, Err(RunError::Document(UiDocError::ConflictingWrite {path,..})) if path == expected)
    );
    assert!(matches!(immediate, Err(UiDocError::ConflictingWrite {path,..}) if path == expected));
}

#[kithara::test]
fn blur_clears_held_keys_and_rings() {
    let fields = r#"reset: Command(id: "fixture.reset")"#;
    let acts = [Press, Release, HoldEnter, Blur];
    for module in MODULES {
        assert_eq!(rings(&dial(module, fields), DIAL, &acts), [0; 2]);
    }
    for (host, events) in written(fields, Desk::mid, &[&acts[..], &[ENTER]].concat()) {
        assert_eq!(events, vec![trigger("fixture.reset"); 2], "{host}");
    }
}

const POSITIONS: &str = r#"Stage(id: "stage", size: Some((w: Fill, h: Fill)), children: [ Placed(id: "a", at: (8.0,12.0), child: Knob(id: "off", style: Small, disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"))), Placed(id: "b", at: (64.0,12.0), child: Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))), ])"#;

#[kithara::test]
#[case(
    "app-bar",
    r#"Row(size: (w: Fill, h: Fixed(48.0)), gap: 0.0, pad: 0.0, children: [ Row(id: "tempo", size: (w: Fixed(60.0), h: Fill), gap: 0.0, pad: 0.0, entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [ Spacer(id: "face", size: Some((w: Fill, h: Fill)))]),"#
)]
#[case(
    "page",
    r#"Row(id: "tempo", size: (w: Fill, h: Fixed(48.0)), gap: 0.0, pad: 0.0, entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [ Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fill))),"#
)]
fn knob_cancels_the_previous_entry(#[case] module: &str, #[case] row: &str) {
    let root = format!(
        r#"{row} Knob(id: "dial", style: Small, disabled: Model(id: "fixture.locked"), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))])"#
    );
    let resolver = documents(module, &root);
    let start = [Press, Release, Press, Release, Commit("128")];
    let turn = [Travel(44.0, 0.0), Press, Release, END, ENTER];
    for (tail, expected) in [
        (&[ENTER][..], 128.0),
        (&[Press, Release, ENTER], 128.0),
        (&turn, 1.0),
    ] {
        let acts = [&start[..], tail].concat();
        for (host, events) in published(module, &resolver, Desk::mid, "demo/face", &acts) {
            assert_wrote(&host, &events, &[expected]);
        }
    }
    let aim = retained(&resolver, Desk::mid(), "demo/face", &[], |_, at| at);
    immediate(&resolver, Desk::mid(), aim, &start, |host| {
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

const SPAN: &str = r#"Range(id: "span", size: (w: Fixed(100.0), h: Fixed(24.0)), read: Model(id: "fixture.range"), write: Parameter(id: "fixture.range"))"#;

fn stage(children: &str) -> MemResolver {
    let root =
        format!(r#"Stage(id: "stage", size: Some((w: Fill, h: Fill)), children: [{children}])"#);
    documents("page", &root)
}

const SMALL: &str = r#"Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#;
const GRAB: Act = Travel(-30.0, 0.0);

fn layer(axis: &str, child: &str) -> MemResolver {
    if axis == "Stage" {
        return stage(child);
    }
    let root = format!(
        r#"{axis}(id: "group", size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, write: Parameter(id: "fixture.dial"), children: [{child}])"#
    );
    documents("page", &root)
}

fn page(resolver: &MemResolver, path: &str, acts: &[Act]) -> [(String, Vec<UiEvent>); 2] {
    published("page", resolver, Desk::mid, path, acts)
}

const PICK: &str = r#"PresetSelector(id: "dial", size: Some((w: Fixed(110.0), h: Fixed(36.0))), write: Parameter(id: "ui.preset"))"#;
const SHIELD: &str = r#"Pressable(id: "switch", press: Command(id: "fixture.show1"), child: Spacer(id: "face", size: Some((w: Fixed(26.0), h: Fixed(26.0)))))"#;

fn write(key: &str, value: WriteValue) -> UiEvent {
    UiEvent::Write {
        key: key.into(),
        value,
    }
}

fn range(event: Option<&UiEvent>, low: f64, high: f64) -> bool {
    matches!(event, Some(UiEvent::Write {key,value:WriteValue::Range(a,b)})
        if key=="fixture.range" && (a-low).abs()<1.0e-5 && (b-high).abs()<1.0e-5)
}

#[kithara::test]
#[case(layer("Row", SPAN))]
#[case(layer("Column", SPAN))]
#[case(stage(&format!("{SMALL},{SPAN}")))]
fn range_owns_the_drag(#[case] doc: MemResolver) {
    let acts = [GRAB, Press, Travel(10.0, 4.0), Release];
    for (host, events) in page(&doc, "demo/span", &acts) {
        let [start, end] = events.as_slice() else {
            panic!("{host}: {events:?}")
        };
        assert!(range(Some(start), 0.2, 0.8), "{host}: {events:?}");
        assert!(range(Some(end), 0.3, 0.8), "{host}: {events:?}");
    }
}

fn swappable_range() -> MemResolver {
    let second = SPAN
        .replace("fixture.range", "fixture.span")
        .replace("id: \"span\"", "id: \"b\"");
    let root = format!(
        r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [ Optional(id: "hold", hidden: Model(id: "fixture.disabled"),child:{SPAN}), {second}])"#
    );
    documents("page", &root)
}

#[kithara::test]
#[case::removed("page", swappable_range(), &[GRAB, Press, Disable, Travel(10.0, 0.0), Release])]
#[case::resized("app-bar", adaptive("app-bar", SPAN, SPACER), &[GRAB, Press, WIDE, Release, Resize(WINDOW), Travel(10.0, 0.0)])]
fn hidden_range(#[case] module: &str, #[case] doc: MemResolver, #[case] acts: &[Act]) {
    for (host, events) in published(module, &doc, Desk::mid, "demo/span", acts) {
        assert_eq!(events.len(), 1, "{host}: {events:?}");
        assert!(range(events.last(), 0.2, 0.8), "{host}: {events:?}");
    }
}

#[kithara::test]
#[case(true, false)]
#[case(false, false)]
#[case(true, true)]
#[case(false, true)]
fn popover_releases_anchor_focus(#[case] inside: bool, #[case] spacer: bool) {
    let pick = r#"Pressable(id: "switch", press: Command(id: "fixture.show1"), button: (name: "Pick"), child: Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fixed(32.0)))))"#;
    let anchor = r#"Spacer(id: "anchor", size: Some((w: Fixed(20.0), h: Fixed(20.0))))"#;
    let (anchor, tail) = if spacer { (anchor, KNOB) } else { (KNOB, "") };
    let menu = format!(
        r#"Popover(id: "menu", open: Model(id: "fixture.locked"), align: Start, anchor: {anchor}, content: {pick}), {tail}"#
    );
    for module in MODULES {
        let resolver = row(module, 0.0, 10.0, &menu);
        let keys = [Press, Release, END, HOME];
        for (host, events) in published(module, &resolver, Desk::mid, DIAL, &keys) {
            assert_wrote(&host, &events, &[1.0]);
        }
        let start = &keys[..3];
        let to = retained(&resolver, Desk::mid(), DIAL, start, |ui, at| {
            ui.frame(Duration::ZERO);
            let face = centre(ui.rect_of("demo/face").expect("open popover"));
            if inside {
                toward(at, face)
            } else {
                Travel(75.0, 0.0)
            }
        });
        let acts = [start, &[to, Press, Release, HOME]].concat();
        for (host, events) in published(module, &resolver, Desk::mid, DIAL, &acts) {
            assert_wrote(&host, &events[..1], &[1.0]);
            let expected = inside.then(|| trigger("fixture.show1"));
            assert_eq!(&events[1..], expected.as_slice(), "{host}");
        }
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
    let up = retained(&resolver, Desk::mid(), DIAL, &[], |_, at| at.y - 10.0);
    let acts = [Press, Release, HOME, Travel(0.0, up), Press, Release, END];
    for (host, events) in page(&resolver, DIAL, &acts) {
        assert_wrote(&host, &events, &[0.0]);
    }
}

#[kithara::test]
fn a_view_popover_touch_outside_closes_without_the_tab() {
    let resolver = documents(
        "page",
        r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [ Popover(id: "menu", open: View(id: "menu"), dismiss: OnTapOutside, align: Start, anchor: Pressable(id: "burger", press: View(id: "menu"), child: Spacer(id: "icon", size: Some((w: Fixed(20.0), h: Fixed(20.0))))), content: Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fixed(32.0))))), TabLarge(id: "tab", side: Left, label: "WAVES", read: Model(id: "fixture.front0"), write: Command(id: "fixture.show0")), ])"#,
    );
    let acts = retained(&resolver, Desk::mid(), "demo/icon", &CLICK, |ui, icon| {
        ui.frame(Duration::ZERO);
        let tab = centre(ui.rect_of(TAB).expect("the tab stands"));
        vec![Press, Release, toward(icon, tab), Touch]
    });
    let (kept, aim) = retained(&resolver, Desk::mid(), "demo/icon", &acts, |ui, at| {
        assert!(!ui.view().flag("demo/menu"));
        (ui.app().published.clone(), at)
    });

    let rebuilt = immediate(&resolver, Desk::mid(), aim, &acts, |host| {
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

const BUTTON: &str = r#"Pressable(id: "switch", press: Command(id: "fixture.show0"), button: (name: "Switch"), child: Button(id: "tab", label: "Tab", write: Command(id: "fixture.show1")))"#;
const COVERED: &str = r#"Stage(id: "stage", size: Some((w: Fill, h: Fill)), children: [{dial}, Row(id: "tempo", size: (w: Fill, h: Fill), background: BgFooter, write: Parameter(id: "fixture.gain"), children: [Spacer(id: "face", size: Some((w: Fill, h: Fill)))])])"#;
const PADDING: &str = r#"Row(id: "tempo", size: (w: Fill, h: Fill), gap: 0.0, pad: 40.0, write: Parameter(id: "fixture.gain"), children: [{dial}])"#;

const SPACED: &str = r#"Spacer(id: "void", size: Some((w: Fixed(0.0), h: Fixed(26.0)))),{SMALL},Knob(id: "b", style: Small, read: Model(id: "fixture.gain"), write: Parameter(id: "fixture.gain"))"#;

#[kithara::test]
#[case(true)]
#[case(false)]
fn absent_tab_cannot_activate(#[case] absent: bool) {
    let resolver = documents("page", super::rail::RAIL);
    let desk = || Desk {
        gone: Cell::new(absent),
        ..Desk::mid()
    };
    let acts = [Press, Release, Hide, ENTER, Press, Release];
    for (host, events) in published("page", &resolver, desk, "demo/tab2", &acts) {
        let expected = (!absent).then(|| trigger("fixture.show2"));
        assert_eq!(events, expected.as_slice(), "{host}");
    }
}

const HALF: Act = Travel(0.0, 7.0);
const OFF: &str = r#"Knob(id: "dial", disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#;
const SWITCH: &str = r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Fixed(60.0))), base: Row(size: (w: Fill, h: Fixed(60.0)), gap: 0.0, pad: 0.0, children: [ TabLarge(id: "dial", side: Left, label: "Mix", read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1"))]), steps: [(from: 180.0, node: Knob(id: "dial", read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")))])"#;
const PLACED: &str = r#"Placed(id: "a", at: (8.0,12.0), child: Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))), Placed(id: "b", at: (64.0,12.0), child: TabLarge(id: "tab", side: Left, label: "Mix", read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1")))"#;
const REVEAL: &str = r#"Row(id: "bar", measure: Width, size: (w: Fill, h: Fixed(42.0)), pad: 0.0, gap: 0.0, children: [ Reveal(from: 100.0, child: Pressable(id: "switch", press: Command(id: "fixture.show1"), button: (name: "Switch"), child: Row(pad: 0.0, gap: 0.0, children: [ Spacer(id: "face", size: Some((w: Fixed(40.0), h: Fixed(18.0)))), ]))), ])"#;
const PAIR: &str = r#"Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"), disabled: Model(id: "fixture.locked")), Knob(id: "beside", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#;

const VOID_STAGE: &str = r#"Placed(id: "a", at: (8.0,12.0), child: Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))), Placed(id: "b", at: (64.0,12.0), child: Knob(id: "other", style: Small, read: Model(id: "fixture.gain"), write: Parameter(id: "fixture.gain"))), Spacer(id: "void", size: Some((w: Fixed(0.0), h: Fixed(26.0))))"#;
const HIDDEN_MENU: &str = r#"Row(measure: Width, size: (w: Fill, h: Fill), children: [Reveal(from: 400.0, child: Popover(id: "menu", open: Model(id: "fixture.front0"), align: Start, anchor: Spacer(id: "anchor", size: Some((w: Fixed(20.0), h: Fixed(20.0)))), content: Spacer(id: "face"))), {dial}])"#;
const MODAL_ENTRY: &str = r#"Row(id: "tempo", size: (w: Fill, h: Fixed(48.0)), entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fill))), Modal(id: "settings", open: Model(id: "fixture.disabled"), close: Command(id: "fixture.show1"), content: Spacer(id: "body", size: Some((w: Fixed(50.0), h: Fixed(40.0)))))])"#;

const ENTRY: &str = r#"Row(id: "tempo", size: (w: Fill, h: Fill), entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [Spacer(id: "field", size: Some((w: Fill, h: Fill)))])"#;

fn placement() -> UiEvent {
    write("fixture.at", WriteValue::Point(Pt { x: 5.0, y: 6.0 }))
}

const GRIP: &str = r#"Placed(id: "grip", at: (0.0, 0.0), read: Model(id: "fixture.at"), write: Parameter(id: "fixture.at"), child: Spacer(id: "box", size: Some((w: Fixed(26.0), h: Fixed(26.0)))))"#;
const TABS: &str = r#"Segmented(id: "tabs", items: ["A", "B"], read: Model(id: "fixture.gain"))"#;

#[kithara::test]
#[case::modal_drag("page", documents("page", &MODAL_ENTRY.replace(r#"Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fill)))"#, SMALL)), DIAL, &[Press, Disable, Release, Act::Enable, TURN], &[])]
#[case::blur_drag("page", dial("page", ""), DIAL, &[Press, Blur, TURN], &[])]
#[case::segments("page", stage(&format!("{SMALL}, {TABS}")), DIAL, &[Wheel], &[])]
#[case::secondary_drag("page", stage(&format!("{SMALL}, {SHIELD}")), DIAL, &[Act::Secondary, TURN], &[])]
#[case::placed_drag("page", stage(&format!("{SMALL}, {GRIP}")), DIAL, &[Press, Travel(5.0, -6.0), Release], &[placement(), placement()])]
#[case::hidden_editor("page", documents("page", &HIDDEN_MENU.replace("fixture.front0", "fixture.disabled").replace("{dial}", ENTRY)), "demo/field", &[Press, Release, Press, Release, Commit("128"), Disable, ENTER], &[write("fixture.dial", WriteValue::Scalar(128.0))])]
#[case::hidden_open("page", documents("page", &HIDDEN_MENU.replace("{dial}", SMALL).replace("fixture.front0", "fixture.disabled")), DIAL, &[Press, Release, Disable, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::void_stage_first("page", stage(VOID_STAGE), DIAL, &[Wheel], &[write("fixture.dial", WriteValue::Scalar(f64::from(0.52_f32)))])]
#[case::void_stage_second("page", stage(VOID_STAGE), "demo/other", &[Wheel], &[write("fixture.gain", WriteValue::Scalar(f64::from(0.52_f32)))])]
#[case::foreground_wheel("page", stage(&format!("{SMALL}, {SHIELD}")), DIAL, &[Wheel], &[])]
#[case::hidden_menu("page", documents("page", &HIDDEN_MENU.replace("{dial}", SMALL)), DIAL, &[Press, Release, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::modal_entry("page", documents("page", MODAL_ENTRY), "demo/face", &[Press, Release, Press, Release, Commit("128"), Disable, ENTER, ESC], &[trigger("fixture.show1")])]
#[case::covered_page("page", documents("page", &COVERED.replace("{dial}", SMALL)), DIAL, &[Wheel], &[write("fixture.gain", WriteValue::Step(1.0))])]
#[case::covered_app_bar("app-bar", documents("app-bar", &COVERED.replace("{dial}", SMALL)), DIAL, &[Wheel], &[write("fixture.gain", WriteValue::Step(1.0))])]
#[case::padding_page("page", documents("page", &PADDING.replace("{dial}", SMALL)), DIAL, &[Press, Release, GRAB, Press, TURN, Release, END], &[write("fixture.gain", WriteValue::Step(3.5))])]
#[case::padding_app_bar("app-bar", documents("app-bar", &PADDING.replace("{dial}", SMALL)), DIAL, &[Press, Release, GRAB, Press, TURN, Release, END], &[write("fixture.gain", WriteValue::Step(3.5))])]
#[case::leaf_page("page", row("page", 0.0, 10.0, BUTTON), TAB, &[Press, Release, ENTER], &[trigger("fixture.show1")])]
#[case::leaf_bar("app-bar", row("app-bar", 0.0, 10.0, BUTTON), TAB, &[Press, Release, ENTER], &[trigger("fixture.show1")])]
#[case::stage_disabled("app-bar", documents("app-bar", POSITIONS), "demo/off", &[Press, Release, END], &[])]
#[case::stage_enabled("app-bar", documents("app-bar", POSITIONS), DIAL, &[Press, Release, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::zero_width_first("page", layer("Row", &SPACED.replace("{SMALL}", SMALL)), DIAL, &[Press, Release, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::zero_width_second("page", layer("Row", &SPACED.replace("{SMALL}", SMALL)), "demo/b", &[Press, Release, END], &[write("fixture.gain", WriteValue::Scalar(1.0))])]
#[case::foreground_button("page", stage(&format!("{SMALL}, {SHIELD}")), DIAL, &[Press, Release, END], &[trigger("fixture.show1")])]
#[case::foreground_knob("page", stage(&format!("{SHIELD}, {SMALL}")), DIAL, &[Press, Release, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::preset_row("page", layer("Row", PICK), DIAL, &[Travel(24.0, 0.0), Press, Release], &[write("ui.preset", WriteValue::Text(builtin::PLAYER_PRESET.into()))])]
#[case::preset_column("page", layer("Column", PICK), DIAL, &[Travel(24.0, 0.0), Press, Release], &[write("ui.preset", WriteValue::Text(builtin::PLAYER_PRESET.into()))])]
#[case::preset_stage("page", layer("Stage", PICK), DIAL, &[Travel(24.0, 0.0), Press, Release], &[write("ui.preset", WriteValue::Text(builtin::PLAYER_PRESET.into()))])]
#[case::resize_does_not_transfer_tab_focus_to_a_knob("app-bar", documents("app-bar", SWITCH), DIAL, &[Press, Release, WIDE, END], &[trigger("fixture.show1")])]
#[case::stage_moves_focus_to_the_pressed_tab("page", stage(PLACED), DIAL, &[Press, Release, Travel(56.0, 0.0), Press, Release, END], &[trigger("fixture.show1")])]
#[case::a_nested_knob_consumes_its_reset_press("page", row("page", 0.0, 10.0, &format!(r#"Pressable(id: "switch", press: Command(id: "fixture.show0"), child: {RESET_KNOB})"#)), DIAL, &[Press, Release, Press, Release], &[trigger("fixture.reset")])]
#[case::a_hidden_reveal_button_loses_keyboard_focus("app-bar", documents("app-bar", REVEAL), "demo/face", &[Press, Release, ENTER, Resize((80, 200)), ENTER, SPACE], &[trigger("fixture.show1"), trigger("fixture.show1")])]
#[case::a_disabled_branch_rejects_input_for_a_shared_id("app-bar", adaptive("app-bar", KNOB, OFF), DIAL, &[Press, Release, WIDE, END, Press, HALF, Release], &[])]
#[case::missing_value_revokes_input("page", dial("page", ""), DIAL, &[Press, Release, Hide, END, Wheel], &[])]
fn activation(
    #[case] module: &str,
    #[case] doc: MemResolver,
    #[case] path: &str,
    #[case] acts: &[Act],
    #[case] expected: &[UiEvent],
) {
    for (host, events) in published(module, &doc, Desk::mid, path, acts) {
        assert_eq!(events, expected, "{host}");
    }
}
