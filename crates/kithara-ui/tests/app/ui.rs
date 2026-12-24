use std::{
    borrow::Cow,
    cell::Cell,
    collections::BTreeMap,
    env,
    fs::{File, create_dir_all},
    io::BufWriter,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, RunError, Ui},
    backends::paint_color,
    builtin,
    capture::Offscreen,
    draw::{Pt, Rect, Rgba},
    error::UiDocError,
    ids::{DocId, EndpointId, SourceUri},
    interact::{Input, Key, MOUSE, Modifiers, PointerInput, PointerPhase, Scroll},
    registry::{EndpointCategory, EndpointDesc, EndpointRegistry, ValueKind},
    render::{
        ControlAction, Published, ReadValue, Reads, Skin, StereoLevels, TableCell, TableRow,
        UiEvent, WriteValue,
        custom::CustomKinds,
        document::{Clock, Ctx},
    },
    shaping::{FontPolicy, TextContext},
    skin::parse_skin_over,
    source::{Fill, LoadedBytes, LoadedSource, MemResolver, SourceResolver, UiConfig},
    view,
};
use masonry::{core::CursorIcon, vello::Scene};

use crate::scenario::Scenario;

#[derive(Default)]
struct Registry(BTreeMap<(EndpointCategory, EndpointId), EndpointDesc>);

impl Registry {
    fn model(id: &str, kind: ValueKind) -> Self {
        Self::default().with(EndpointCategory::Model, id, kind)
    }

    fn with(mut self, category: EndpointCategory, id: &str, kind: ValueKind) -> Self {
        self.0.insert(
            (category, EndpointId(id.to_owned())),
            EndpointDesc::new(kind),
        );
        self
    }
}

impl EndpointRegistry for Registry {
    fn endpoint(&self, category: EndpointCategory, id: &EndpointId) -> Option<&EndpointDesc> {
        self.0.get(&(category, id.clone()))
    }
}

fn swap_endpoints() -> Registry {
    Registry::model("fixture.lit", ValueKind::Bool).with(
        EndpointCategory::Command,
        "fixture.swap",
        ValueKind::Trigger,
    )
}

fn dial_endpoints(kind: ValueKind) -> Registry {
    Registry::model("fixture.dial", kind).with(
        EndpointCategory::Parameter,
        "fixture.dial",
        ValueKind::Scalar,
    )
}

fn triggers(event: &UiEvent, key: &str) -> bool {
    matches!(event, UiEvent::Write { key: written, value: WriteValue::Trigger } if written == key)
}

#[derive(Default)]
struct Swapper {
    lit: bool,
}

impl Reads for Swapper {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        (id == "fixture.lit").then_some(ReadValue::Bool(self.lit))
    }
}

impl App for Swapper {
    fn document(&self) -> &str {
        if self.lit {
            "lit.klayout.ron"
        } else {
            "dim.klayout.ron"
        }
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn update(&mut self, event: UiEvent) {
        if triggers(&event, "fixture.swap") {
            self.lit = !self.lit;
        }
    }
}

struct Dresser<'a> {
    off: &'a Skin,
    on: &'a Skin,
    lit: bool,
}

impl<'a> Dresser<'a> {
    const fn wearing(off: &'a Skin, on: &'a Skin) -> Self {
        Self {
            off,
            on,
            lit: false,
        }
    }
}

impl Reads for Dresser<'_> {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        (id == "fixture.lit").then_some(ReadValue::Bool(self.lit))
    }
}

impl App for Dresser<'_> {
    fn document(&self) -> &str {
        "dim.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        if self.lit { self.on } else { self.off }
    }

    fn update(&mut self, event: UiEvent) {
        if triggers(&event, "fixture.swap") {
            self.lit = !self.lit;
        }
    }
}

struct Dial {
    stereo: bool,
    value: f64,
}

impl Dial {
    fn new(stereo: bool) -> Self {
        Self { stereo, value: 0.5 }
    }
}

impl Reads for Dial {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        if id != "fixture.dial" {
            return None;
        }
        Some(if self.stereo {
            ReadValue::Stereo(StereoLevels {
                l: 0.4,
                r: 0.4,
                volume: num_traits::cast::AsPrimitive::<f32>::as_(self.value),
            })
        } else {
            ReadValue::Scalar(self.value)
        })
    }
}

impl App for Dial {
    fn document(&self) -> &str {
        "one.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn update(&mut self, event: UiEvent) {
        if let UiEvent::Write {
            value: WriteValue::Scalar(value),
            ..
        } = event
        {
            self.value = value;
        }
    }
}

struct TickingDial {
    value: f64,
}

impl Reads for TickingDial {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        (id == "fixture.dial").then_some(ReadValue::Scalar(self.value))
    }
}

impl App for TickingDial {
    fn document(&self) -> &str {
        "one.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn tick(&mut self) {
        self.value = 0.75;
    }

    fn update(&mut self, _event: UiEvent) {}
}

#[derive(Default)]
struct Typed {
    query: String,
}

impl Reads for Typed {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        match id {
            "fixture.tree" => Some(ReadValue::Tree(&[])),
            "fixture.query" => Some(ReadValue::Text(&self.query)),
            _ => None,
        }
    }
}

impl App for Typed {
    fn document(&self) -> &str {
        "one.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn update(&mut self, event: UiEvent) {
        if let UiEvent::Write {
            key,
            value: WriteValue::Text(query),
        } = event
            && key == "fixture.query"
        {
            self.query = query;
        }
    }
}

struct Board;

impl Reads for Board {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        (id == "fixture.flag").then_some(ReadValue::Bool(false))
    }
}

impl App for Board {
    fn document(&self) -> &str {
        "board.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn update(&mut self, _event: UiEvent) {}
}

fn interaction_endpoints() -> Registry {
    dial_endpoints(ValueKind::Scalar)
        .with(EndpointCategory::Model, "fixture.flag", ValueKind::Bool)
        .with(
            EndpointCategory::Command,
            "fixture.fire",
            ValueKind::Trigger,
        )
}

struct InteractionBoard {
    active: bool,
    value: f64,
}

impl Reads for InteractionBoard {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        match id {
            "fixture.dial" => Some(ReadValue::Scalar(self.value)),
            "fixture.flag" => Some(ReadValue::Bool(self.active)),
            _ => None,
        }
    }
}

impl App for InteractionBoard {
    fn document(&self) -> &str {
        "interactions.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn update(&mut self, event: UiEvent) {
        let UiEvent::Write { key, value } = event else {
            return;
        };
        match (key.as_str(), value) {
            ("fixture.fire", WriteValue::Trigger) => self.active = true,
            ("fixture.dial", WriteValue::Scalar(value)) => self.value = value,
            _ => {}
        }
    }
}

/// A document holding one control, so a gesture aimed at the middle of the
/// window lands on it whatever the control turns out to be.
///
/// Uses `gallery-knobs`, a module whose contents an engine drives from
/// above. Other modules give controls direct input. This tests the
/// engine path real documents use.
fn one_control(control: &str) -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "one.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "one",
            root: Module(instance: "demo", source: "one.kmodule.ron", size: (w: Fill, h: Fill)))"#,
    );
    resolver.insert(
        "one.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1, id: "gallery-knobs", chrome: Plain,
                root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [{control}]))"#
        ),
    );
    resolver
}

fn focused_search<'a>(endpoints: &'a Registry, resolver: &'a MemResolver) -> Ui<'a, Typed> {
    let config = Config::builder()
        .endpoints(endpoints)
        .resolver(resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(Typed::default(), config, (240, 120), 1.0)
        .unwrap_or_else(|error| panic!("the search box must mount: {error}"));
    ui.frame(Duration::from_millis(16));
    ui.scene()
        .unwrap_or_else(|error| panic!("the search box must draw: {error}"));
    let at = Pt {
        x: skin().tree.search_icon_width + 10.0,
        y: skin().tree.search_height / 2.0,
    };
    ui.input(press(at, PointerPhase::Move));
    ui.input(press(at, PointerPhase::Down));
    ui.input(press(at, PointerPhase::Up));
    ui
}

fn tree_fixture() -> (Registry, MemResolver) {
    (
        Registry::model("fixture.tree", ValueKind::Tree)
            .with(EndpointCategory::Model, "fixture.query", ValueKind::Text)
            .with(EndpointCategory::Command, "fixture.query", ValueKind::Text),
        one_control(
            r#"Tree(id: "control", size: (w: Fill, h: Fill), read: Model(id: "fixture.tree"),
                query: Model(id: "fixture.query"), write_query: Command(id: "fixture.query"))"#,
        ),
    )
}

fn board() -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "board.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "board",
            root: Module(instance: "demo", source: "board.kmodule.ron", size: (w: Fill, h: Fill)))"#,
    );
    resolver.insert(
        "board.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "gallery-knobs", chrome: Plain,
            root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
                Chip(id: "one", size: Some((w: Fixed(80.0), h: Fixed(40.0))), label: "ONE", read: Model(id: "fixture.flag"),
                    write: Command(id: "fixture.one")),
                Chip(id: "two", size: Some((w: Fixed(80.0), h: Fixed(40.0))), label: "TWO", read: Model(id: "fixture.flag"),
                    write: Command(id: "fixture.two")),
                Chip(id: "three", size: Some((w: Fixed(80.0), h: Fixed(40.0))), label: "THREE", read: Model(id: "fixture.flag"),
                    write: Command(id: "fixture.three")),
            ]))"#,
    );
    resolver
}

fn interaction_board() -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "interactions.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "interactions",
            root: Module(instance: "demo", source: "interactions.kmodule.ron", size: (w: Fill, h: Fill)))"#,
    );
    resolver.insert(
        "interactions.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "gallery-knobs", chrome: Plain,
            root: Row(size: (w: Fill, h: Fill), gap: 12.0, pad: 12.0, children: [
                Chip(id: "fire", size: Some((w: Fixed(80.0), h: Fixed(40.0))), label: "FIRE", read: Model(id: "fixture.flag"),
                    write: Command(id: "fixture.fire")),
                Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(49.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")),
            ]))"#,
    );
    resolver
}

struct Dragged {
    drawn: Vec<u64>,
    seen: Vec<f64>,
}

fn drag(control: &Draggable) -> Dragged {
    const STEPS: i16 = 4;

    let (control, from, to) = (control.control, control.from, control.to);
    let stereo = control.starts_with("Vu");
    let kind = if stereo {
        ValueKind::Stereo
    } else {
        ValueKind::Scalar
    };
    let endpoints = dial_endpoints(kind);
    let resolver = one_control(control);
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(Dial::new(stereo), config, (240, 120), 1.0)
        .unwrap_or_else(|error| panic!("{control} must mount: {error}"));
    ui.frame(Duration::from_millis(16));
    ui.render()
        .unwrap_or_else(|error| panic!("{control} must draw: {error}"));

    ui.input(press(from, PointerPhase::Move));
    ui.input(press(from, PointerPhase::Down));
    let mut drawn = Vec::new();
    let mut seen = Vec::new();
    for step in 1..=STEPS {
        let fraction = f32::from(step) / f32::from(STEPS);
        let at = Pt {
            x: from.x + (to.x - from.x) * fraction,
            y: from.y + (to.y - from.y) * fraction,
        };
        ui.input(press(at, PointerPhase::Move));
        seen.push(ui.app().value);
        let frame = ui
            .render()
            .unwrap_or_else(|error| panic!("{control} must draw mid-drag: {error}"));
        drawn.push(geometry(frame.scene()));
    }
    ui.input(press(to, PointerPhase::Up));
    Dragged { drawn, seen }
}

