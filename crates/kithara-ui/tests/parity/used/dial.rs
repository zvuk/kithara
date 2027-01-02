use std::{cell::Cell, sync::LazyLock};

use iced::{
    keyboard::{
        Key::{Character, Named as NamedKey},
        Modifiers as IcedModifiers,
        key::{Code, Named},
    },
    mouse::{
        self,
        Button::Right,
        Cursor,
        Event::{ButtonPressed, ButtonReleased},
    },
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, RunError, Ui},
    backends::paint_color,
    builtin,
    draw::{Pt, Rect},
    error::UiDocError,
    ids::SourceUri,
    interact::{
        Input, InputMethod, Key, MOUSE, Modifiers, PointerButton, PointerId, PointerInput,
        PointerPhase,
    },
    registry::{
        EndpointCategory::{Command, Model, Parameter},
        EndpointDesc, MapEndpoints, ValueKind,
    },
    render::{ReadValue, Reads, ScalarRange, Skin, UiEvent, WriteValue},
    skin::{ColorRole, parse_skin_over},
    source::MemResolver,
};
use num_traits::cast::AsPrimitive;

use self::Act::{
    Blur, Commit, Disable, Hide, HoldEnter, Press, Release, Resize, Shift, Touch, Travel, Wheel,
};
use super::{
    modal::{centre, chrome_page, compile_page},
    press::trigger,
    rail::{entry_rows, nested_tab, step_surface},
};
use crate::immediate::Immediate;

pub(super) const WINDOW: (u32, u32) = (120, 200);
pub(super) const WIDE: Act = Resize((240, 200));
const TURN: Act = Travel(0.0, 14.0);
pub(super) const DIAL: &str = "demo/dial";
pub(super) const MASTER: &str = r#"TabLarge(id: "tab", side: Left, label: "MASTER", read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1"))"#;
const TAB: &str = "demo/tab";
pub(super) const MODULES: [&str; 2] = ["page", "app-bar"];
pub(super) const DOWN: Act = Act::Key(Key::ArrowDown, Named::ArrowDown, Code::ArrowDown);
const KEYS: &[Act] = &[
    UP, RIGHT, DOWN, LEFT, HOME, DOWN, UP, END, UP, ENTER, UP, SPACE,
];
const TITLE: &str = r#"hint: Model(id: "fixture.title")"#;
pub(super) const UP: Act = Act::Key(Key::ArrowUp, Named::ArrowUp, Code::ArrowUp);
pub(super) const LEFT: Act = Act::Key(Key::ArrowLeft, Named::ArrowLeft, Code::ArrowLeft);
const RIGHT: Act = Act::Key(Key::ArrowRight, Named::ArrowRight, Code::ArrowRight);
pub(super) const HOME: Act = Act::Key(Key::Home, Named::Home, Code::Home);
pub(super) const ESC: Act = Act::Key(Key::Escape, Named::Escape, Code::Escape);
pub(super) const END: Act = Act::Key(Key::End, Named::End, Code::End);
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
    Zero,
    Disable,
    Enable,
    Secondary,
    RightUp,
    MiddleDown,
    MiddleUp,
    RightAgain,
    Unnamed,
    Hide,
    Touch,
    Finger(PointerPhase, f32),
}

pub(super) const CLICK: [Act; 2] = [Press, Release];

#[derive(Clone)]
pub(super) struct Desk {
    value: f64,
    answer: Option<f64>,
    disabled: Cell<bool>,
    gone: Cell<bool>,
    pub(super) front: usize,
    skin: &'static Skin,
    pub(super) published: Vec<UiEvent>,
}

impl Desk {
    pub(super) fn at(value: f64) -> Self {
        Self {
            value,
            answer: None,
            disabled: Cell::default(),
            gone: Cell::default(),
            front: 0,
            skin: builtin::skin(),
            published: Vec::new(),
        }
    }

    pub(super) fn styled(value: f64) -> Self {
        static SKIN: LazyLock<Skin> = LazyLock::new(|| {
            let origin = SourceUri("dial.kskin.ron".to_owned());
            let patch = r#"(schema: "kithara.skin", version: 1, id: "dial",
            overrides: {"demo/dial": (bipolar_knob: (step: 0.25),
                dual_ring_knob: (inner_disc_ratio: 0.9))})"#;
            let doc = parse_skin_over(builtin::skin_doc(), patch, &origin)
                .expect("the dial fixture must contain a valid skin override");
            Skin::resolve(doc, builtin::text_doc(), &origin, &builtin::resolver())
                .expect("the dial skin must resolve with the built-in assets")
        });
        Self {
            skin: &SKIN,
            ..Self::at(value)
        }
    }
}

impl Reads for Desk {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "ui.preset" => Some(ReadValue::Text(builtin::MICRO_PRESET)),
            "fixture.range" => Some(ReadValue::Range(ScalarRange { min: 0.2, max: 0.8 })),
            "fixture.span" => Some(ReadValue::Range(ScalarRange {
                min: if self.gone.get() { 0.1 } else { 0.4 },
                max: if self.gone.get() { 0.9 } else { 0.6 },
            })),
            "fixture.point" => Some(ReadValue::Range(ScalarRange { min: 0.5, max: 0.5 })),
            "fixture.gain" => Some(ReadValue::Scalar(0.5)),
            "fixture.dial" => (!self.gone.get()).then_some(ReadValue::Scalar(self.value)),
            "fixture.disabled" => Some(ReadValue::Bool(self.disabled.get())),
            "fixture.locked" => Some(ReadValue::Bool(self.value > 0.65)),
            "fixture.mode" => Some(ReadValue::Scalar(self.front.as_())),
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
        "page.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        self.skin
    }

    fn update(&mut self, event: UiEvent) {
        if let UiEvent::Write { key, value } = &event {
            match (key.as_str(), value) {
                ("fixture.dial", WriteValue::Scalar(value)) => {
                    self.value = self.answer.unwrap_or(*value);
                }
                ("fixture.reset", WriteValue::Trigger) => self.value = 0.975,
                ("fixture.mode", WriteValue::Index(mode)) => self.front = *mode,
                ("fixture.show0", WriteValue::Trigger) => self.front = 0,
                ("fixture.show1", WriteValue::Trigger) => self.front = 1,
                ("fixture.show2", WriteValue::Trigger) => self.front = 2,
                _ => {}
            }
        }
        self.published.push(event);
    }
}

pub(super) fn endpoints() -> MapEndpoints {
    let mut endpoints = MapEndpoints::default();
    let mut add = |cat, id: &str, kind| endpoints.insert(cat, id, EndpointDesc::new(kind));
    for cat in [Model, Parameter] {
        add(cat, "fixture.at", ValueKind::Point);
        add(cat, "fixture.range", ValueKind::Range);
        add(cat, "fixture.span", ValueKind::Range);
        add(cat, "fixture.point", ValueKind::Range);
        add(cat, "fixture.gain", ValueKind::Scalar);
        add(cat, "fixture.dial", ValueKind::Scalar);
    }
    for name in ["disabled", "locked", "front0", "front1", "front2"] {
        add(Model, &format!("fixture.{name}"), ValueKind::Bool);
    }
    for name in ["reset", "show0", "show1", "show2"] {
        add(Command, &format!("fixture.{name}"), ValueKind::Trigger);
    }
    add(Model, "fixture.mode", ValueKind::Scalar);
    add(Command, "fixture.mode", ValueKind::Index);
    add(Command, "fixture.select", ValueKind::Index);
    add(Model, "fixture.title", ValueKind::Text);
    add(Parameter, "ui.preset", ValueKind::Text);
    endpoints
}

pub(super) fn row(module: &str, gap: f32, pad: f32, children: &str) -> MemResolver {
    let size = "size: (w: Fill, h: Fill)";
    let root = format!("Row({size}, gap: {gap:?}, pad: {pad:?}, children: [{children}])");
    documents(module, &root)
}

fn dial(module: &str, fields: &str) -> MemResolver {
    let spec = r#"Knob(id: "dial", read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"), {fields})"#;
    row(module, 0.0, 40.0, &spec.replace("{fields}", fields))
}

pub(super) fn documents(module: &str, root: &str) -> MemResolver {
    chrome_page(module, root, false, "Plain")
}