struct Counted<'a> {
    inner: &'a dyn SourceResolver,
    loads: Cell<usize>,
}

impl SourceResolver for Counted<'_> {
    fn bytes(&self, base: Option<&SourceUri>, rel: &str) -> Result<LoadedBytes, UiDocError> {
        self.loads.set(self.loads.get() + 1);
        self.inner.bytes(base, rel)
    }

    fn fills(&self) -> Vec<&Fill> {
        self.inner.fills()
    }

    fn load(&self, base: Option<&SourceUri>, rel: &str) -> Result<LoadedSource, UiDocError> {
        self.loads.set(self.loads.get() + 1);
        self.inner.load(base, rel)
    }
}

/// The wheel is how a knob is nudged without dragging it, how the hero wave
/// zooms and how a list scrolls. None of it works unless the window forwards
/// the notch and this layer carries it through.
#[kithara::test]
fn a_wheel_notch_over_a_knob_steps_it() {
    let endpoints = dial_endpoints(ValueKind::Scalar);
    let resolver = one_control(
        r#"Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(49.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
    );
    let mut scenario = Scenario::mount(
        Dial::new(false),
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 120),
        1.0,
    );
    let before = scenario.app().value;

    scenario.wheel("demo/dial", -1.0);

    assert!(
        scenario.app().value > before,
        "a notch over the knob must raise it, but it stayed at {before}"
    );
}

#[kithara::test]
fn a_typed_character_reaches_a_focused_retained_text_field() {
    let (endpoints, resolver) = tree_fixture();
    let mut ui = focused_search(&endpoints, &resolver);

    ui.input(Input::KeyPressed {
        key: Key::character("a", None),
        modifiers: Modifiers::default(),
        text: Some("a"),
    });

    assert_eq!(ui.app().query, "a");
}

#[kithara::test]
fn a_shortcut_typed_on_another_layout_edits_a_focused_retained_text_field() {
    let typed = |text| Input::KeyPressed {
        key: Key::character(text, None),
        modifiers: Modifiers::default(),
        text: Some(text),
    };
    let (endpoints, resolver) = tree_fixture();
    let mut ui = focused_search(&endpoints, &resolver);
    for input in [
        typed("a"),
        typed("b"),
        Input::KeyPressed {
            key: Key::character("\u{444}", Some('a')),
            modifiers: Modifiers::new(
                false,
                !cfg!(target_os = "macos"),
                cfg!(target_os = "macos"),
                false,
            ),
            text: None,
        },
        Input::KeyPressed {
            key: Key::Backspace,
            modifiers: Modifiers::default(),
            text: None,
        },
    ] {
        ui.input(input);
    }

    assert_eq!(ui.app().query, "");
}

#[kithara::test]
fn a_modifier_change_alone_does_not_edit_the_focused_field() {
    let (endpoints, resolver) = tree_fixture();
    let mut ui = focused_search(&endpoints, &resolver);
    ui.input(Input::ModifiersChanged(Modifiers::new(
        false, false, false, true,
    )));

    assert!(ui.app().query.is_empty());
}

#[kithara::test]
fn a_key_release_does_not_repeat_text_input() {
    let (endpoints, resolver) = tree_fixture();
    let mut ui = focused_search(&endpoints, &resolver);
    ui.input(Input::KeyPressed {
        key: Key::character("a", None),
        modifiers: Modifiers::default(),
        text: Some("a"),
    });
    ui.input(Input::KeyReleased {
        key: Key::character("a", None),
        modifiers: Modifiers::default(),
    });

    assert_eq!(ui.app().query, "a");
}

#[kithara::test]
fn controls_on_one_page_publish_only_their_own_activation() {
    let endpoints = ["fixture.one", "fixture.two", "fixture.three"]
        .into_iter()
        .fold(
            Registry::model("fixture.flag", ValueKind::Bool),
            |registry, id| registry.with(EndpointCategory::Command, id, ValueKind::Trigger),
        );
    let resolver = board();
    let mut scenario = Scenario::mount(
        Board,
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 120),
        1.0,
    );

    for (path, key) in [
        ("demo/one", "fixture.one"),
        ("demo/two", "fixture.two"),
        ("demo/three", "fixture.three"),
    ] {
        let mark = scenario.published().len();
        scenario.click(path);

        assert_eq!(
            &scenario.published()[mark..],
            [UiEvent::Write {
                key: key.to_owned(),
                value: WriteValue::Trigger,
            }]
        );
    }
}

#[kithara::test]
fn named_press_drag_and_wheel_publish_events_and_leave_a_picture() {
    const SIZE: (u32, u32) = (240, 120);

    let endpoints = interaction_endpoints();
    let resolver = interaction_board();
    let mut scenario = Scenario::mount(
        InteractionBoard {
            active: false,
            value: 0.25,
        },
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        SIZE,
        1.0,
    );
    let mut capture = scenario_capture_dir().map(|dir| {
        let offscreen = Offscreen::new(SIZE.0, SIZE.1)
            .unwrap_or_else(|error| panic!("create scenario rasteriser: {error}"));
        (dir, offscreen)
    });

    let mark = scenario.published().len();
    scenario.press("demo/fire");
    assert_eq!(
        &scenario.published()[mark..],
        [UiEvent::Write {
            key: "fixture.fire".to_owned(),
            value: WriteValue::Trigger,
        }]
    );
    photograph_scenario(&mut scenario, capture.as_mut(), "01-press", SIZE);
    let mark = scenario.published().len();
    scenario.release("demo/fire");
    assert_eq!(scenario.published().len(), mark);

    let mark = scenario.published().len();
    scenario.drag(
        "demo/dial",
        Pt { x: 0.5, y: 1.0 },
        Pt { x: 0.5, y: 0.25 },
        4,
    );
    let drag = &scenario.published()[mark..];
    let values = drag
        .iter()
        .filter_map(|event| match event {
            UiEvent::Write {
                key,
                value: WriteValue::Scalar(value),
            } if key == "fixture.dial" => Some(*value),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(values.len() > 1, "the named drag must publish every step");
    assert!(
        values.windows(2).all(|pair| pair[1] > pair[0]),
        "the named upward drag published {values:?}"
    );
    photograph_scenario(&mut scenario, capture.as_mut(), "02-drag", SIZE);

    let before = scenario.app().value;
    let mark = scenario.published().len();
    scenario.wheel("demo/dial", -1.0);
    let [
        UiEvent::Write {
            key,
            value: WriteValue::Scalar(value),
        },
    ] = &scenario.published()[mark..]
    else {
        panic!("the named wheel must publish one scalar event")
    };
    assert_eq!(key, "fixture.dial");
    assert_ne!(*value, before, "the named wheel must move the dial");
    assert_eq!(scenario.app().value, *value);
    photograph_scenario(&mut scenario, capture.as_mut(), "03-wheel", SIZE);
}

#[kithara::test]
fn a_mounted_ui_takes_its_page_colour_from_the_skin_document() {
    let endpoints = swap_endpoints();
    let resolver = resolver();
    let blue = page_skin("fixture-blue", "#123456");
    let ui = Ui::new(
        Dresser::wearing(&blue, skin()),
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 120),
        1.0,
    )
    .unwrap_or_else(|error| panic!("the fixture must mount: {error}"));

    assert_eq!(ui.background(), BLUE_PAGE);
}

/// `Config::settings` compiles documents using the passed [`UiConfig`],
/// not [`UiConfig::default`]. An undersized arena proves the passed
/// config ran, because the default arena always fits this fixture.
#[kithara::test]
fn a_passed_configuration_reaches_the_compiled_document() {
    let endpoints = swap_endpoints();
    let resolver = resolver();
    let settings = UiConfig::builder().max_arena_bytes(1).build();
    let error = Ui::new(
        Dresser::wearing(skin(), skin()),
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .settings(&settings)
            .build(),
        (240, 120),
        1.0,
    )
    .err()
    .unwrap_or_else(|| panic!("an arena too small for the fixture's document must not compile"));

    assert!(
        matches!(error, RunError::Document(UiDocError::ArenaFull { .. })),
        "{error}"
    );
}

/// `custom_kinds` in `Config::settings` must lose to [`Config::kinds`].
/// Registering kinds is code-owned, not document config. Here `settings`
/// lists `ghost-kind` while `kinds` is empty. Validating `settings`
/// would let `Ui::new` compile and mount an empty box with only a log
/// (`mount::Custom::leaf`). Checking rejection of `ghost-kind` proves
/// `kinds` wins.
#[kithara::test]
fn a_passed_configurations_custom_kinds_field_is_ignored() {
    struct Ghost;

    impl Reads for Ghost {
        fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
            None
        }
    }

    impl App for Ghost {
        fn document(&self) -> &str {
            "ghost.klayout.ron"
        }

        fn skin(&self) -> &Skin {
            skin()
        }

        fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
            with(self)
        }

        fn update(&mut self, _event: UiEvent) {}
    }

    let mut resolver = MemResolver::default();
    resolver.insert(
        "ghost.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "ghost",
            root: Module(instance: "page", source: "ghost.kmodule.ron",
                size: (w: Fill, h: Fill)))"#,
    );
    resolver.insert(
        "ghost.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "ghost", chrome: Plain,
            root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
                Custom(id: "drawn", kind: "ghost-kind",
                    size: Some((w: Shrink, h: Shrink))),
            ]))"#,
    );
    let endpoints = Registry::model("unused", ValueKind::Bool);
    let settings = UiConfig::builder()
        .custom_kinds(["ghost-kind".to_owned()].into_iter().collect())
        .build();
    let kinds = CustomKinds::default();

    let error = Ui::new(
        Ghost,
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .kinds(&kinds)
            .settings(&settings)
            .build(),
        (240, 120),
        1.0,
    )
    .err()
    .unwrap_or_else(|| panic!("a kind only settings.custom_kinds claims must not compile"));

    assert!(
        matches!(
            error,
            RunError::Document(UiDocError::UnknownCustomKind { ref kind, .. })
                if kind == "ghost-kind"
        ),
        "{error}"
    );
}

#[kithara::test]
fn a_running_ui_follows_its_application_to_another_skin() {
    let endpoints = swap_endpoints();
    let resolver = resolver();
    let blue = page_skin("fixture-blue", "#123456");
    let mut scenario = Scenario::mount(
        Dresser::wearing(skin(), &blue),
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 120),
        1.0,
    );
    assert_ne!(
        scenario.background(),
        BLUE_PAGE,
        "the fixture must open in the skin it was mounted in"
    );

    scenario.click("demo/swap");

    assert_eq!(scenario.background(), BLUE_PAGE);
}

#[kithara::test]
fn turning_to_another_skin_compiles_the_document_again() {
    let endpoints = swap_endpoints();
    let inner = resolver();
    let resolver = Counted {
        inner: &inner,
        loads: Cell::new(0),
    };
    let blue = page_skin("fixture-blue", "#123456");
    let mut scenario = Scenario::mount(
        Dresser::wearing(skin(), &blue),
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 120),
        1.0,
    );
    let mounted = resolver.loads.get();

    scenario.click("demo/swap");

    assert!(
        resolver.loads.get() > mounted,
        "turning to another skin must read the document again"
    );
}

struct Redressed<'a>(Dresser<'a>);

impl App for Redressed<'_> {
    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        self.0.reads(with)
    }

    fn tick(&mut self) {
        self.0.lit = true;
    }

    delegate::delegate! {
        to self.0 {
            fn document(&self) -> &str;
            fn skin(&self) -> &Skin;
            fn update(&mut self, event: UiEvent);
        }
    }
}

#[kithara::test]
fn a_skin_turned_outside_the_document_compiles_it_again_once() {
    let endpoints = swap_endpoints();
    let inner = resolver();
    let resolver = Counted {
        inner: &inner,
        loads: Cell::new(0),
    };
    let blue = page_skin("fixture-blue", "#123456");
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(
        Redressed(Dresser::wearing(skin(), &blue)),
        config,
        (240, 120),
        1.0,
    )
    .unwrap_or_else(|error| panic!("the dresser must mount: {error}"));
    let mounted = resolver.loads.get();

    ui.frame(Duration::from_millis(16));
    let turned = resolver.loads.get();
    ui.frame(Duration::from_millis(16));

    assert!(
        turned > mounted,
        "a skin turned outside the document must compile it again"
    );
    assert_eq!(
        resolver.loads.get(),
        turned,
        "a skin that stays on must not compile the document again"
    );
}

#[kithara::test]
fn moving_a_control_does_not_compile_the_document_again() {
    let endpoints = dial_endpoints(ValueKind::Scalar);
    let inner = one_control(
        r#"Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(49.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
    );
    let resolver = Counted {
        inner: &inner,
        loads: Cell::new(0),
    };
    let mut ui = mount(Dial::new(false), &endpoints, &resolver, (240, 120))
        .unwrap_or_else(|error| panic!("the knob must mount: {error}"));
    let mounted = resolver.loads.get();
    assert!(mounted > 0, "mounting must have compiled the document once");

    let at = |y: f32| Pt { y, x: 19.0 };
    ui.input(press(at(60.0), PointerPhase::Move));
    ui.input(press(at(60.0), PointerPhase::Down));
    for step in 1_u8..=8 {
        ui.input(press(at(60.0 - f32::from(step) * 2.5), PointerPhase::Move));
    }
    ui.input(press(at(40.0), PointerPhase::Up));

    assert!(ui.app().value > 0.5, "the drag must have moved the knob");
    assert_eq!(
        resolver.loads.get(),
        mounted,
        "the document was compiled again while the hand was on the knob"
    );
}

fn geometry(scene: &Scene) -> u64 {
    let encoding = scene.encoding();
    encoding
        .path_data
        .iter()
        .chain(&encoding.draw_data)
        .fold(0_u64, |hash, byte| {
            hash.wrapping_mul(31).wrapping_add(u64::from(*byte))
        })
}

fn scenario_capture_dir() -> Option<PathBuf> {
    let dir = env::var_os("KITHARA_UI_SCENARIO_CAPTURE").map(PathBuf::from)?;
    create_dir_all(&dir)
        .unwrap_or_else(|error| panic!("create scenario capture {}: {error}", dir.display()));
    Some(dir)
}

fn photograph_scenario(
    scenario: &mut Scenario<'_, InteractionBoard>,
    capture: Option<&mut (PathBuf, Offscreen)>,
    name: &str,
    size: (u32, u32),
) {
    let Some((dir, offscreen)) = capture else {
        return;
    };
    let background = paint_color(scenario.background());
    let frame = scenario.frame();
    let mut rgba = Vec::new();
    offscreen
        .rasterise(&frame, 1.0, background, &mut rgba)
        .unwrap_or_else(|error| panic!("rasterise scenario {name}: {error}"));
    let path = dir.join(format!("{name}.png"));
    write_png(&path, &rgba, size).unwrap_or_else(|error| panic!("write scenario {name}: {error}"));
}

fn write_png(path: &Path, rgba: &[u8], size: (u32, u32)) -> Result<(), String> {
    let file = File::create(path).map_err(|error| format!("create {}: {error}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), size.0, size.1);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(rgba))
        .map_err(|error| format!("encode {}: {error}", path.display()))
}

fn resolver() -> MemResolver {
    let mut resolver = MemResolver::default();
    for name in ["lit", "dim"] {
        resolver.insert(
            &format!("{name}.klayout.ron"),
            &format!(
                r#"(schema: "kithara.layout", version: 1, id: "{name}",
                    root: Module(
                        instance: "demo",
                        source: "{name}.kmodule.ron",
                        size: (w: Fill, h: Fill),
                    ))"#
            ),
        );
        resolver.insert(
            &format!("{name}.kmodule.ron"),
            &format!(
                r#"(schema: "kithara.module", version: 1, id: "{name}", chrome: Plain,
                    root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
                        Chip(
                            id: "swap",
                            size: Some((w: Fixed(120.0), h: Fixed(40.0))),
                            label: "SWAP",
                            read: Model(id: "fixture.lit"),
                            write: Command(id: "fixture.swap"),
                        ),
                    ]))"#
            ),
        );
    }
    resolver
}

/// The skin every fixture wears unless it is the skin itself under test.
/// Shared rather than resolved per test: resolving one embeds the fonts, and
/// the suite mounts hundreds of documents.
pub(crate) fn skin() -> &'static Skin {
    static SKIN: LazyLock<Skin> = LazyLock::new(|| {
        Skin::resolve_with_font_policy(
            builtin::skin_doc().clone(),
            builtin::text_doc(),
            &SourceUri("fixture:app-input".to_owned()),
            &builtin::resolver(),
            FontPolicy::Embedded,
        )
        .unwrap_or_else(|error| panic!("the fixture skin must resolve: {error}"))
    });
    &SKIN
}

const BLUE_PAGE: Rgba = Rgba {
    a: 1.0,
    b: 86.0 / 255.0,
    g: 52.0 / 255.0,
    r: 18.0 / 255.0,
};

fn page_skin(id: &str, bg: &str) -> Skin {
    let mut doc = builtin::skin_doc().clone();
    doc.id = DocId(id.to_owned());
    doc.palette.bg = bg.to_owned();
    Skin::resolve_with_font_policy(
        doc,
        builtin::text_doc(),
        &SourceUri("fixture:app-input".to_owned()),
        &builtin::resolver(),
        FontPolicy::Embedded,
    )
    .unwrap_or_else(|error| panic!("the fixture skin must resolve: {error}"))
}

fn mount<'a, A: App>(
    app: A,
    endpoints: &'a dyn EndpointRegistry,
    resolver: &'a dyn SourceResolver,
    size: (u32, u32),
) -> Result<Ui<'a, A>, RunError> {
    Ui::new(
        app,
        Config::builder()
            .endpoints(endpoints)
            .resolver(resolver)
            .text(builtin::text_doc())
            .build(),
        size,
        1.0,
    )
}

fn centre(rect: Rect) -> Pt {
    Pt {
        x: rect.x + rect.w / 2.0,
        y: rect.y + rect.h / 2.0,
    }
}

fn press(at: Pt, phase: PointerPhase) -> Input<'static> {
    Input::Pointer(PointerInput::new(MOUSE, None, phase, Some(at), 1))
}

#[kithara::test]
fn a_hover_hands_the_runner_the_cursor_under_the_pointer() {
    let endpoints = dial_endpoints(ValueKind::Scalar);
    let resolver = one_control(
        r#"Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(49.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
    );
    let mut ui = mount(Dial::new(false), &endpoints, &resolver, (240, 120))
        .unwrap_or_else(|error| panic!("the knob must mount: {error}"));
    ui.take_cursor();

    ui.input(press(Pt { x: 19.0, y: 60.0 }, PointerPhase::Move));

    assert_eq!(
        ui.take_cursor(),
        Some(CursorIcon::NsResize),
        "a hover over the knob must hand the runner the shape the knob asks for"
    );
}

#[derive(Default)]
struct Menu {
    group: bool,
    open: bool,
    picked: bool,
}

impl Reads for Menu {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        match id {
            "fixture.menu" => Some(ReadValue::Bool(self.open)),
            "fixture.group_hidden" => Some(ReadValue::Bool(!self.group)),
            _ => None,
        }
    }
}

impl App for Menu {
    fn document(&self) -> &str {
        "one.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn update(&mut self, event: UiEvent) {
        if triggers(&event, "fixture.pick") {
            self.picked = true;
        } else if triggers(&event, "fixture.group") {
            self.picked = true;
            self.group = !self.group;
        } else if triggers(&event, "fixture.toggle") {
            self.open = !self.open;
        }
    }
}

fn menu_endpoints() -> Registry {
    Registry::model("fixture.menu", ValueKind::Bool)
        .with(
            EndpointCategory::Model,
            "fixture.group_hidden",
            ValueKind::Bool,
        )
        .with(
            EndpointCategory::Command,
            "fixture.toggle",
            ValueKind::Trigger,
        )
        .with(
            EndpointCategory::Command,
            "fixture.pick",
            ValueKind::Trigger,
        )
        .with(
            EndpointCategory::Command,
            "fixture.group",
            ValueKind::Trigger,
        )
        .with(
            EndpointCategory::Parameter,
            "fixture.rate",
            ValueKind::Scalar,
        )
}

const MENU: &str = r#"Popover(id: "menu", open: Model(id: "fixture.menu"), align: Start,
    anchor: Pressable(id: "burger", press: Command(id: "fixture.toggle"),
        child: Spacer(id: "anchor", size: Some((w: Fixed(40.0), h: Fixed(20.0))))),
    content: Column(id: "surface", size: (w: Fixed(100.0), h: Shrink), gap: 0.0, children: [
        Pressable(id: "inside", press: Command(id: "fixture.pick"),
            child: Spacer(id: "content", size: Some((w: Fixed(100.0), h: Fixed(60.0))))),
        Pressable(id: "close", press: Command(id: "fixture.toggle"),
            child: Spacer(id: "shut", size: Some((w: Fixed(100.0), h: Fixed(20.0))))),
    ]))"#;

fn with_document(control: &str, check: impl FnOnce(Ui<'_, Menu>)) {
    let endpoints = menu_endpoints();
    let resolver = one_control(control);
    let ui = mount(Menu::default(), &endpoints, &resolver, (240, 120))
        .unwrap_or_else(|error| panic!("the menu fixture must mount: {error}"));
    check(ui);
}

fn press_at<A: App>(ui: &mut Ui<'_, A>, at: Pt) {
    ui.input(press(at, PointerPhase::Move));
    ui.input(press(at, PointerPhase::Down));
    ui.input(press(at, PointerPhase::Up));
}

fn press_the_anchor(ui: &mut Ui<'_, Menu>) {
    let anchor = ui
        .rect_of("demo/anchor")
        .unwrap_or_else(|| panic!("the anchor the menu hangs on must be laid out"));
    press_at(ui, centre(anchor));
}

fn press_the_close_row(ui: &mut Ui<'_, Menu>) {
    let row = ui
        .rect_of("demo/shut")
        .unwrap_or_else(|| panic!("the open menu must lay its close row out"));
    press_at(ui, centre(row));
}

fn drawn_shapes<A: App>(ui: &mut Ui<'_, A>) -> u32 {
    ui.scene()
        .unwrap_or_else(|error| panic!("the menu fixture must draw: {error}"))
        .encoding()
        .n_paths
}

fn menu_bar(instance: &str, band: &str) -> String {
    format!(
        r#"({band} node: Module(instance: "{instance}", source: "one.kmodule.ron",
            size: (w: Fill, h: Fixed(42.0))))"#
    )
}