fn toward(origin: Pt, to: Pt) -> Act {
    Travel(to.x - origin.x, origin.y - to.y)
}

pub(super) fn config<'a>(endpoints: &'a MapEndpoints, resolver: &'a MemResolver) -> Config<'a> {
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
    let mut ui = Ui::new(desk, config(&endpoints, resolver), WINDOW, 1.0).expect("desk");
    let aim = centre(ui.rect_of(path).expect("the control must be laid out"));
    let mut at = aim;
    for act in [Travel(0.0, 0.0)].iter().chain(acts) {
        play(&mut ui, &mut at, *act);
        ui.scene().expect("the window draws after each act");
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
    let button = match act {
        Act::Secondary | Act::RightUp => Some(PointerButton::Secondary),
        Act::MiddleDown | Act::MiddleUp => Some(PointerButton::Auxiliary),
        _ => None,
    };
    let point = |id, phase, at| Input::Pointer(PointerInput::new(id, button, phase, Some(at), 1));
    match act {
        Commit(text) => {
            let _ = ui.input(Input::InputMethod(InputMethod::Commit(text)));
        }
        Blur => ui.blur(),
        HoldEnter => {
            let _ = ui.input(down(Key::Enter));
        }
        Resize(size) => ui.resize(size, 1.0),
        Press | Act::Secondary | Act::MiddleDown => {
            let _ = ui.input(point(MOUSE, PointerPhase::Down, *at));
        }
        Travel(across, up) => {
            *at = super::rack::pt(at.x + across, at.y - up);
            ui.input(point(MOUSE, PointerPhase::Move, *at));
        }
        Release | Act::RightUp | Act::MiddleUp => {
            let _ = ui.input(point(MOUSE, PointerPhase::Up, *at));
        }
        Wheel => {
            let _ = ui.input(Input::Wheel(kithara_ui::interact::Scroll::lines(-1.0)));
        }
        Shift(held) => {
            let _ = ui.input(Input::ModifiersChanged(Modifiers::new(
                false, false, false, held,
            )));
        }
        Act::Key(key, ..) => {
            ui.input(down(key));
            ui.input(Input::KeyReleased { key, modifiers });
        }
        Act::Zero => {
            let key = Key::character("0", None);
            ui.input(Input::KeyPressed {
                key,
                modifiers,
                text: Some("0"),
            });
            ui.input(Input::KeyReleased { key, modifiers });
        }
        Disable | Act::Enable | Hide => {
            match act {
                Hide => ui.app().gone.set(true),
                _ => ui.app().disabled.set(matches!(act, Disable)),
            }
            ui.frame(Duration::ZERO);
        }
        Act::RightAgain | Act::Unnamed => {
            let (button, clicks) = match act {
                Act::Unnamed => (PointerButton::Other(6), 1),
                _ => (PointerButton::Secondary, 2),
            };
            for phase in [PointerPhase::Down, PointerPhase::Up] {
                let input = PointerInput::new(MOUSE, Some(button), phase, Some(*at), clicks);
                ui.input(Input::Pointer(input));
            }
        }
        Act::Finger(phase, up) => {
            at.y -= up;
            ui.input(point(PointerId::finger(0), phase, *at));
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
    let ui = compile_page(resolver, &endpoints()).expect("the desk must compile");
    let skin = desk.skin;
    let mut host = Immediate::mount(desk, &ui, skin, WINDOW);
    let mut at = aim;
    host.hover_at(at);
    for act in acts {
        match *act {
            Commit(text) => host.commit_at(at, text),
            Blur => host.window_at(at, iced::window::Event::Unfocused),
            HoldEnter => host.key_down_at(at, NamedKey(Named::Enter), Code::Enter),
            Resize(size) => {
                host.resize(size);
                false
            }
            Press => host.press_at(at),
            Travel(across, up) => {
                at = super::rack::pt(at.x + across, at.y - up);
                host.hover_at(at)
            }
            Release => host.release_at(at),
            Wheel => host.wheel_at(at, -1.0),
            Shift(true) => host.modifiers_at(at, IcedModifiers::SHIFT),
            Shift(false) => host.modifiers_at(at, IcedModifiers::empty()),
            Act::Key(_, named, code) => host.key_at(at, NamedKey(named), code),
            Act::Zero => host.key_at(at, Character("0".into()), Code::Digit0),
            Act::RightUp => host.play(at.into(), &iced::Event::Mouse(ButtonReleased(Right))),
            Act::Secondary => host.play(at.into(), &iced::Event::Mouse(ButtonPressed(Right))),
            Act::MiddleUp => host.play(
                at.into(),
                &iced::Event::Mouse(ButtonReleased(mouse::Button::Middle)),
            ),
            Act::MiddleDown => host.play(
                at.into(),
                &iced::Event::Mouse(ButtonPressed(mouse::Button::Middle)),
            ),
            Act::RightAgain | Act::Unnamed => {
                let button = if matches!(act, Act::Unnamed) {
                    mouse::Button::Other(6)
                } else {
                    Right
                };
                [ButtonPressed(button), ButtonReleased(button)]
                    .into_iter()
                    .fold(false, |took, event| {
                        host.play(at.into(), &iced::Event::Mouse(event)) | took
                    })
            }
            Disable | Act::Enable => host.app().disabled.replace(matches!(act, Disable)),
            Hide => host.app().gone.replace(true),
            Act::Finger(phase, up) => {
                at.y -= up;
                host.finger_at(0, phase, at)
            }
            Touch => host.touch_at(at),
        };
    }
    check(&mut host)
}

type Events = [(&'static str, Vec<UiEvent>); 2];

pub(super) fn published(resolver: &MemResolver, desk: Desk, path: &str, acts: &[Act]) -> Events {
    let (kept, aim) = retained(resolver, desk.clone(), path, acts, |ui, aim| {
        (ui.app().published.clone(), aim)
    });
    let rebuilt = immediate(resolver, desk, aim, acts, |h| h.app().published.clone());
    [("retained", kept), ("immediate", rebuilt)]
}

pub(super) fn painted(
    resolver: &MemResolver,
    path: &str,
    acts: &[Act],
    inks: [ColorRole; 2],
) -> [Vec<ColorRole>; 2] {
    let palette = &builtin::skin().palette;
    let (kept, aim) = retained(resolver, Desk::at(0.5), path, acts, |ui, aim| {
        let word = |ink| paint_color(palette[ink]).premultiply().to_rgba8().to_u32();
        let scene = ui.scene().expect("the retained host draws");
        let drawn = scene.encoding().draw_data.iter();
        let kept = drawn.filter_map(|drawn| inks.into_iter().find(|ink| word(*ink) == *drawn));
        (kept.collect(), aim)
    });
    let at = acts.iter().fold(aim, |at, act| match *act {
        Travel(across, up) => super::rack::pt(at.x + across, at.y - up),
        _ => at,
    });
    let rebuilt = immediate(resolver, Desk::at(0.5), aim, acts, |host| {
        let drawn = host.quads_at(Cursor::Available(at.into())).into_iter();
        let find = |drawn| {
            inks.into_iter()
                .find(|ink| iced::Background::Color(palette[*ink].into()) == drawn)
        };
        drawn.filter_map(|(.., drawn)| find(drawn)).collect()
    });
    [kept, rebuilt]
}

pub(super) fn rings(resolver: &MemResolver, path: &str, acts: &[Act]) -> [usize; 2] {
    let ink = builtin::skin().palette[ColorRole::AccentStrong];
    let (kept, control) = retained(resolver, Desk::at(0.5), path, acts, |ui, _| {
        (kept_rings(ui), ui.rect_of(path).expect("control"))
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
#[case::clipped_capture(|m| documents(m, r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [Scroll(id: "scroll", size: (w: Fill, h: Fixed(48.0)), child: Stage(id: "stage", size: Some((w: Fill, h: Fixed(160.0))), children: [Placed(id: "a", at: (24.0,8.0), child: Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))), Placed(id: "b", at: (24.0,72.0), child: Knob(id: "other", style: Small, read: Model(id: "fixture.gain"), write: Parameter(id: "fixture.gain"))) ]))])"#), 0.0, None, &[Press, Travel(0.0,-64.0), Act::Secondary, Act::RightUp, Release, END], &[])]
#[case::blur_clears_shift(|module| dial(module, ""), 0.5, None, &[Shift(true), Blur, Press, TURN, Release], &[0.6])]
#[case::a_hidden_branch_releases_the_leaf_drag(|module| adaptive(module, KNOB, SPACER), 0.5, None, &[Press, HALF, WIDE, Release, Resize(WINDOW), HALF], &[0.55])]
#[case::a_dial_that_turns_inert_lets_go_of_the_hand_and_the_keys(|module| row(module, 8.0, 10.0, r#"Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"), disabled: Model(id: "fixture.locked")), Knob(id: "beside", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#), 0.5, None, &[Press, TURN, TURN, TURN, Travel(34.0, -42.0), Wheel, Release, UP], &[0.6, 0.7, 0.72])]
#[case::nested_knob_owns_the_wheel(|module| documents(module, &format!(r#"Row(id: "tempo", size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, write: Parameter(id: "fixture.dial"), children: [{KNOB}])"#)), 0.5, None, &[Wheel], &[0.52])]
#[case::shift_during_drag(|m| dial(m, ""), 0.5, None, &[Press, TURN, Shift(true), TURN, Shift(false), TURN, Release], &[0.6, 0.625, 0.725])]
#[case::held_shift(|m| dial(m, ""), 0.5, None, &[Shift(true), Press, TURN], &[0.525])]
#[case::released_shift(|m| dial(m, ""), 0.5, None, &[Shift(true), Press, Release, Travel(40.0, 60.0), Press, Release, Shift(false), Travel(-32.0, -60.0), Press, TURN], &[0.6])]
#[case::refused(|m| dial(m, ""), 0.2, Some(0.2), &[Press, TURN, Release, Travel(8.0, -14.0), Press, TURN, Release], &[0.3, 0.3])]
#[case::replaced(|m| dial(m, ""), 0.2, Some(0.7), &[Press, TURN, Release, Travel(8.0, -14.0), Press, TURN, Release], &[0.3, 0.8])]
#[case::focused(|m| dial(m, ""), 0.6, None, &[&CLICK[..], KEYS].concat(), &[0.62, 0.64, 0.62, 0.6, 0.0, 0.02, 1.0, 0.5, 0.52, 0.5])]
#[case::unfocused(|m| dial(m, ""), 0.6, None, KEYS, &[])]
#[case::hint_clears(|m| dial(m, TITLE), 0.62, None, &[Press, HALF, HALF, Release, UP], &[0.67, 0.72, 0.74])]
fn dial_values(
    #[case] build: fn(&str) -> MemResolver,
    #[case] value: f64,
    #[case] answer: Option<f64>,
    #[case] acts: &[Act],
    #[case] expected: &[f64],
) {
    for module in MODULES {
        let mut desk = Desk::at(value);
        desk.answer = answer;
        for (host, events) in published(&build(module), desk, DIAL, acts) {
            assert_wrote(host, &events, expected);
        }
    }
}

#[kithara::test]
#[case::shown(&format!(r#"Optional(id: "shut", hidden: Model(id: "fixture.front0"), child: {SMALL})"#))]
#[case::in_a_popover(&format!(r#"Popover(id: "menu", open: Model(id: "fixture.front1"), align: Start, anchor: Spacer(id: "anchor", size: Some((w: Fixed(20.0), h: Fixed(20.0)))), content: {SMALL})"#))]
fn a_dial_learns_the_shift_that_was_down_before_it_answered(#[case] dial: &str) {
    for module in MODULES {
        let children = format!("{MASTER}, {dial}");
        let resolver = row(module, 8.0, 10.0, &children);
        let acts = shift_before(&resolver, DIAL);
        for (host, events) in published(&resolver, Desk::at(0.2), TAB, &acts) {
            assert_wrote(host, &events[1..], &[0.225]);
        }
    }
}

#[kithara::test]
fn a_dial_of_another_page_learns_the_shift_that_was_down_before_it_stood() {
    for module in MODULES {
        let tab = r#"TabLarge(id: "tab", side: Left, label: "MASTER", read: Page(id: "/page", name: "back"), write: Page(id: "/page", name: "back"))"#;
        let mut resolver = row(module, 0.0, 10.0, tab);
        resolver.insert(
            "page.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "desk", root: Tabs(state: "/page", initial: "front", pages: { "front": Module(instance: "demo", source: "page.kmodule.ron", size: (w: Fill, h: Fill)), "back": Module(instance: "back", source: "back.kmodule.ron", size: (w: Fill, h: Fill)), }))"#,
        );
        resolver.insert(
            "back.kmodule.ron",
            &format!(r#"(schema: "kithara.module", version: 1, id: "{module}", chrome: Plain, root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 40.0, children: [ Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")), ]))"#),
        );
        let acts = shift_before(&resolver, "back/dial");
        retained(&resolver, Desk::at(0.2), TAB, &acts, |ui, _| {
            assert_wrote(module, &ui.app().published, &[0.225]);
        });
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
#[case::blur(RESET_KNOB, &[Press, Release, HoldEnter, Blur, ENTER], 2)]
#[case::double_click(RESET_KNOB, &[Press, Release, Press, Release], 1)]
#[case::enter(RESET_KNOB, &[Press, Release, ENTER], 1)]
#[case::space(RESET_KNOB, &[Press, Release, SPACE], 1)]
#[case::empty_hint(r#"Pressable(id: "button", press: Command(id: "fixture.reset"), hint: Model(id: "fixture.title"), button: (name: "Reset"), child: Spacer(id: "dial", size: Some((w: Fixed(40.0), h: Fixed(18.0)))))"#, &[Press, Release, ENTER], 2)]
fn reset_commands(#[case] child: &str, #[case] acts: &[Act], #[case] count: usize) {
    for module in MODULES {
        let pad = if child == RESET_KNOB { 40.0 } else { 10.0 };
        let doc = row(module, 0.0, pad, child);
        let mut desk = Desk::at(0.2);
        if matches!(acts, [.., Blur, _]) {
            desk = Desk::at(0.5);
            assert_eq!(rings(&doc, DIAL, &acts[..acts.len() - 1]), [0; 2]);
        }
        for (host, events) in published(&doc, desk, DIAL, acts) {
            assert_eq!(events, vec![trigger("fixture.reset"); count], "{host}");
        }
    }
}

#[kithara::test]
fn a_disabled_dial_writes_nothing() {
    let fields = r#"disabled: Model(id: "fixture.disabled"), reset: Command(id: "fixture.reset")"#;
    let turn = [Wheel, Press, TURN, Release];
    let acts = [&turn[..], &CLICK, &CLICK, &[UP, ENTER]].concat();
    for m in MODULES {
        for disabled in [true, false] {
            let desk = Desk::at(0.5);
            desk.disabled.set(disabled);
            for (host, events) in published(&dial(m, fields), desk, DIAL, &acts) {
                assert_eq!(events.is_empty(), disabled, "{host}: {events:?}");
            }
        }
    }
}

#[kithara::test]
#[case::click(None, &CLICK, 0)]
#[case::key(None, &[Press, Release, UP], 1)]
#[case::press_again(None, &[Press, Release, UP, Travel(0.0, 9.0), Press, Release], 0)]
#[case::disabled(None, &[Press, Release, UP, Disable], 0)]
#[case::visible(Some("60.0"), &[Press, Release, UP], 1)]
#[case::clipped(Some("45.0"), &[Press, Release, UP], 0)]
fn keyboard_ring(#[case] height: Option<&str>, #[case] acts: &[Act], #[case] expected: usize) {
    for module in MODULES {
        let frame = r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [ Scroll(id: "list", size: (w: Fill, h: Fixed({window})), child: Column(gap: 0.0, pad: 10.0, children: [ Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(40.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")), ])), ])"#;
        let doc = height.map_or_else(
            || dial(module, r#"disabled: Model(id: "fixture.disabled")"#),
            |h| documents(module, &frame.replace("{window}", h)),
        );
        assert_eq!(rings(&doc, DIAL, acts), [expected; 2], "{module}");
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
fn text_hint_appears_after_mount() {
    let row_text =
        format!(r#"{KNOB}, Text(id: "label", style: MicroLabel, label: "Gain", {TITLE})"#);
    let doc = row("page", 0.0, 0.0, &row_text);
    let acts = [Press, Release, HOME];
    retained(&doc, Desk::at(0.7), DIAL, &acts, |ui, mut at| {
        let travel = toward(at, centre(ui.rect_of("demo/label").expect("label")));
        play(ui, &mut at, travel);
        assert_eq!(ui.hovered_hint().map(|h| h.0).as_deref(), Some("at rest"));
    });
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

const KNOB: &str =
    r#"Knob(id: "dial", read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#;
const RESET_KNOB: &str = r#"Knob(id: "dial", read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.reset"))"#;
const SPACER: &str = r#"Spacer(id: "wide", size: Some((w: Fill, h: Fixed(40.0))))"#;

pub(super) fn adaptive(module: &str, base: &str, wide: &str) -> MemResolver {
    let bank = r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Shrink)), base: {base}, steps: [(from: 180.0, node: {wide})])"#;
    let root = bank.replace("{base}", base).replace("{wide}", wide);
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
        assert!(host.key_at(aim, NamedKey(Named::Home), Code::Home));
        let count = host.app().published.len();
        host.resize((240, 200));
        for (key, code) in [(Named::End, Code::End), (Named::Enter, Code::Enter)] {
            assert!(!host.key_at(aim, NamedKey(key), code));
        }
        assert_eq!(host.app().published.len(), count);
    });
}

const WIDE_DIAL: &str = r#"Knob(id: "dial", disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.show1"))"#;
const UNBOUND_DIAL: &str =
    r#"Knob(id: "dial", read: Model(id: "fixture.dial"), reset: Command(id: "fixture.show1"))"#;
const UNBOUND_TAB: &str =
    r#"TabLarge(id: "dial", side: Left, label: "Mix", read: Model(id: "fixture.front1"))"#;
const UNBOUND_ROW: &str = r#"Row(id: "dial", write: Parameter(id: "fixture.dial"), children: [])"#;
const UNBOUND_MENU: &str = r#"Popover(id: "dial", open: Model(id: "fixture.front1"), align: Start, anchor: Spacer(id: "anchor"), content: Spacer(id: "content"))"#;

const BOUND_BUTTON: &str = r#"Button(id:"dial",label:"Reset",write:Command(id:"fixture.reset"))"#;
const UNBOUND_BUTTON: &str = r#"Button(id:"dial",label:"Reset")"#;

fn three_branches(base: &str, mid: &str, last: &str) -> MemResolver {
    documents(
        "page",
        &format!(
            r#"Adaptive(id:"bank",measure:Width,size:(w:Fill,h:Fill),base:{base},
        steps:[(from:120.0,node:{mid}),(from:180.0,node:{last})])"#
        ),
    )
}

#[kithara::test]
#[case::knob_last(three_branches(BOUND_BUTTON, UNBOUND_BUTTON, RESET_KNOB), DIAL)]
#[case::knob_middle(three_branches(BOUND_BUTTON, RESET_KNOB, UNBOUND_BUTTON), DIAL)]
#[case::knob_first(three_branches(RESET_KNOB, BOUND_BUTTON, UNBOUND_BUTTON), DIAL)]
#[case::reverse_reset(adaptive("app-bar", WIDE_DIAL, RESET_KNOB), DIAL)]
#[case::reverse_write(adaptive("app-bar", WIDE_DIAL, UNBOUND_DIAL), DIAL)]
#[case::reverse_tab(adaptive("page", RESET_KNOB, UNBOUND_TAB), DIAL)]
#[case::reverse_bar_tab(adaptive("app-bar", RESET_KNOB, UNBOUND_TAB), DIAL)]
#[case::reverse_row(adaptive("page", RESET_KNOB, UNBOUND_ROW), DIAL)]
#[case::reverse_bar_row(adaptive("app-bar", RESET_KNOB, UNBOUND_ROW), DIAL)]
#[case::reverse_menu(adaptive("page", RESET_KNOB, UNBOUND_MENU), DIAL)]
#[case::reverse_bar_menu(adaptive("app-bar", RESET_KNOB, UNBOUND_MENU), DIAL)]
#[case::reset(adaptive("app-bar", RESET_KNOB, WIDE_DIAL), DIAL)]
#[case::write(adaptive("app-bar", UNBOUND_DIAL, WIDE_DIAL), DIAL)]
#[case::header(chrome_page("page", r#"Knob(id: "header", disabled: Model(id: "fixture.front1"), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"), reset: Command(id: "fixture.reset"))"#, false, "Full"), "demo/header")]
#[case::tab(adaptive("page", UNBOUND_TAB, RESET_KNOB), DIAL)]
#[case::bar_tab(adaptive("app-bar", UNBOUND_TAB, RESET_KNOB), DIAL)]
#[case::row(adaptive("page", UNBOUND_ROW, RESET_KNOB), DIAL)]
#[case::bar_row(adaptive("app-bar", UNBOUND_ROW, RESET_KNOB), DIAL)]
#[case::menu(adaptive("page", UNBOUND_MENU, RESET_KNOB), DIAL)]
#[case::bar_menu(adaptive("app-bar", UNBOUND_MENU, RESET_KNOB), DIAL)]
#[case::min(unbound_child(RANGE, "min"), "demo/r/min")]
#[case::max(unbound_child(RANGE, "max"), "demo/r/max")]
#[case::start(unbound_child(WAVE, "loop_start"), "demo/r/loop_start")]
#[case::end(unbound_child(WAVE, "loop_end"), "demo/r/loop_end")]
#[case::zoom(unbound_child(WAVE, "zoom"), "demo/r/zoom")]
fn conflicting_writes(#[case] doc: MemResolver, #[case] expected: &str) {
    let endpoints = endpoints();
    let retained = Ui::new(Desk::at(0.5), config(&endpoints, &doc), WINDOW, 1.0);
    let immediate = compile_page(&doc, &endpoints);
    assert!(
        matches!(retained, Err(RunError::Document(UiDocError::ConflictingWrite {path,..})) if path == expected)
    );
    assert!(matches!(immediate, Err(UiDocError::ConflictingWrite {path,..}) if path == expected));
}

const RANGE: &str = r#"Range(id: "r", read: Model(id: "fixture.range"))"#;
const WAVE: &str = r#"Wave(id: "r", style: Hero)"#;

fn unbound_child(base: &str, child: &str) -> MemResolver {
    let wide = r#"Include(id: "r", source: "child.kmodule.ron")"#;
    let mut resolver = adaptive("page", base, wide);
    resolver.insert(
        "child.kmodule.ron",
        &format!(r#"(schema: "kithara.module", version: 1, id: "child", chrome: Plain, root: Knob(id: "{child}", disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")))"#),
    );
    resolver
}

const POSITIONS: &str = r#"Stage(id: "stage", size: Some((w: Fill, h: Fill)), children: [ Placed(id: "a", at: (8.0,12.0), child: Knob(id: "off", style: Small, disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"))), Placed(id: "b", at: (64.0,12.0), child: Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))), ])"#;

#[kithara::test]
#[case::bar("app-bar", r#"Row(size: (w: Fill, h: Fixed(48.0)), gap: 0.0, pad: 0.0, children: [ Row(id: "tempo", size: (w: Fixed(60.0), h: Fill), gap: 0.0, pad: 0.0, entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [ Spacer(id: "face", size: Some((w: Fill, h: Fill)))]),"#)]
#[case::page("page", r#"Row(id: "tempo", size: (w: Fill, h: Fixed(48.0)), gap: 0.0, pad: 0.0, entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [ Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fill))),"#)]
fn knob_cancels_the_previous_entry(#[case] module: &str, #[case] row: &str) {
    let knob = SMALL.replace("style:", r#"disabled: Model(id: "fixture.locked"), style:"#);
    let resolver = documents(module, &format!("{row} {knob}])"));
    let left = [Travel(44.0, 0.0), Press, Release, END, ENTER];
    let right = [Travel(44.0, 0.0), Act::Secondary, Act::RightUp, END, ENTER];
    let edits: [&[Act]; 4] = [&[ENTER], &[Press, Release, ENTER], &left, &right];
    for (tail, expected) in edits.into_iter().zip([128.0, 128.0, 1.0, 1.0]) {
        let acts = [&DRAFT[..], tail].concat();
        for (host, events) in published(&resolver, Desk::at(0.5), "demo/face", &acts) {
            assert_wrote(host, &events, &[expected]);
        }
    }
}

const SPAN: &str = r#"Range(id: "span", size: (w: Fixed(100.0), h: Fixed(24.0)), read: Model(id: "fixture.range"), write: Parameter(id: "fixture.range"))"#;

fn stage(children: &str) -> MemResolver {
    let layer = r#"Stage(id: "stage", size: Some((w: Fill, h: Fill)), children: [{children}])"#;
    documents("page", &layer.replace("{children}", children))
}

const SMALL: &str = r#"Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#;
const GRAB: Act = Travel(-30.0, 0.0);

fn layer(axis: &str, child: &str) -> MemResolver {
    let props = r#"id: "group", size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, write: Parameter(id: "fixture.dial")"#;
    let root = format!("{axis}({props}, children: [{child}])");
    documents("page", &root)
}

const PICK: &str = r#"PresetSelector(id: "dial", size: Some((w: Fixed(110.0), h: Fixed(36.0))), write: Parameter(id: "ui.preset"))"#;
const SHIELD: &str = r#"Pressable(id: "switch", press: Command(id: "fixture.show1"), child: Spacer(id: "face", size: Some((w: Fixed(26.0), h: Fixed(26.0)))))"#;

pub(super) fn write(key: &str, value: WriteValue) -> UiEvent {
    UiEvent::Write {
        key: key.into(),
        value,
    }
}

fn range(event: Option<&UiEvent>, key: &str, low: f64, high: f64) -> bool {
    matches!(event, Some(UiEvent::Write {key: id, value: WriteValue::Range(a,b)})
        if id == key && (a-low).abs()<1.0e-5 && (b-high).abs()<1.0e-5)
}

const DRAG: &[Act] = &[GRAB, Press, Travel(10.0, 4.0), Release];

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
#[case::row(layer("Row", SPAN), DRAG, &[0.2, 0.3])]
#[case::column(layer("Column", SPAN), DRAG, &[0.2, 0.3])]
#[case::stage(stage(&format!("{SMALL},{SPAN}")), DRAG, &[0.2, 0.3])]
#[case::modal_range(modal(SPAN), &[GRAB, Press, Disable, Release, Act::Enable, Travel(10.0, 0.0)], &[0.2])]
#[case::removed(swappable_range(), &[GRAB, Press, Disable, Travel(10.0, 0.0), Release], &[0.2])]
#[case::resized(adaptive("app-bar", SPAN, SPACER), &[GRAB, Press, WIDE, Release, Resize(WINDOW), Travel(10.0, 0.0)], &[0.2])]
fn range_drag(#[case] doc: MemResolver, #[case] acts: &[Act], #[case] lows: &[f64]) {
    for (host, events) in published(&doc, Desk::at(0.5), "demo/span", acts) {
        assert_eq!(events.len(), lows.len(), "{host}: {events:?}");
        for (event, low) in events.iter().zip(lows) {
            let wrote = range(Some(event), "fixture.range", *low, 0.8);
            assert!(wrote, "{host}: {events:?}");
        }
    }
}

#[kithara::test]
#[case::unfocused(&[DOWN, ENTER], 0)]
#[case::reset(&[Press, Release, ENTER, UP, SPACE], 3)]
fn mixed_popover_keeps_command_focus(#[case] acts: &[Act], #[case] resets: usize) {
    let menu = r#"Popover(id: "menu", open: Model(id: "fixture.front0"), align: Start,
        anchor: Spacer(id: "anchor", size: Some((w: Fixed(20.0), h: Fixed(20.0)))),
        content: Column(size: (w: Fixed(80.0), h: Shrink), gap: 0.0, children: [
            Pressable(id: "a", press: Command(id: "fixture.show0"), button: (name: "A", active: Model(id: "fixture.front0")), child: Spacer(id: "first", size: Some((w: Fill, h: Fixed(24.0))))),
            Pressable(id: "b", press: Command(id: "fixture.show1"), button: (name: "B", active: Model(id: "fixture.front1")), child: Spacer(id: "second", size: Some((w: Fill, h: Fixed(24.0))))),
            Pressable(id: "reset", press: Command(id: "fixture.reset"), button: (name: "Reset"), child: Spacer(id: "face", size: Some((w: Fill, h: Fixed(24.0))))),
        ]))"#;
    for module in MODULES {
        let doc = row(module, 0.0, 10.0, menu);
        let expected = vec![trigger("fixture.reset"); resets];
        check(&doc, "demo/face", acts, &expected);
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
        for (host, events) in published(&resolver, Desk::at(0.5), DIAL, &keys) {
            assert_wrote(host, &events, &[1.0]);
        }
        let start = &keys[..3];
        let to = retained(&resolver, Desk::at(0.5), DIAL, start, |ui, at| {
            ui.frame(Duration::ZERO);
            let face = centre(ui.rect_of("demo/face").expect("open popover"));
            toward(at, face)
        });
        let travel = if inside { to } else { Travel(75.0, 0.0) };
        let acts = [start, &[travel, Press, Release, HOME]].concat();
        for (host, events) in published(&resolver, Desk::at(0.5), DIAL, &acts) {
            assert_wrote(host, &events[..1], &[1.0]);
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
        for (host, events) in published(&resolver, Desk::at(0.5), "demo/span", &acts) {
            assert!(!events.contains(&trigger("fixture.show0")), "{host}");
            let wrote = range(events.last(), "fixture.range", low, high);
            assert!(wrote, "{host}: {events:?}");
        }
    }
}

#[kithara::test]
fn header_takes_focus_from_the_knob() {
    let resolver = chrome_page("page", KNOB, false, "Full");
    let up = retained(&resolver, Desk::at(0.5), DIAL, &[], |_, at| at.y - 10.0);
    let acts = [Press, Release, HOME, Travel(0.0, up), Press, Release, END];
    for (host, events) in published(&resolver, Desk::at(0.5), DIAL, &acts) {
        assert_wrote(host, &events, &[0.0]);
    }
}

#[kithara::test]
fn a_view_popover_touch_outside_closes_without_the_tab() {
    let layout = r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [ Popover(id: "menu", open: View(id: "menu"), dismiss: OnTapOutside, align: Start, anchor: Pressable(id: "burger", press: View(id: "menu"), child: Spacer(id: "icon", size: Some((w: Fixed(20.0), h: Fixed(20.0))))), content: Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fixed(32.0))))), TabLarge(id: "tab", side: Left, label: "WAVES", read: Model(id: "fixture.front0"), write: Command(id: "fixture.show0")), ])"#;
    let resolver = documents("page", layout);
    let acts = retained(&resolver, Desk::at(0.5), "demo/icon", &CLICK, |ui, icon| {
        ui.frame(Duration::ZERO);
        let tab = centre(ui.rect_of(TAB).expect("the tab stands"));
        vec![Press, Release, toward(icon, tab), Touch]
    });
    let tab = trigger("fixture.show0");
    let aim = retained(&resolver, Desk::at(0.5), "demo/icon", &acts, |ui, at| {
        assert!(!ui.view().flag("demo/menu"));
        assert!(!ui.app().published.contains(&tab));
        at
    });
    immediate(&resolver, Desk::at(0.5), aim, &acts, |host| {
        assert!(!host.view().flag("demo/menu"));
        assert!(!host.app().published.contains(&tab));
    });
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
    let desk = Desk::at(0.5);
    desk.gone.set(absent);
    let acts = [Press, Release, Hide, ENTER, Press, Release];
    for (host, events) in published(&resolver, desk, "demo/tab2", &acts) {
        let expected = (!absent).then(|| trigger("fixture.show2"));
        assert_eq!(events, expected.as_slice(), "{host}");
    }
}

const HALF: Act = Travel(0.0, 7.0);
const OFF: &str = r#"Knob(id: "dial", disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#;
const VOID_STAGE: &str = r#"Placed(id: "a", at: (8.0,12.0), child: Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))), Placed(id: "b", at: (64.0,12.0), child: Knob(id: "other", style: Small, read: Model(id: "fixture.gain"), write: Parameter(id: "fixture.gain"))), Spacer(id: "void", size: Some((w: Fixed(0.0), h: Fixed(26.0))))"#;
const OPEN_MENU: &str = r#"Popover(id: "menu", open: Model(id: "fixture.front0"), align: Start, anchor: {dial}, content: Spacer(id: "body", size: Some((w: Fill, h: Fill))))"#;
const HIDDEN_MENU: &str = r#"Row(measure: Width, size: (w: Fill, h: Fill), children: [Reveal(from: 400.0, child: Popover(id: "menu", open: Model(id: "fixture.front0"), align: Start, anchor: Spacer(id: "anchor", size: Some((w: Fixed(20.0), h: Fixed(20.0)))), content: Spacer(id: "face"))), {dial}])"#;
const FACE: &str = r#"Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fill)))"#;
const DRAFT: [Act; 5] = [Press, Release, Press, Release, Commit("128")];
const ENTRY: &str = r#"Row(id: "tempo", size: (w: Fill, h: Fill), entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [Spacer(id: "field", size: Some((w: Fill, h: Fill)))])"#;

fn modal(child: &str) -> MemResolver {
    const MODAL_ENTRY: &str = r#"Row(id: "tempo", size: (w: Fill, h: Fixed(48.0)), entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [{child}, Modal(id: "settings", open: Model(id: "fixture.disabled"), close: Command(id: "fixture.show1"), content: Spacer(id: "body", size: Some((w: Fixed(50.0), h: Fixed(40.0)))))])"#;

    documents("page", &MODAL_ENTRY.replace("{child}", child))
}

const INACTIVE: &str = r#"Popover(id: "menu", open: Model(id: "fixture.disabled"), align: Start, anchor: Spacer(id: "anchor"), content: Spacer(id: "content"))"#;
const GRIP: &str = r#"Placed(id: "grip", at: (0.0, 0.0), read: Model(id: "fixture.at"), write: Parameter(id: "fixture.at"), child: Spacer(id: "box", size: Some((w: Fixed(26.0), h: Fixed(26.0)))))"#;
const TABS: &str = r#"Segmented(id: "tabs", items: ["A", "B"], read: Model(id: "fixture.gain"))"#;
const FRONT: &str = r#"Knob(id: "front", style: Small, disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#;

#[kithara::test]
fn resize_reveals_modal_content() {
    let doc = documents("page", &REVEALED_MODAL.replace("{dial}", SMALL));
    retained(&doc, Desk::at(0.5), DIAL, &[WIDE], |ui, _| {
        let body = ui.rect_of("demo/body").expect("visible modal");
        assert!(body.w > 0.0 && body.h > 0.0);
    });
}

#[kithara::test]
#[case::popover(r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [Popover(id: "menu", open: Model(id: "fixture.front0"), align: Start, anchor: Spacer(id: "anchor", size: Some((w: Fixed(20.0), h: Fixed(20.0)))), content: {entry})])"#, f32::INFINITY)]
#[case::placed(r#"Stage(id: "stage", size: Some((w: Fill, h: Fill)), children: [Placed(id: "p", at: (8.0,12.0), child: {entry})])"#, f32::INFINITY)]
#[case::scroll(&format!(r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [Scroll(id: "list", size: (w: Fill, h: Fixed(20.0)), child: {}), {SHIELD}])"#, ENTRY.replacen("h: Fill", "h: Fixed(48.0)", 1)), 20.0)]
fn draws_numeric_draft(#[case] root: &str, #[case] bottom: f32) {
    let entry = ENTRY.replace("w: Fill, h: Fill", "w: Fixed(80.0), h: Fixed(36.0)");
    let doc = documents("page", &root.replace("{entry}", &entry));
    let mut at = retained(&doc, Desk::at(0.5), "demo/field", &[], |_, at| at);
    at.y = at.y.min(bottom / 2.0);
    let ink = |h: &mut Immediate<'_, Desk>| -> usize {
        let draw = h.draw();
        let layers = draw.layers().iter();
        let visible = layers.filter(|l| l.bounds.y + l.bounds.height <= bottom);
        visible.map(|l| l.primitives.len()).sum()
    };
    let closed = immediate(&doc, Desk::at(0.5), at, &[], ink);
    immediate(&doc, Desk::at(0.5), at, &DRAFT, |host| {
        assert!(ink(host) > closed);
        host.key_at(at, NamedKey(Named::Enter), Code::Enter);
        assert_wrote(root, &host.app().published, &[128.0]);
    });
}

const REVEALED_MODAL: &str = r#"Row(measure: Width, size: (w: Fill, h: Fill), children: [{dial}, Reveal(from: 180.0, child: Modal(id: "settings", open: Model(id: "fixture.front0"), close: Command(id: "fixture.show1"), content: Spacer(id: "body", size: Some((w: Fixed(50.0), h: Fixed(40.0))))))])"#;
const SWITCHES: &str = r#"Pressable(id: "a", press: Command(id: "fixture.show0"), double: Command(id: "fixture.reset"), child: Spacer(id: "first", size: Some((w: Fixed(26.0), h: Fixed(26.0))))), {shield}"#;

#[kithara::test]
#[case::step_plain_page(step_surface("page", None, false))]
#[case::step_plain_bar(step_surface("app-bar", None, false))]
#[case::step_disabled_page(step_surface("page", Some("fixture.front0"), false))]
#[case::step_disabled_bar(step_surface("app-bar", Some("fixture.front0"), false))]
#[case::step_enabled_bar(step_surface("app-bar", Some("fixture.front1"), false))]
#[case::step_knob_page(step_surface("page", None, true))]
#[case::step_knob_bar(step_surface("app-bar", None, true))]
fn nested_step(#[case] doc: MemResolver) {
    let step = write("fixture.dial", WriteValue::Step(3.5));
    let events = [trigger("fixture.show0"), step];
    check(&doc, "demo/face", &[Press, TURN, Release], &events);
}

#[kithara::test]
#[case::replacement(entry_rows(r#"Optional(id: "slot", hidden: Model(id: "fixture.disabled"), child: {field}), {next}"#), "demo/firstFace", &[Press, Release, Press, Release, Commit("128"), Disable, ENTER], &[])]
#[case::outside(entry_rows(r#"Pressable(id: "pick", press: Command(id: "fixture.show1"), child: Spacer(id: "box", size: Some((w: Fixed(50.0), h: Fixed(40.0))))), {field}"#), "demo/firstFace", &[Press, Release, Press, Release, Commit("128"), Travel(-50.0,0.0), Press, Release, ENTER], &[trigger("fixture.show1")])]
#[case::nested_tab(nested_tab("{tab}"), TAB, &CLICK, &[trigger("fixture.show1")])]
#[case::nested_stage_tab(nested_tab(r#"Stage(id: "stage", size: Some((w: Fill, h: Fill)), children: [{tab}])"#), TAB, &CLICK, &[trigger("fixture.show1")])]
#[case::nested_include_tab(nested_tab(r#"Include(id: "bar", source: "bar.kmodule.ron")"#), "demo/bar/tab", &CLICK, &[trigger("fixture.show1")])]
#[case::stage_scroll(documents("page", r#"Column(size: (w: Fill, h: Fill), children: [Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)), child: Stage(id: "stage", size: Some((w: Fill, h: Fixed(240.0))), children: [Spacer(id: "back", size: Some((w: Fill, h: Fill))), Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [Pressable(id: "upper", press: Command(id: "fixture.show0"), child: Spacer(id: "top", size: Some((w: Fill, h: Fixed(80.0))))), Pressable(id: "lower", press: Command(id: "fixture.show1"), child: Spacer(id: "bottom", size: Some((w: Fill, h: Fixed(80.0)))))])]))])"#), "demo/top", &[Wheel, Travel(0.0, 0.5), Press, Release, Travel(0.0, -1.0), Press, Release], &[trigger("fixture.show0"), trigger("fixture.show1")])]
#[case::disabled_scroll(documents("page", &format!(r#"Column(size: (w: Fill, h: Fill), children: [Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)), child: Stage(id: "stage", size: Some((w: Fill, h: Fixed(240.0))), children: [Column(gap: 0.0, pad: 0.0, children: [{FRONT}, {SHIELD}])]))])"#)), "demo/front", &[Wheel, Travel(0.0, 6.0), Press, Release], &[trigger("fixture.show1")])]
#[case::captured_disabled(stage(&format!(r#"{VOID_STAGE}, Placed(id: "cover", at: (64.0,12.0), child: {FRONT})"#)), DIAL, &[Press, Travel(56.0, 0.0), Act::Secondary, Act::RightUp, Release, END], &[])]
#[case::captured_background(stage(&format!(r#"{VOID_STAGE}, Placed(id: "cover", at: (64.0,12.0), child: Row(size: (w: Fixed(26.0), h: Fixed(26.0)), background: BgFooter, children: []))"#)), DIAL, &[Press, Travel(56.0, 0.0), Act::Secondary, Act::RightUp, Release, END], &[])]
#[case::pointer_menu(stage(r#"Popover(id: "menu", open: Model(id: "fixture.front1"), at: Pointer, align: Start, anchor: Pressable(id: "open", press: Command(id: "fixture.show1"), child: Spacer(id: "face", size: Some((w: Fixed(80.0), h: Fixed(24.0))))), content: Pressable(id: "item", press: Command(id: "fixture.show2"), child: Spacer(id: "pick", size: Some((w: Fixed(30.0), h: Fixed(30.0))))))"#), "demo/face", &[Press, Release, Travel(15.0, -16.0), Press, Release], &[trigger("fixture.show1"), trigger("fixture.show2")])]
#[case::covered_anchor_drag(row("page", 0.0, 10.0, &OPEN_MENU.replace("{dial}", KNOB)), DIAL, &[Press, TURN, Release], &[])]
#[case::covered_anchor_wheel(row("page", 0.0, 10.0, &OPEN_MENU.replace("{dial}", KNOB)), DIAL, &[Wheel], &[])]
#[case::unread_tab(stage(r#"TabLarge(id: "tab", label: "Tab", size: Some((w: Fixed(40.0), h: Fixed(40.0))), write: Command(id: "fixture.show1"))"#), TAB, &CLICK, &[])]
#[case::unread_chip(stage(r#"Chip(id: "chip", label: "Chip", size: Some((w: Fixed(40.0), h: Fixed(40.0))), write: Command(id: "fixture.show1"))"#), "demo/chip", &CLICK, &[trigger("fixture.show1")])]
#[case::lit_row(stage(&format!(r#"{SMALL}, Row(size: (w: Fill, h: Fill), active: Model(id: "fixture.disabled"), active_background: BgFooter, children: [])"#)), DIAL, &[Disable, Press, Release, END], &[])]
#[case::unlit_row(stage(&format!(r#"{SMALL}, Row(size: (w: Fill, h: Fill), active: Model(id: "fixture.disabled"), active_background: BgFooter, children: [])"#)), DIAL, &[Disable, Act::Enable, Press, Release, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::painted_group(stage(&format!(r#"{SMALL}, Column(size: (w: Fill, h: Fill), background: BgFooter, children: [])"#)), DIAL, &[Wheel, Press, TURN, Release, END], &[])]
#[case::captured_pressable(stage(&format!(r#"{VOID_STAGE}, Placed(id: "cover", at: (64.0,12.0), child: {SHIELD})"#)), DIAL, &[Press, Travel(56.0, 0.0), Act::Secondary, Act::RightUp, Release, END], &[])]
#[case::disabled_wheel(stage(&format!("{SMALL}, {FRONT}")), DIAL, &[Wheel], &[])]
#[case::disabled_pointer(stage(&format!("{SMALL}, {FRONT}")), DIAL, &[Press, TURN, Release, END], &[])]
#[case::resize_draft(documents("page", &REVEALED_MODAL.replace("{dial}", ENTRY)), "demo/field", &[Press, Release, Press, Release, Commit("128"), WIDE, Resize(WINDOW), ENTER], &[])]
#[case::modal_resize(documents("page", &REVEALED_MODAL.replace("{dial}", SMALL)), DIAL, &[Press, WIDE, Resize((241, 200)), TURN, Release], &[])]
#[case::shield_release(stage(&format!("{}, {SHIELD}", ENTRY.replace("fixture.dial", "fixture.gain"))), "demo/face", &[Travel(40.0, 0.0), Press, Travel(-40.0, 0.0), Release, Travel(40.0, -14.0)], &[])]
#[case::double_release(row("app-bar", 0.0, 0.0, &SWITCHES.replace("{shield}", SHIELD)), "demo/first", &[Press, Release, Press, Travel(26.0, 0.0), Release], &[trigger("fixture.show0"), trigger("fixture.show0"), trigger("fixture.reset")])]
#[case::double_blank(row("app-bar", 0.0, 0.0, &SWITCHES.replace("{shield}", SHIELD)), "demo/first", &[Press, Release, Press, Travel(26.0, 0.0), Release, Travel(40.0, 0.0), Press, Release], &[trigger("fixture.show0"), trigger("fixture.show0"), trigger("fixture.reset")])]
#[case::modal_drag(modal(SMALL), DIAL, &[Press, Disable, Release, Act::Enable, TURN], &[])]
#[case::modal_move(modal(SMALL), DIAL, &[Press, Disable, TURN, Release, Act::Enable], &[])]
#[case::modal_step_move(modal(FACE), "demo/face", &[Press, Disable, TURN, Release, Act::Enable], &[])]
#[case::modal_step(modal(FACE), "demo/face", &[Press, Disable, Release, Act::Enable, TURN], &[])]
#[case::adaptive_focus(adaptive("page", SMALL, INACTIVE), DIAL, &[Press, Release, Disable, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::adaptive_draft(adaptive("page", &ENTRY.replacen("h: Fill", "h: Fixed(48.0)", 1), INACTIVE), "demo/field", &[Press, Release, Press, Release, Commit("128"), Disable, ENTER], &[write("fixture.dial", WriteValue::Scalar(128.0))])]
#[case::native_disabled(stage(&format!("{}, {OFF}", ENTRY.replace("fixture.dial", "fixture.gain"))), DIAL, &[Wheel], &[])]
#[case::native_segments(stage(&format!("{}, {TABS}", ENTRY.replace("fixture.dial", "fixture.gain"))), "demo/tabs", &[Wheel], &[])]
#[case::native_shield(stage(&format!("{}, {SHIELD}", ENTRY.replace("fixture.dial", "fixture.gain"))), "demo/face", &[Wheel], &[])]
#[case::blur_drag(dial("page", ""), DIAL, &[Press, Blur, TURN], &[])]
#[case::segments(stage(&format!("{SMALL}, {TABS}")), DIAL, &[Wheel], &[])]
#[case::secondary_drag(stage(&format!("{SMALL}, {SHIELD}")), DIAL, &[Act::Secondary, TURN], &[])]
#[case::placed_drag(stage(&format!("{SMALL}, {GRIP}")), DIAL, &[Press, Travel(5.0, -6.0), Release], &[0; 2].map(|_| write("fixture.at", WriteValue::Point(Pt { x: 5.0, y: 6.0 }))))]
#[case::hidden_editor(documents("page", &HIDDEN_MENU.replace("fixture.front0", "fixture.disabled").replace("{dial}", ENTRY)), "demo/field", &[Press, Release, Press, Release, Commit("128"), Disable, ENTER], &[write("fixture.dial", WriteValue::Scalar(128.0))])]
#[case::hidden_open(documents("page", &HIDDEN_MENU.replace("{dial}", SMALL).replace("fixture.front0", "fixture.disabled")), DIAL, &[Press, Release, Disable, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::void_stage_first(stage(VOID_STAGE), DIAL, &[Wheel], &[write("fixture.dial", WriteValue::Scalar(f64::from(0.52_f32)))])]
#[case::void_stage_second(stage(VOID_STAGE), "demo/other", &[Wheel], &[write("fixture.gain", WriteValue::Scalar(f64::from(0.52_f32)))])]
#[case::foreground_wheel(stage(&format!("{SMALL}, {SHIELD}")), DIAL, &[Wheel], &[])]
#[case::hidden_menu(documents("page", &HIDDEN_MENU.replace("{dial}", SMALL)), DIAL, &[Press, Release, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::modal_entry(modal(FACE), "demo/face", &[Press, Release, Press, Release, Commit("128"), Disable, ENTER, ESC], &[trigger("fixture.show1")])]
#[case::covered_page(documents("page", &COVERED.replace("{dial}", SMALL)), DIAL, &[Wheel], &[write("fixture.gain", WriteValue::Step(1.0))])]
#[case::covered_app_bar(documents("app-bar", &COVERED.replace("{dial}", SMALL)), DIAL, &[Wheel], &[write("fixture.gain", WriteValue::Step(1.0))])]
#[case::padding_page(documents("page", &PADDING.replace("{dial}", SMALL)), DIAL, &[Press, Release, GRAB, Press, TURN, Release, END], &[write("fixture.gain", WriteValue::Step(3.5))])]
#[case::padding_app_bar(documents("app-bar", &PADDING.replace("{dial}", SMALL)), DIAL, &[Press, Release, GRAB, Press, TURN, Release, END], &[write("fixture.gain", WriteValue::Step(3.5))])]
#[case::leaf_page(row("page", 0.0, 10.0, BUTTON), TAB, &[Press, Release, ENTER], &[trigger("fixture.show1")])]
#[case::leaf_bar(row("app-bar", 0.0, 10.0, BUTTON), TAB, &[Press, Release, ENTER], &[trigger("fixture.show1")])]
#[case::stage_disabled(documents("app-bar", POSITIONS), "demo/off", &[Press, Release, END], &[])]
#[case::stage_enabled(documents("app-bar", POSITIONS), DIAL, &[Press, Release, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::zero_width_first(layer("Row", &SPACED.replace("{SMALL}", SMALL)), DIAL, &[Press, Release, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::zero_width_second(layer("Row", &SPACED.replace("{SMALL}", SMALL)), "demo/b", &[Press, Release, END], &[write("fixture.gain", WriteValue::Scalar(1.0))])]
#[case::foreground_button(stage(&format!("{SMALL}, {SHIELD}")), DIAL, &[Press, Release, END], &[trigger("fixture.show1")])]
#[case::foreground_knob(stage(&format!("{SHIELD}, {SMALL}")), DIAL, &[Press, Release, END], &[write("fixture.dial", WriteValue::Scalar(1.0))])]
#[case::preset_row(layer("Row", PICK), DIAL, &[Travel(24.0, 0.0), Press, Release], &[write("ui.preset", WriteValue::Text(builtin::PLAYER_PRESET.into()))])]
#[case::preset_column(layer("Column", PICK), DIAL, &[Travel(24.0, 0.0), Press, Release], &[write("ui.preset", WriteValue::Text(builtin::PLAYER_PRESET.into()))])]
#[case::preset_stage(stage(PICK), DIAL, &[Travel(24.0, 0.0), Press, Release], &[write("ui.preset", WriteValue::Text(builtin::PLAYER_PRESET.into()))])]
#[case::resize_does_not_transfer_tab_focus_to_a_knob(documents("app-bar", r#"Adaptive(id: "bank", measure: Width, size: Some((w: Fill, h: Fixed(60.0))), base: Row(size: (w: Fill, h: Fixed(60.0)), gap: 0.0, pad: 0.0, children: [ TabLarge(id: "dial", side: Left, label: "Mix", read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1"))]), steps: [(from: 180.0, node: Knob(id: "dial", read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")))])"#), DIAL, &[Press, Release, WIDE, END], &[trigger("fixture.show1")])]
#[case::stage_moves_focus_to_the_pressed_tab(stage(r#"Placed(id: "a", at: (8.0,12.0), child: Knob(id: "dial", style: Small, read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))), Placed(id: "b", at: (64.0,12.0), child: TabLarge(id: "tab", side: Left, label: "Mix", read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1")))"#), DIAL, &[Press, Release, Travel(56.0, 0.0), Press, Release, END], &[trigger("fixture.show1")])]
#[case::a_nested_knob_consumes_its_reset_press(row("page", 0.0, 10.0, &format!(r#"Pressable(id: "switch", press: Command(id: "fixture.show0"), child: {RESET_KNOB})"#)), DIAL, &[Press, Release, Press, Release], &[trigger("fixture.reset")])]
#[case::a_hidden_reveal_button_loses_keyboard_focus(documents("app-bar", r#"Row(id: "bar", measure: Width, size: (w: Fill, h: Fixed(42.0)), pad: 0.0, gap: 0.0, children: [ Reveal(from: 100.0, child: Pressable(id: "switch", press: Command(id: "fixture.show1"), button: (name: "Switch"), child: Row(pad: 0.0, gap: 0.0, children: [ Spacer(id: "face", size: Some((w: Fixed(40.0), h: Fixed(18.0)))), ]))), ])"#), "demo/face", &[Press, Release, ENTER, Resize((80, 200)), ENTER, SPACE], &[trigger("fixture.show1"), trigger("fixture.show1")])]
#[case::a_disabled_branch_rejects_input_for_a_shared_id(adaptive("app-bar", KNOB, OFF), DIAL, &[Press, Release, WIDE, END, Press, HALF, Release], &[])]
#[case::missing_value_revokes_input(dial("page", ""), DIAL, &[Press, Release, Hide, END, Wheel], &[])]
fn activation(
    #[case] doc: MemResolver,
    #[case] path: &str,
    #[case] acts: &[Act],
    #[case] expected: &[UiEvent],
) {
    check(&doc, path, acts, expected);
}

pub(super) fn check(doc: &MemResolver, path: &str, acts: &[Act], expected: &[UiEvent]) {
    let [(_, kept), (_, rebuilt)] = published(doc, Desk::at(0.5), path, acts);
    assert_eq!(rebuilt, expected, "immediate");
    assert_eq!(kept, rebuilt, "retained");
}

#[kithara::test]
fn identical_knob_branches_share_their_write() {
    let doc = adaptive("page", RESET_KNOB, RESET_KNOB);
    let endpoints = endpoints();
    compile_page(&doc, &endpoints).unwrap();
    assert!(Ui::new(Desk::at(0.5), config(&endpoints, &doc), WINDOW, 1.0).is_ok());
}

#[kithara::test]
#[case::shared_top(swappable_range(), ("demo/span", "fixture.range"), (-30., 10., -24., false), &[(0.2, 0.8), (0.3, 0.8)])]
#[case::shared_bottom(swappable_range(), ("demo/b", "fixture.span"), (-10., 10., 24., false), &[(0.4, 0.6), (0.5, 0.6)])]
#[case::stretch(swappable_range(), ("demo/b", "fixture.span"), (-2., 10., 0., false), &[(0.48, 0.6), (0.58, 0.6)])]
#[case::cross(swappable_range(), ("demo/b", "fixture.span"), (2., -17., 0., false), &[(0.4, 0.52), (0.4, 0.35)])]
#[case::point(row("page", 0.0, 0.0, &SPAN.replace("fixture.range", "fixture.point")), ("demo/span", "fixture.point"), (0., 10., 0., false), &[(0.5, 0.5), (0.6, 0.5)])]
#[case::replaced(swappable_range(), ("demo/b", "fixture.span"), (-10., 10., 0., true), &[(0.4, 0.6), (0.5, 0.9)])]
fn two_ranges_keep_the_grabbed_row_and_show_what_the_shared_span_lacks(
    #[case] doc: MemResolver,
    #[case] at: (&str, &str),
    #[case] drag: (f32, f32, f32, bool),
    #[case] writes: &[(f64, f64)],
) {
    let mut acts = vec![Travel(drag.0, 0.), Press];
    acts.extend(drag.3.then_some(Hide));
    acts.extend([Travel(drag.1, drag.2), Release, LEFT]);
    for (host, events) in published(&doc, Desk::at(0.5), at.0, &acts) {
        assert_eq!(events.len(), writes.len(), "{host}: {events:?}");
        for (event, (low, high)) in events.iter().zip(writes) {
            assert!(range(Some(event), at.1, *low, *high), "{host}: {events:?}");
        }
    }
}