/// Hangs one menu on `bars` anchors and shows whichever bar fits.
/// Mirrors the wide and narrow app bar strips.
///
/// Every bar reads the one flag, so a press on the standing burger opens them
/// all as far as the document is concerned.
fn banded_bars(bars: &[String]) -> MemResolver {
    let mut resolver = MemResolver::default();
    let mut cells = bars.join(",\n                ");
    cells.push_str(
        r#",
                (weight: 1.0, node: Module(instance: "body", source: "body.kmodule.ron",
                    size: (w: Fill, h: Fill)))"#,
    );
    resolver.insert(
        "one.klayout.ron",
        &format!(
            r#"(schema: "kithara.layout", version: 1, id: "one",
                root: Split(axis: Vertical, measure: Height, size: (w: Fill, h: Fill),
                    children: [{cells}]))"#
        ),
    );
    resolver.insert(
        "one.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1, id: "gallery-knobs", chrome: Plain,
                root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [{MENU}]))"#
        ),
    );
    resolver.insert(
        "body.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "body", chrome: Plain,
            root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: []))"#,
    );
    resolver
}

fn with_bars(bars: &[String], check: impl FnOnce(Ui<'_, Menu>)) {
    let endpoints = menu_endpoints();
    let resolver = banded_bars(bars);
    let mut ui = mount(Menu::default(), &endpoints, &resolver, (400, 400))
        .unwrap_or_else(|error| panic!("the banded fixture must mount: {error}"));
    let anchor = ui
        .rect_of("narrow/anchor")
        .unwrap_or_else(|| panic!("the bar the room reaches must be laid out"));
    press_at(
        &mut ui,
        Pt {
            x: anchor.x + anchor.w / 2.0,
            y: anchor.y + anchor.h / 2.0,
        },
    );
    assert!(
        ui.app().open,
        "the press on the standing burger must reach the application"
    );
    check(ui);
}

fn narrow_bar() -> String {
    menu_bar("narrow", "until: Some(493.0),")
}

fn wide_bar() -> String {
    menu_bar("wide", "from: 493.0,")
}

#[kithara::test]
fn a_menu_whose_anchor_stands_aside_stays_out_of_the_picture() {
    let mut both = 0;
    let mut alone = 0;
    with_bars(&[narrow_bar(), wide_bar()], |mut ui| {
        both = drawn_shapes(&mut ui);
    });
    with_bars(&[narrow_bar()], |mut ui| alone = drawn_shapes(&mut ui));

    assert_eq!(
        both, alone,
        "a document carrying a second bar the room never reached drew {both} shapes where the \
         same document without it drew {alone}: the menu hanging on the anchor that stands aside \
         opened as well"
    );
}

#[kithara::test]
fn a_menu_whose_anchor_stands_aside_takes_no_box() {
    with_bars(&[narrow_bar(), wide_bar()], |ui| {
        assert_eq!(
            ui.rect_of("wide/content").map(|rect| (rect.w, rect.h)),
            Some((0.0, 0.0)),
            "the menu hanging on the bar the room never reached took a box of its own"
        );
    });
}

#[kithara::test]
#[case::narrow(120, 0.0)]
#[case::wide(240, 60.0)]
fn a_path_two_branches_share_follows_the_branch_that_stands(#[case] width: u32, #[case] x: f32) {
    /// A banner that measures its room. Both branches hold the same title, so
    /// both tag its path; the wide branch sets it after a 60-wide gutter.
    const ADAPTIVE_TITLE: &str = r#"Adaptive(id: "banner", measure: Width, size: (w: Fill, h: Fill),
    base: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
        Text(id: "title", size: (w: Fixed(80.0), h: Fixed(20.0)), style: MicroLabel, label: "TITLE"),
    ]),
    steps: [(from: 200.0, node: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
        Spacer(id: "gutter", size: Some((w: Fixed(60.0), h: Fixed(20.0)))),
        Text(id: "title", size: (w: Fixed(80.0), h: Fixed(20.0)), style: MicroLabel, label: "TITLE"),
    ]))])"#;

    let endpoints = menu_endpoints();
    let resolver = one_control(ADAPTIVE_TITLE);
    let ui = mount(Menu::default(), &endpoints, &resolver, (width, 120))
        .unwrap_or_else(|error| panic!("the adaptive banner must mount: {error}"));
    let title = ui
        .rect_of("demo/title")
        .unwrap_or_else(|| panic!("the standing title must be laid out"));

    assert_eq!(
        (title.x, title.w, title.h),
        (x, 80.0, 20.0),
        "the title path named a branch the room does not reach"
    );
}

#[kithara::test]
fn the_menu_whose_anchor_stands_hangs_below_it() {
    with_bars(&[narrow_bar(), wide_bar()], |ui| {
        let anchor = ui
            .rect_of("narrow/anchor")
            .unwrap_or_else(|| panic!("the standing anchor must keep its box"));
        let content = ui
            .rect_of("narrow/content")
            .unwrap_or_else(|| panic!("the standing menu must take a box"));
        assert!(
            content.y >= anchor.y + anchor.h,
            "the open menu stands at y={} over the anchor it hangs on, which ends at y={}",
            content.y,
            anchor.y + anchor.h
        );
    });
}

fn menu_pictures() -> [u32; 3] {
    let mut drawn = [0; 3];
    with_document(MENU, |mut ui| {
        drawn[0] = drawn_shapes(&mut ui);

        press_the_anchor(&mut ui);
        assert!(
            ui.app().open,
            "the press on the anchor must reach the application"
        );
        drawn[1] = drawn_shapes(&mut ui);

        press_the_close_row(&mut ui);
        assert!(
            !ui.app().open,
            "the press on the close row must reach the application and shut the menu"
        );
        drawn[2] = drawn_shapes(&mut ui);
    });
    drawn
}

#[kithara::test]
fn a_menu_the_document_holds_shut_draws_nothing_of_its_own() {
    const NO_MENU: &str = r#"Pressable(id: "burger", press: Command(id: "fixture.toggle"),
    child: Spacer(id: "anchor", size: Some((w: Fixed(40.0), h: Fixed(20.0)))))"#;

    let mut shut = 0;
    let mut bare = 0;
    with_document(MENU, |mut ui| shut = drawn_shapes(&mut ui));
    with_document(NO_MENU, |mut ui| bare = drawn_shapes(&mut ui));

    assert_eq!(
        shut, bare,
        "a menu the document holds shut must leave the same picture as no menu at all"
    );
}

#[kithara::test]
fn opening_a_menu_puts_its_surface_in_the_picture() {
    let [shut, open, _] = menu_pictures();

    assert!(
        open > shut,
        "the application opened the menu, so the host it is embedded in must draw the surface it \
         mounted for it: shut drew {shut} shapes, open drew {open}"
    );
}

#[kithara::test]
fn closing_a_menu_takes_its_surface_out_of_the_picture_again() {
    let [shut, _, shut_again] = menu_pictures();

    assert_eq!(
        shut_again, shut,
        "a menu the application closed must leave the picture exactly as it found it"
    );
}

#[kithara::test]
fn a_shut_menu_takes_no_press_over_the_room_its_surface_filled() {
    with_document(MENU, |mut ui| {
        press_the_anchor(&mut ui);
        let surface = ui
            .rect_of("demo/content")
            .unwrap_or_else(|| panic!("an open menu must lay its content out"));
        let anchor = ui
            .rect_of("demo/anchor")
            .unwrap_or_else(|| panic!("the anchor the menu hangs on must be laid out"));
        let at = Pt {
            x: surface.x + surface.w / 2.0,
            y: surface.y + surface.h / 2.0,
        };
        assert!(
            at.x < anchor.x
                || at.x >= anchor.x + anchor.w
                || at.y < anchor.y
                || at.y >= anchor.y + anchor.h,
            "the fixture must offer a point the menu covers and the burger does not: \
             surface {surface:?}, anchor {anchor:?}"
        );
        press_the_close_row(&mut ui);
        assert!(
            !ui.app().open,
            "the press on the close row must shut the menu again"
        );

        press_at(&mut ui, at);

        assert!(
            !ui.app().picked,
            "a menu the document holds shut must take no press over the room its surface filled \
             while it was open"
        );
    });
}

#[kithara::test]
fn a_press_inside_an_open_menu_reaches_the_application() {
    with_document(MENU, |mut ui| {
        press_the_anchor(&mut ui);
        assert!(ui.app().open, "the press on the anchor must open the menu");
        let surface = ui
            .rect_of("demo/content")
            .unwrap_or_else(|| panic!("an open menu must lay its content out"));

        press_at(
            &mut ui,
            Pt {
                x: surface.x + surface.w / 2.0,
                y: surface.y + surface.h / 2.0,
            },
        );

        assert!(
            ui.app().picked,
            "a press on the control an open menu holds must reach the application"
        );
    });
}

fn with_grouped_menu(check: impl FnOnce(Ui<'_, Menu>)) {
    const GROUPED_MENU: &str = r#"Popover(id: "menu", open: Model(id: "fixture.menu"), align: Start,
    anchor: Pressable(id: "burger", press: Command(id: "fixture.toggle"),
        child: Spacer(id: "anchor", size: Some((w: Fixed(40.0), h: Fixed(20.0))))),
    content: Column(id: "surface", size: (w: Fixed(140.0), h: Shrink), gap: 0.0, children: [
        Pressable(id: "head", press: Command(id: "fixture.group"),
            child: Row(size: (w: Fill, h: Fixed(26.0)), pad_x: 10.0, gap: 8.0, children: [
                Text(id: "head-caret", style: MicroLabel, label: ">"),
                Text(id: "head-label", size: (w: Fill, h: Fill), style: MicroLabel,
                    label: "MODULES"),
            ])),
        Optional(id: "block", hidden: Model(id: "fixture.group_hidden"),
            child: Spacer(id: "body", size: Some((w: Fill, h: Fixed(40.0))))),
        Row(id: "tail", size: (w: Fill, h: Fixed(26.0)), pad_x: 10.0, gap: 8.0, children: [
            Text(id: "tail-label", size: (w: Fill, h: Fill), style: MicroLabel,
                label: "SAVED"),
        ]),
    ]))"#;

    let endpoints = menu_endpoints();
    let resolver = one_control(GROUPED_MENU);
    let mut ui = mount(Menu::default(), &endpoints, &resolver, (320, 260))
        .unwrap_or_else(|error| panic!("the grouped menu fixture must mount: {error}"));
    press_the_anchor(&mut ui);
    assert!(
        ui.app().open,
        "the press on the anchor must open the grouped menu"
    );
    check(ui);
}

fn press_the_heading(ui: &mut Ui<'_, Menu>) {
    let head = ui
        .rect_of("demo/head-label")
        .unwrap_or_else(|| panic!("the open menu must lay its group heading out"));
    press_at(ui, centre(head));
}

#[kithara::test]
fn a_press_on_a_group_heading_reaches_the_application() {
    with_grouped_menu(|mut ui| {
        press_the_heading(&mut ui);

        assert!(
            ui.app().picked,
            "a press on the heading of a group the open menu holds must reach the application"
        );
    });
}

const BLOCK_HEIGHT: f32 = 40.0;

fn tail_top(ui: &Ui<'_, Menu>) -> f32 {
    ui.rect_of("demo/tail-label")
        .unwrap_or_else(|| panic!("the row below the group must stand in the open menu"))
        .y
}

#[kithara::test]
fn opening_a_group_puts_its_block_in_the_open_menu() {
    with_grouped_menu(|mut ui| {
        let shut = tail_top(&ui);

        press_the_heading(&mut ui);

        assert_eq!(
            tail_top(&ui) - shut,
            BLOCK_HEIGHT,
            "the block the press opened must take its own height inside the open menu"
        );
    });
}

#[derive(Default)]
struct Bare;

impl Reads for Bare {
    fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
        None
    }
}

impl App for Bare {
    fn document(&self) -> &str {
        "one.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn update(&mut self, _event: UiEvent) {}
}

#[kithara::test]
fn a_hand_over_the_hero_wave_takes_its_information_strip_out_of_the_picture() {
    const HERO_WAVE: &str = r#"Wave(id: "wave", style: Hero,
    size: Some((w: Fill, h: Fill)))"#;

    let endpoints = menu_endpoints();
    let resolver = one_control(HERO_WAVE);
    let mut ui = mount(Bare, &endpoints, &resolver, (400, 200))
        .unwrap_or_else(|error| panic!("the hero wave fixture must mount: {error}"));
    let idle = drawn_shapes(&mut ui);
    let wave = ui
        .rect_of("demo/wave")
        .unwrap_or_else(|| panic!("the hero wave must be laid out"));

    ui.input(press(
        Pt {
            x: wave.x + wave.w / 2.0,
            y: wave.y + 4.0,
        },
        PointerPhase::Move,
    ));

    assert_ne!(
        drawn_shapes(&mut ui),
        idle,
        "a hand resting on the hero wave must take its information strip out of the picture"
    );
}

#[derive(Default)]
struct Stepped {
    steps: Vec<f32>,
}

impl Reads for Stepped {
    fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
        None
    }
}

impl App for Stepped {
    fn document(&self) -> &str {
        "one.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn update(&mut self, event: UiEvent) {
        if let UiEvent::Write {
            key,
            value: WriteValue::Step(step),
        } = event
            && key == "fixture.rate"
        {
            self.steps.push(step);
        }
    }
}

#[kithara::test]
fn a_wheel_over_a_writing_row_steps_the_value_it_names() {
    const WHEEL_ROW: &str = r#"Row(id: "tempo", gap: 7.0, pad_x: 11.0,
    size: (w: Fill, h: Fill), write: Parameter(id: "fixture.rate"), children: [
        Text(id: "tempo-label", style: MicroLabel, label: "TEMPO"),
    ])"#;

    let endpoints = menu_endpoints();
    let resolver = one_control(WHEEL_ROW);
    let mut ui = mount(Stepped::default(), &endpoints, &resolver, (300, 60))
        .unwrap_or_else(|error| panic!("the wheel surface fixture must mount: {error}"));
    let row = ui
        .rect_of("demo/tempo-label")
        .unwrap_or_else(|| panic!("the tempo row must be laid out"));
    ui.input(press(
        Pt {
            x: row.x + row.w / 2.0,
            y: row.y + row.h / 2.0,
        },
        PointerPhase::Move,
    ));

    ui.input(Input::Wheel(Scroll::Lines { x: 0.0, y: -1.0 }));

    assert_eq!(
        ui.app().steps,
        [1.0],
        "a detent on the row that names what it writes must reach the application as one step"
    );
}

const PARAGRAPH: &str = "a paragraph longer than the narrow column it stands in";

#[kithara::test]
fn a_wrapping_paragraph_takes_the_height_of_its_lines() {
    let endpoints = menu_endpoints();
    let resolver = one_control(&format!(
        r#"Column(id: "column", size: (w: Fixed(120.0), h: Fill), gap: 0.0, pad: 0.0, children: [
            Text(id: "paragraph", size: (w: Fill, h: Shrink), style: Body, label: "{PARAGRAPH}"),
            Spacer(id: "after", size: Some((w: Fixed(10.0), h: Fixed(10.0)))),
        ])"#
    ));
    let ui = mount(Menu::default(), &endpoints, &resolver, (300, 200))
        .unwrap_or_else(|error| panic!("the paragraph column must mount: {error}"));
    let mut text = TextContext::new().unwrap_or_else(|error| panic!("{error}"));
    let lines = text.shape(PARAGRAPH, skin().text.body, Some(120.0));
    let rect = |path: &str| {
        ui.rect_of(path)
            .unwrap_or_else(|| panic!("{path} must be laid out"))
    };
    let (paragraph, after) = (rect("demo/paragraph"), rect("demo/after"));

    assert!(
        lines.height() > text.shape(PARAGRAPH, skin().text.body, None).height(),
        "the paragraph must not fit the column on one line"
    );
    assert_eq!(
        (paragraph.h, after.y),
        (lines.height().round(), lines.height().round()),
        "a wrapped paragraph must take the height of its lines, and push what follows below them"
    );
}

struct Reworded {
    words: &'static str,
    next: &'static str,
}

impl Reads for Reworded {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        (endpoint == "fixture.words").then_some(ReadValue::Text(self.words))
    }
}

impl App for Reworded {
    fn document(&self) -> &str {
        "one.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn tick(&mut self) {
        self.words = self.next;
    }

    fn update(&mut self, _event: UiEvent) {}
}

#[kithara::test]
fn a_reworded_paragraph_that_wraps_to_more_lines_moves_what_follows() {
    const FEWER: &str = "AAA AA AAA AA";
    const MORE: &str = "AAA AAA AA AA";
    let mut text = TextContext::new().unwrap_or_else(|error| panic!("{error}"));
    let role = skin().text.body;
    let room = text.shape("AAA AA", role, None).width().ceil() + 1.0;
    let (fewer, more) = (
        text.shape(FEWER, role, Some(room)),
        text.shape(MORE, role, Some(room)),
    );
    let endpoints = Registry::model("fixture.words", ValueKind::Text);
    let resolver = one_control(&format!(
        r#"Column(id: "column", size: (w: Fixed({room:.1}), h: Fill), gap: 0.0, pad: 0.0, children: [
            Text(id: "paragraph", size: (w: Fill, h: Shrink), style: Body, read: Model(id: "fixture.words")),
            Spacer(id: "after", size: Some((w: Fixed(10.0), h: Fixed(10.0)))),
        ])"#
    ));
    let mut ui = Ui::new(
        Reworded {
            words: FEWER,
            next: MORE,
        },
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (300, 200),
        1.0,
    )
    .unwrap_or_else(|error| panic!("the reworded column must mount: {error}"));
    let after = |ui: &Ui<'_, Reworded>| {
        ui.rect_of("demo/after")
            .unwrap_or_else(|| panic!("what follows the paragraph must be laid out"))
            .y
    };
    let before = after(&ui);

    ui.frame(Duration::from_millis(16));

    let mut line = |words: &str| {
        let run = text.shape(words, role, None);
        (run.width(), run.height())
    };
    assert_eq!(
        line(FEWER),
        line(MORE),
        "both wordings must set to one line of the same size"
    );
    assert!(
        more.height() > fewer.height(),
        "the second wording must wrap to more lines"
    );
    assert_eq!(
        (before, after(&ui)),
        (fewer.height().round(), more.height().round()),
        "a paragraph reworded to more lines must push what follows below them"
    );
}

static TRACKS: LazyLock<Vec<TableRow<'static>>> = LazyLock::new(|| {
    ["One", "Two", "Three"]
        .into_iter()
        .map(|title| {
            TableRow::new(vec![TableCell::text("title", title)], false).with_drag(Cow::Owned(
                BTreeMap::from([("source".to_owned(), format!("file:///{title}.mp3"))]),
            ))
        })
        .collect()
});

struct Carry;

impl Reads for Carry {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        (id == "fixture.tracks").then(|| ReadValue::Table(&TRACKS))
    }
}

impl App for Carry {
    fn document(&self) -> &str {
        "carry.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn update(&mut self, _event: UiEvent) {}
}

fn carry_endpoints() -> Registry {
    Registry::model("fixture.tracks", ValueKind::Table).with(
        EndpointCategory::Command,
        "fixture.load",
        ValueKind::Record,
    )
}

fn carry_document() -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "carry.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "carry", resize_edges: true,
            root: Split(axis: Horizontal, children: [
                (node: Module(instance: "library", source: "library.kmodule.ron",
                    size: (w: Fixed(200.0), h: Fill))),
                (node: Module(instance: "deck", source: "deck.kmodule.ron",
                    size: (w: Fixed(100.0), h: Fill))),
                (weight: 1.0, node: Module(instance: "body", source: "body.kmodule.ron",
                    size: (w: Fill, h: Fill))),
            ]))"#,
    );
    resolver.insert(
        "library.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "library", chrome: Plain,
            root: Column(gap: 0.0, pad: 0.0, size: (w: Fill, h: Fill), children: [
                Table(id: "tracks", size: (w: Fill, h: Fill), read: Model(id: "fixture.tracks"),
                    columns: [(id: "title", label: "TITLE", style: Primary, width: 180.0)]),
            ]))"#,
    );
    resolver.insert(
        "deck.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "deck", chrome: Plain,
            drop: Some((write: Command(id: "fixture.load"))),
            root: Column(gap: 0.0, pad: 0.0, size: (w: Fill, h: Fill), children: [
                Spacer(id: "face", size: Some((w: Fill, h: Fill))),
            ]))"#,
    );
    resolver.insert(
        "body.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "body", chrome: Plain,
            root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: []))"#,
    );
    resolver
}

const BARE: Pt = Pt { x: 350.0, y: 150.0 };

fn with_carry(check: impl FnOnce(Ui<'_, Carry>)) {
    const CARRY_WINDOW: (u32, u32) = (400, 200);

    let endpoints = carry_endpoints();
    let resolver = carry_document();
    let ui = mount(Carry, &endpoints, &resolver, CARRY_WINDOW)
        .unwrap_or_else(|error| panic!("the carrying fixture must mount: {error}"));
    check(ui);
}

fn pick_up(ui: &mut Ui<'_, Carry>) {
    const PICK_UP: Pt = Pt { x: 60.0, y: 60.0 };

    ui.input(press(PICK_UP, PointerPhase::Move));
    ui.input(press(PICK_UP, PointerPhase::Down));
    for at in [Pt { x: 64.0, y: 62.0 }, Pt { x: 150.0, y: 80.0 }] {
        ui.input(press(at, PointerPhase::Move));
    }
}

fn carrying_pictures() -> [u32; 3] {
    let mut drawn = [0; 3];
    with_carry(|mut ui| {
        ui.input(press(BARE, PointerPhase::Move));
        drawn[0] = drawn_shapes(&mut ui);

        pick_up(&mut ui);
        ui.input(press(BARE, PointerPhase::Move));
        drawn[1] = drawn_shapes(&mut ui);

        ui.input(press(BARE, PointerPhase::Up));
        ui.input(press(BARE, PointerPhase::Move));
        drawn[2] = drawn_shapes(&mut ui);
    });
    drawn
}

fn settle_frame(ui: &mut Ui<'_, Carry>) -> u64 {
    ui.frame(Duration::from_millis(16));
    let drawn = geometry(
        ui.render()
            .unwrap_or_else(|error| panic!("the carrying fixture must draw: {error}"))
            .scene(),
    );
    let _ = ui.complete_frame();
    drawn
}

struct Moved {
    asked: bool,
    redrawn: bool,
}

fn moving_the_pointer(carrying: bool) -> Moved {
    let mut moved = Moved {
        asked: false,
        redrawn: false,
    };
    with_carry(|mut ui| {
        if carrying {
            pick_up(&mut ui);
        }
        let before = settle_frame(&mut ui);

        ui.input(press(BARE, PointerPhase::Move));

        moved.asked = ui.needs_frame();
        moved.redrawn = settle_frame(&mut ui) != before;
    });
    moved
}

#[kithara::test]
fn a_carried_track_asks_for_a_frame_as_the_pointer_moves() {
    let moved = moving_the_pointer(true);

    assert!(
        moved.asked && moved.redrawn,
        "a track is drawn under the pointer, so it has to follow it: a window carrying one must \
         paint it again where the pointer moved (asked {}, redrawn {})",
        moved.asked,
        moved.redrawn
    );
}

#[kithara::test]
fn an_empty_pointer_asks_for_no_frame_as_it_moves() {
    assert!(
        !moving_the_pointer(false).asked,
        "a pointer carrying nothing draws nothing that follows it, so moving it must leave the \
         host with nothing to paint"
    );
}

#[kithara::test]
fn a_track_the_pointer_picks_up_is_drawn_under_it() {
    let [empty, carrying, _] = carrying_pictures();

    assert!(
        carrying > empty,
        "the pointer is carrying a track, so the host must draw it: an empty pointer drew \
         {empty} shapes, a carrying one drew {carrying}"
    );
}

#[kithara::test]
fn a_track_the_pointer_puts_down_is_taken_out_of_the_picture_again() {
    let [empty, _, put_down] = carrying_pictures();

    assert_eq!(
        put_down, empty,
        "a pointer carrying nothing must leave the picture exactly as it found it"
    );
}

#[kithara::test]
fn scene_keeps_the_public_single_redraw_signature() {
    let endpoints = dial_endpoints(ValueKind::Scalar);
    let resolver = one_control(r#"Spacer(id: "scene", size: Some((w: Fill, h: Fill)))"#);
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(Dial::new(false), config, (240, 120), 1.0)
        .unwrap_or_else(|error| panic!("the scene fixture must mount: {error}"));

    let scene: Result<Scene, RunError> = ui.scene();

    let _scene = scene.unwrap_or_else(|error| panic!("the compatibility scene must draw: {error}"));
}

#[kithara::test]
fn an_idle_ui_skips_its_following_frame() {
    let endpoints = dial_endpoints(ValueKind::Scalar);
    let resolver = one_control(r#"Spacer(id: "idle", size: Some((w: Fill, h: Fill)))"#);
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(Dial::new(false), config, (240, 120), 1.0)
        .unwrap_or_else(|error| panic!("the idle fixture must mount: {error}"));

    assert!(ui.needs_frame(), "the mounted document must paint once");
    ui.frame(Duration::from_millis(16));
    ui.render()
        .unwrap_or_else(|error| panic!("the idle fixture must draw: {error}"));
    let _ = ui.complete_frame();
    assert!(
        !ui.needs_frame(),
        "the completed frame must leave no paint pending"
    );

    ui.frame(Duration::from_millis(16));

    assert!(
        !ui.needs_frame(),
        "an idle animation tick must not make the host rasterise and present again"
    );
}

#[kithara::test]
fn a_tick_refreshes_non_vis_reads_without_remounting() {
    let endpoints = dial_endpoints(ValueKind::Scalar);
    let resolver = one_control(
        r#"Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(49.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
    );
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(TickingDial { value: 0.25 }, config, (240, 120), 1.0)
        .unwrap_or_else(|error| panic!("the ticking knob must mount: {error}"));
    let before = geometry(
        ui.render()
            .unwrap_or_else(|error| panic!("the ticking knob must draw: {error}"))
            .scene(),
    );
    let _ = ui.complete_frame();
    assert!(!ui.needs_frame());

    ui.frame(Duration::from_millis(16));

    assert!(
        ui.needs_frame(),
        "a changed ordinary read must request paint on the tick that changed it"
    );
    let after = geometry(
        ui.render()
            .unwrap_or_else(|error| panic!("the refreshed knob must draw: {error}"))
            .scene(),
    );
    assert_ne!(
        before, after,
        "the tick changed the value but not its picture"
    );
}

#[kithara::test]
fn resize_from_one_to_two_x_keeps_layout_geometry_logical() {
    let endpoints = dial_endpoints(ValueKind::Scalar);
    let resolver = one_control(r#"Spacer(id: "scaled", size: Some((w: Fill, h: Fill)))"#);
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(Dial::new(false), config, (240, 120), 1.0)
        .unwrap_or_else(|error| panic!("the scale fixture must mount: {error}"));
    ui.render()
        .unwrap_or_else(|error| panic!("the 1x fixture must draw: {error}"));
    let expected = Rect {
        x: 0.0,
        y: 0.0,
        w: 240.0,
        h: 120.0,
    };
    assert_eq!(ui.rect_of("demo/scaled"), Some(expected));

    ui.resize((480, 240), 2.0);
    ui.render()
        .unwrap_or_else(|error| panic!("the 2x fixture must draw: {error}"));

    assert_eq!(
        ui.rect_of("demo/scaled"),
        Some(expected),
        "physical resize and rescale must preserve the 240x120 logical layout"
    );
}

#[kithara::test]
fn a_press_on_a_control_reaches_the_application_and_redraws_the_new_document() {
    let endpoints = swap_endpoints();
    let resolver = resolver();
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut scenario = Scenario::mount(Swapper::default(), config, (240, 120), 1.0);
    assert_eq!(scenario.app().document(), "dim.klayout.ron");

    scenario.click("demo/swap");

    assert_eq!(
        scenario.published(),
        [UiEvent::Write {
            key: "fixture.swap".to_owned(),
            value: WriteValue::Trigger,
        }],
        "a press inside the chip must reach the application exactly once"
    );
    assert_eq!(
        scenario.app().document(),
        "lit.klayout.ron",
        "the application swapped documents, so the next frame must draw the new one"
    );
    let _scene = scenario.scene();
}

#[kithara::test]
fn a_host_that_swaps_documents_draws_the_new_one_from_the_filled_pools() {
    let endpoints = swap_endpoints();
    let resolver = resolver();
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut scenario = Scenario::mount(Swapper::default(), config, (240, 120), 1.0);
    let _first = scenario.scene();

    scenario.click("demo/swap");
    let _second = scenario.scene();

    let stats = scenario.draw_pool_stats();
    assert!(
        stats.home_hits + stats.steal_hits > 0,
        "the swapped-in document must have taken buffers the first one returned, got {stats:?}"
    );
}

struct Draggable {
    control: &'static str,
    from: Pt,
    to: Pt,
}

const DRAGGED: [Draggable; 5] = [
    Draggable {
        control: r#"VuVertical(id: "dial", ticks: true, size: (w: Fixed(38.0), h: Fixed(120.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
        from: Pt { x: 30.0, y: 100.0 },
        to: Pt { x: 30.0, y: 40.0 },
    },
    Draggable {
        control: r#"VuStereo(id: "dial", size: (w: Fixed(220.0), h: Fixed(40.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
        from: Pt { x: 20.0, y: 60.0 },
        to: Pt { x: 200.0, y: 60.0 },
    },
    Draggable {
        control: r#"Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(49.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
        from: Pt { x: 19.0, y: 60.0 },
        to: Pt { x: 19.0, y: 40.0 },
    },
    Draggable {
        control: r#"Fader(id: "dial", size: (w: Fixed(220.0), h: Fixed(34.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
        from: Pt { x: 20.0, y: 60.0 },
        to: Pt { x: 200.0, y: 60.0 },
    },
    Draggable {
        control: r#"Crossfader(id: "dial", ticks: true, size: (w: Fixed(220.0), h: Fixed(64.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
        from: Pt { x: 20.0, y: 60.0 },
        to: Pt { x: 200.0, y: 60.0 },
    },
];

#[kithara::test]
fn dragging_a_control_moves_it_for_the_whole_gesture() {
    for control in &DRAGGED {
        let dragged = drag(control);

        assert!(
            dragged.seen.windows(2).all(|pair| pair[1] > pair[0]),
            "dragging must raise {} every step, but it read {:?}",
            control.control,
            dragged.seen
        );
    }
}

#[kithara::test]
fn dragging_a_knob_by_path_publishes_a_run_of_rising_values() {
    let endpoints = dial_endpoints(ValueKind::Scalar);
    let resolver = one_control(
        r#"Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(49.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
    );
    let mut scenario = Scenario::mount(
        Dial::new(false),
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 120),
        1.0,
    );
    let mark = scenario.published().len();

    scenario.drag("demo/dial", Pt { x: 0.5, y: 1.0 }, Pt { x: 0.5, y: 0.0 }, 4);
    let values = scenario.published()[mark..]
        .iter()
        .filter_map(|event| match event {
            UiEvent::Write {
                key,
                value: WriteValue::Scalar(value),
            } if key == "fixture.dial" => Some(*value),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert!(values.len() > 1, "the drag must publish a run of values");
    assert!(
        values.windows(2).all(|pair| pair[1] > pair[0]),
        "dragging upward must raise every value, but it published {values:?}"
    );
}

#[kithara::test]
fn a_dragged_control_redraws_on_every_step_not_only_on_release() {
    for control in &DRAGGED {
        let dragged = drag(control);

        assert!(
            dragged.drawn.windows(2).all(|pair| pair[1] != pair[0]),
            "{} drew the same frame twice while the pointer kept moving",
            control.control
        );
    }
}

#[kithara::test]
fn controls_sharing_an_endpoint_move_together_during_the_gesture() {
    let endpoints = dial_endpoints(ValueKind::Scalar);
    let resolver = one_control(
        r#"Knob(id: "a", size: (w: Fixed(38.0), h: Fixed(49.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")),
           Knob(id: "b", size: (w: Fixed(38.0), h: Fixed(49.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
    );
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(Dial::new(false), config, (240, 120), 1.0)
        .unwrap_or_else(|error| panic!("the pair must mount: {error}"));
    ui.frame(Duration::from_millis(16));
    let before = geometry(
        ui.render()
            .unwrap_or_else(|error| panic!("the pair must draw: {error}"))
            .scene(),
    );

    let grip = Pt { x: 19.0, y: 60.0 };
    let moved = Pt { x: 19.0, y: 40.0 };
    ui.input(press(grip, PointerPhase::Move));
    ui.input(press(grip, PointerPhase::Down));
    ui.input(press(moved, PointerPhase::Move));
    let mid = geometry(
        ui.render()
            .unwrap_or_else(|error| panic!("the pair must draw mid-drag: {error}"))
            .scene(),
    );
    ui.input(press(moved, PointerPhase::Up));
    let after = geometry(
        ui.render()
            .unwrap_or_else(|error| panic!("the pair must draw after: {error}"))
            .scene(),
    );

    assert_ne!(
        before, mid,
        "the drag must show while the hand is still down"
    );
    assert_eq!(
        mid, after,
        "the second knob only caught up once the hand let go: the frame changed \
         after the gesture ended rather than during it"
    );
}

#[kithara::test]
fn a_double_click_resets_the_knob_it_lands_on() {
    let endpoints = dial_endpoints(ValueKind::Scalar);
    let resolver = one_control(
        r#"Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(49.0)), read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial"))"#,
    );
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(Dial::new(false), config, (240, 120), 1.0)
        .unwrap_or_else(|error| panic!("the dial must mount: {error}"));
    ui.frame(Duration::from_millis(16));
    ui.render()
        .unwrap_or_else(|error| panic!("the dial must draw: {error}"));

    let grip = Pt { x: 19.0, y: 60.0 };
    ui.input(press(grip, PointerPhase::Move));
    ui.input(press(grip, PointerPhase::Down));
    ui.input(press(Pt { x: 19.0, y: 40.0 }, PointerPhase::Move));
    ui.input(press(Pt { x: 19.0, y: 40.0 }, PointerPhase::Up));
    let moved = ui.app().value;
    assert_ne!(
        moved, 0.5,
        "the drag must move the knob off its reset point"
    );

    ui.input(press(grip, PointerPhase::Down));
    ui.input(press(grip, PointerPhase::Up));
    ui.input(Input::Pointer(PointerInput::new(
        MOUSE,
        None,
        PointerPhase::Down,
        Some(grip),
        2,
    )));

    assert_eq!(
        ui.app().value,
        0.5,
        "a double click must put the knob back, but it read {moved} then {}",
        ui.app().value
    );
}

#[kithara::test]
fn the_masonry_root_under_the_app_layer_publishes_the_same_press() {
    use kithara_platform::sync::Arc;
    use kithara_ui::{
        compile::compile,
        render::{document, masonry::MasonryHost},
        source::UiConfig,
    };
    use masonry::{
        app::{RenderRootOptions, WindowSizePolicy},
        core::PointerEvent,
        dpi::{PhysicalPosition, PhysicalSize},
        theme::default_property_set,
        ui_events::pointer::{
            PointerButton, PointerButtonEvent, PointerButtons, PointerId, PointerInfo,
            PointerState, PointerType,
        },
    };

    let endpoints = swap_endpoints();
    let resolver = resolver();
    let reads = Swapper::default();
    let ui = compile(
        "dim.klayout.ron",
        &resolver,
        &endpoints,
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .unwrap_or_else(|error| panic!("fixture must compile: {error}"));
    let ctx = Ctx::new(
        &ui,
        &reads,
        &view::EMPTY,
        builtin::skin_doc(),
        Clock::default(),
    );
    let host = MasonryHost::new(ctx, skin());
    let node = document::render(&ui.root, ctx, host);
    let mut root = kithara_ui::render::masonry::MasonryRoot::new(
        node,
        RenderRootOptions {
            default_properties: Arc::new(default_property_set()),
            use_system_fonts: false,
            size_policy: WindowSizePolicy::User,
            size: PhysicalSize::new(240, 120),
            scale_factor: 1.0,
            test_font: None,
        },
    )
    .unwrap_or_else(|error| panic!("fixture must mount: {error}"));
    root.redraw()
        .unwrap_or_else(|error| panic!("fixture must draw: {error}"));

    let mut buttons = PointerButtons::new();
    buttons.insert(PointerButton::Primary);
    root.handle_pointer_event(PointerEvent::Down(PointerButtonEvent {
        button: Some(PointerButton::Primary),
        pointer: PointerInfo {
            pointer_id: Some(PointerId::PRIMARY),
            persistent_device_id: None,
            pointer_type: PointerType::Mouse,
        },
        state: PointerState {
            position: PhysicalPosition::new(60.0, 60.0),
            buttons,
            count: 1,
            scale_factor: 1.0,
            ..PointerState::default()
        },
    }))
    .unwrap_or_else(|error| panic!("press must stay typed: {error}"));

    assert_eq!(
        root.take_actions(),
        vec![Published::Gesture {
            path: "demo/swap".to_owned(),
            action: ControlAction::Activate,
        }],
        "the masonry root must publish the press"
    );
}

#[kithara::test]
fn each_frame_advances_the_host_clock_by_one() {
    let (registry, resolver) = tree_fixture();
    let config = Config::builder()
        .endpoints(&registry)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(Typed::default(), config, (240, 120), 1.0)
        .unwrap_or_else(|error| panic!("the fixture must mount: {error}"));
    assert_eq!(ui.clock().frame, 0);
    ui.frame(Duration::from_millis(16));
    assert_eq!(ui.clock().frame, 1);
    ui.frame(Duration::from_millis(16));
    assert_eq!(ui.clock().frame, 2);
}

#[kithara::test]
fn the_host_clock_accumulates_the_steps_it_was_driven_with() {
    let (registry, resolver) = tree_fixture();
    let config = Config::builder()
        .endpoints(&registry)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(Typed::default(), config, (240, 120), 1.0)
        .unwrap_or_else(|error| panic!("the fixture must mount: {error}"));
    for _ in 0..4 {
        ui.frame(Duration::from_millis(25));
    }
    assert_eq!(ui.clock().elapsed, Duration::from_millis(100));
}

struct Tabs {
    flag: EndpointDesc,
    open: EndpointDesc,
}

impl Default for Tabs {
    fn default() -> Self {
        Self {
            flag: EndpointDesc::new(ValueKind::Bool),
            open: EndpointDesc::new(ValueKind::Trigger),
        }
    }
}

impl EndpointRegistry for Tabs {
    fn endpoint(&self, category: EndpointCategory, _id: &EndpointId) -> Option<&EndpointDesc> {
        match category {
            EndpointCategory::Model => Some(&self.flag),
            EndpointCategory::Command => Some(&self.open),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Pages {
    opened: Vec<String>,
}

impl Reads for Pages {
    fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
        Some(ReadValue::Bool(false))
    }
}

impl App for Pages {
    fn document(&self) -> &str {
        "pages.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn update(&mut self, event: UiEvent) {
        if let UiEvent::Write {
            key,
            value: WriteValue::Trigger,
        } = event
        {
            self.opened.push(key);
        }
    }
}

/// A window holding more page rows than it can show at once, each row a module
/// of its own.
///
/// Uses `gallery-nav`, an engine-driven module. Each row is an
/// `Include`, giving it a dedicated node that the window moves when
/// scrolling.
fn page_list(rows: usize) -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "pages.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "pages",
            root: Module(instance: "pages", source: "pages.kmodule.ron", size: (w: Fill, h: Fill)))"#,
    );
    let items = (0..rows)
        .map(|row| {
            format!(
                r#"Include(id: "row{row}", source: "row.kmodule.ron",
                    with: {{ "label": "ROW {row}", "tab": "page.row{row}" }}),"#
            )
        })
        .collect::<String>();
    resolver.insert(
        "pages.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1, id: "gallery-nav", chrome: Plain,
                root: Scroll(id: "list", size: (w: Fill, h: Fill),
                    child: Column(children: [{items}])))"#
        ),
    );
    resolver.insert(
        "row.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "gallery-nav-row",
            parameters: ["label", "tab"],
            root: NavItem(id: "item", label: "$label", icon: "Disc", read: Model(id: "$tab"),
                write: Command(id: "$tab")))"#,
    );
    resolver
}

#[kithara::test]
fn a_row_a_window_scrolled_into_view_answers_its_own_press() {
    let rows = 20;
    let last = format!("pages/row{}/item", rows - 1);
    let endpoints = Tabs::default();
    let resolver = page_list(rows);
    let mut scenario = Scenario::mount(
        Pages::default(),
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 400),
        1.0,
    );
    let standing = scenario.rect_of(&last);
    assert!(
        standing.is_none_or(|rect| rect.y >= 400.0),
        "the fixture must hold more rows than the window shows"
    );
    for _ in 0..8 {
        scenario.wheel("pages/row9/item", -1.0);
        scenario.scene();
    }
    scenario.click(&last);
    assert_eq!(scenario.app().opened, [format!("page.row{}", rows - 1)]);
}

struct Reading {
    shown: String,
    moves: bool,
}

impl Reading {
    fn new(moves: bool) -> Self {
        Self {
            moves,
            shown: String::from("0"),
        }
    }
}

impl Reads for Reading {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        (id == "fixture.reading").then_some(ReadValue::Text(&self.shown))
    }
}

impl App for Reading {
    fn document(&self) -> &str {
        "one.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn tick(&mut self) {
        if !self.moves {
            return;
        }
        let next = self.shown.parse::<u32>().unwrap_or_default() + 1;
        self.shown = next.to_string();
    }

    fn update(&mut self, _event: UiEvent) {}
}

fn reading_fixture() -> (Registry, MemResolver) {
    (
        Registry::model("fixture.reading", ValueKind::Text),
        one_control(
            r#"Readout(id: "reading", label: Some("READING"), read: Model(id: "fixture.reading"))"#,
        ),
    )
}

fn reading_ui<'a>(
    moves: bool,
    endpoints: &'a Registry,
    resolver: &'a MemResolver,
) -> Ui<'a, Reading> {
    let config = Config::builder()
        .endpoints(endpoints)
        .resolver(resolver)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(Reading::new(moves), config, (240, 120), 1.0)
        .unwrap_or_else(|error| panic!("the reading must mount: {error}"));
    ui.frame(Duration::from_millis(16));
    ui.render()
        .unwrap_or_else(|error| panic!("the reading must draw its first frame: {error}"));
    let _ = ui.complete_frame();
    ui
}

#[kithara::test]
fn a_frame_that_moved_a_value_asks_for_the_frame_after_it() {
    let (endpoints, resolver) = reading_fixture();
    let mut ui = reading_ui(true, &endpoints, &resolver);

    ui.frame(Duration::from_millis(16));
    ui.render()
        .unwrap_or_else(|error| panic!("the moved reading must draw: {error}"));

    assert!(ui.complete_frame());
}

#[kithara::test]
fn a_frame_that_moved_nothing_asks_for_no_frame_after_it() {
    let (endpoints, resolver) = reading_fixture();
    let mut ui = reading_ui(false, &endpoints, &resolver);

    ui.frame(Duration::from_millis(16));

    assert!(!ui.complete_frame());
}

#[derive(Default)]
struct Pager {
    second: bool,
}

impl Reads for Pager {
    fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
        Some(ReadValue::Bool(false))
    }
}

impl App for Pager {
    fn document(&self) -> &str {
        if self.second {
            "second.klayout.ron"
        } else {
            "first.klayout.ron"
        }
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
    }

    fn update(&mut self, event: UiEvent) {
        if let UiEvent::Write {
            value: WriteValue::Trigger,
            ..
        } = event
        {
            self.second = true;
        }
    }
}

fn paged_list(rows: usize) -> MemResolver {
    let mut resolver = page_list(rows);
    for page in ["first", "second"] {
        resolver.insert(
            &format!("{page}.klayout.ron"),
            &format!(
                r#"(schema: "kithara.layout", version: 1, id: "{page}",
                    root: Module(instance: "pages", source: "pages.kmodule.ron", size: (w: Fill, h: Fill)))"#
            ),
        );
    }
    resolver
}

#[kithara::test]
fn a_list_scrolled_to_a_row_stays_there_when_the_row_turns_the_page() {
    let rows = 20;
    let last = format!("pages/row{}/item", rows - 1);
    let endpoints = Tabs::default();
    let resolver = paged_list(rows);
    let mut scenario = Scenario::mount(
        Pager::default(),
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 400),
        1.0,
    );
    for _ in 0..8 {
        scenario.wheel("pages/row9/item", -1.0);
        scenario.scene();
    }
    let scrolled = scenario
        .rect_of(&last)
        .unwrap_or_else(|| panic!("the fixture must scroll {last} into the window"));

    scenario.click(&last);
    scenario.scene();

    assert_eq!(
        scenario.rect_of(&last),
        Some(scrolled),
        "the page the list turned to must show the list where it was scrolled to"
    );
}

struct NoEndpoints;

impl EndpointRegistry for NoEndpoints {
    fn endpoint(&self, _category: EndpointCategory, _id: &EndpointId) -> Option<&EndpointDesc> {
        None
    }
}

const VIEW_MENU: &str = r#"Popover(id: "menu", open: View(id: "menu"), align: Start,
    anchor: Pressable(id: "burger", press: View(id: "menu"),
        child: Spacer(id: "anchor", size: Some((w: Fixed(40.0), h: Fixed(20.0))))),
    content: Spacer(id: "content", size: Some((w: Fixed(100.0), h: Fixed(60.0)))))"#;

fn view_menu(control: &str) -> (NoEndpoints, MemResolver) {
    (NoEndpoints, one_control(control))
}

#[kithara::test]
fn a_menu_opens_on_state_no_endpoint_declares() {
    let (endpoints, resolver) = view_menu(VIEW_MENU);
    let mut scenario = Scenario::mount(
        Bare,
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 120),
        1.0,
    );

    assert!(
        !scenario.view().flag("demo/menu"),
        "a screen that has been pressed nowhere must hold the menu shut"
    );
    assert_eq!(
        scenario.rect_of("demo/content").map(|rect| rect.w),
        Some(0.0),
        "the shut menu must cover none of the screen"
    );

    scenario.click("demo/anchor");

    assert!(
        scenario.view().flag("demo/menu"),
        "the press must turn the state the document named for itself"
    );
    assert_eq!(
        scenario.rect_of("demo/content").map(|rect| rect.w),
        Some(100.0),
        "the opened menu must cover the width its content asked for"
    );

    scenario.click("demo/anchor");

    assert!(
        !scenario.view().flag("demo/menu"),
        "the second press must turn the same state back"
    );
}

#[kithara::test]
fn a_view_press_hands_the_application_nothing() {
    let (endpoints, resolver) = view_menu(VIEW_MENU);
    let mut scenario = Scenario::mount(
        Bare,
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 120),
        1.0,
    );
    let mark = scenario.published().len();

    scenario.click("demo/anchor");

    assert!(
        scenario.view().flag("demo/menu"),
        "the press must turn the state the document named for itself"
    );
    assert_eq!(&scenario.published()[mark..], []);
}

#[kithara::test]
fn a_state_written_and_never_read_is_refused() {
    let (endpoints, resolver) = view_menu(
        r#"Popover(id: "menu", open: View(id: "menu"), align: Start,
    anchor: Pressable(id: "burger", press: View(id: "meun"),
        child: Spacer(id: "anchor", size: Some((w: Fixed(40.0), h: Fixed(20.0))))),
    content: Spacer(id: "content", size: Some((w: Fixed(100.0), h: Fixed(60.0)))))"#,
    );
    let error = mount(Bare, &endpoints, &resolver, (240, 120))
        .err()
        .unwrap_or_else(|| panic!("a state written and never read must not compile"));

    assert!(
        matches!(
            &error,
            RunError::Document(UiDocError::UnreadState { id, path, .. })
                if id == "demo/meun" && path == "demo/burger"
        ),
        "{error}"
    );
}

#[kithara::test]
fn a_press_away_shuts_a_menu_that_keeps_its_own_state() {
    let (endpoints, resolver) = view_menu(VIEW_MENU);
    let mut scenario = Scenario::mount(
        Bare,
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 120),
        1.0,
    );
    scenario.click("demo/anchor");
    assert!(
        scenario.view().flag("demo/menu"),
        "the menu must open first"
    );

    scenario.click_at(Pt { x: 200.0, y: 100.0 });

    assert!(
        !scenario.view().flag("demo/menu"),
        "the dismissal must shut the state the popover reads"
    );
}

fn tabbed() -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "one.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "tabbed",
            root: Split(axis: Vertical, children: [
                (weight: 1.0, node: Module(instance: "nav", source: "nav.kmodule.ron",
                    size: (w: Fill, h: Fixed(20.0)))),
                (weight: 1.0, node: Tabs(state: "shown", initial: "one", pages: {
                    "one": Module(instance: "one", source: "one.kmodule.ron",
                        size: (w: Fill, h: Fill)),
                    "two": Module(instance: "two", source: "two.kmodule.ron",
                        size: (w: Fill, h: Fill)),
                })),
            ]))"#,
    );
    resolver.insert(
        "nav.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "nav", chrome: Plain,
            root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
                Pressable(id: "one", press: Page(id: "/shown", name: "one"),
                    child: Spacer(id: "one-hit", size: Some((w: Fixed(40.0), h: Fixed(20.0))))),
                Pressable(id: "two", press: Page(id: "/shown", name: "two"),
                    child: Spacer(id: "two-hit", size: Some((w: Fixed(40.0), h: Fixed(20.0))))),
            ]))"#,
    );
    for (source, id, width) in [
        ("one.kmodule.ron", "page-one", 30.0_f32),
        ("two.kmodule.ron", "page-two", 60.0_f32),
    ] {
        resolver.insert(
            source,
            &format!(
                r#"(schema: "kithara.module", version: 1, id: "{id}", chrome: Plain,
                    root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
                        Spacer(id: "body", size: Some((w: Fixed({width:.1}), h: Fixed(10.0)))),
                    ]))"#
            ),
        );
    }
    resolver
}

struct Counting<'a> {
    inner: &'a MemResolver,
    loads: Cell<usize>,
}

impl<'a> Counting<'a> {
    fn new(inner: &'a MemResolver) -> Self {
        Self {
            inner,
            loads: Cell::new(0),
        }
    }

    fn loads(&self) -> usize {
        self.loads.get()
    }
}

impl SourceResolver for Counting<'_> {
    fn load(&self, base: Option<&SourceUri>, rel: &str) -> Result<LoadedSource, UiDocError> {
        self.loads.set(self.loads.get() + 1);
        self.inner.load(base, rel)
    }

    delegate::delegate! {
        to self.inner {
            fn fills(&self) -> Vec<&Fill>;
            fn bytes(&self, base: Option<&SourceUri>, rel: &str) -> Result<LoadedBytes, UiDocError>;
        }
    }
}

fn tabbed_scenario<'a>(resolver: &'a Counting<'a>) -> Scenario<'a, Bare> {
    Scenario::mount(
        Bare,
        Config::builder()
            .endpoints(&NoEndpoints)
            .resolver(resolver)
            .text(builtin::text_doc())
            .build(),
        (240, 120),
        1.0,
    )
}

#[kithara::test]
fn a_press_turns_the_page_a_tabs_shows() {
    let mem = tabbed();
    let resolver = Counting::new(&mem);
    let mut scenario = tabbed_scenario(&resolver);

    assert_eq!(
        scenario.rect_of("one/body").map(|rect| rect.w),
        Some(30.0),
        "a screen pressed nowhere must stand at the page the document calls initial"
    );

    scenario.click("nav/two-hit");

    assert_eq!(
        scenario.view().page("shown"),
        Some("two"),
        "the press must stand the screen's own state at the page it names"
    );
    assert_eq!(
        scenario.rect_of("two/body").map(|rect| rect.w),
        Some(60.0),
        "the page standing must be the one on screen"
    );
    assert_eq!(
        scenario.rect_of("one/body"),
        None,
        "the page left must be gone rather than mounted behind the one shown"
    );
}

#[kithara::test]
fn only_the_standing_page_is_compiled() {
    let mem = tabbed();
    let resolver = Counting::new(&mem);
    let mut scenario = tabbed_scenario(&resolver);
    let mark = resolver.loads();

    scenario.click("nav/two-hit");
    let turned = resolver.loads();
    assert!(
        turned > mark,
        "the page turned to must be loaded when it is first shown"
    );

    scenario.click("nav/one-hit");
    scenario.click("nav/two-hit");

    assert_eq!(
        resolver.loads(),
        turned,
        "a page already compiled must be shown again without being loaded again"
    );
    assert_eq!(
        scenario.rect_of("two/body").map(|rect| rect.w),
        Some(60.0),
        "the screen kept must be the page it was compiled for"
    );
}

struct Worn<'a>(&'a Skin);

impl Reads for Worn<'_> {
    fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
        None
    }
}

impl App for Worn<'_> {
    fn document(&self) -> &str {
        "one.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        self.0
    }

    fn update(&mut self, _event: UiEvent) {}
}

#[kithara::test]
fn a_text_the_skin_names_wears_what_the_override_restates() {
    let origin = SourceUri("fixture:text-override".to_owned());
    let patch = r#"(
        schema: "kithara.skin",
        version: 1,
        id: "fixture-text-override",
        overrides: {"demo/named": (text_roles: (size: 30.0))},
    )"#;
    let document = parse_skin_over(builtin::skin_doc(), patch, &origin)
        .unwrap_or_else(|error| panic!("the patch parses: {error}"));
    let skin = Skin::resolve_with_font_policy(
        document,
        builtin::text_doc(),
        &origin,
        &builtin::resolver(),
        FontPolicy::Embedded,
    )
    .unwrap_or_else(|error| panic!("the dressed skin must resolve: {error}"));
    let endpoints = Registry::default();
    let resolver = one_control(
        r#"Column(id: "column", size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
            Row(id: "named-line", size: (w: Fill, h: Fixed(60.0)), gap: 0.0, pad: 0.0, align: Start, children: [
                Text(id: "named", size: (w: Shrink, h: Shrink), style: Body, label: "Caption"),
            ]),
            Row(id: "unnamed-line", size: (w: Fill, h: Fixed(60.0)), gap: 0.0, pad: 0.0, align: Start, children: [
                Text(id: "unnamed", size: (w: Shrink, h: Shrink), style: Body, label: "Caption"),
            ]),
        ])"#,
    );
    let ui = mount(Worn(&skin), &endpoints, &resolver, (300, 200))
        .unwrap_or_else(|error| panic!("the dressed column must mount: {error}"));
    let mut text = TextContext::new().unwrap_or_else(|error| panic!("{error}"));
    let mut line = |skin: &Skin| {
        let line = text.shape("Caption", skin.text.body, None);
        (line.width().round(), line.height().round())
    };
    let (named, unnamed) = (line(skin.at("demo/named")), line(&skin));
    let rect = |path: &str| {
        let rect = ui
            .rect_of(path)
            .unwrap_or_else(|| panic!("{path} must be laid out"));
        (rect.w, rect.h)
    };

    assert!(
        named.1 > unnamed.1,
        "the override must set the named text larger than the skin does"
    );
    assert_eq!(
        (rect("demo/named"), rect("demo/unnamed")),
        (named, unnamed),
        "the named text must take the size of the role its override restates"
    );
}
