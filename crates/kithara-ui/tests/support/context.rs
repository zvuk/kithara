use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};

use kithara_platform::time::Duration;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    compile::{CompiledUi, compile},
    draw::Pt,
    error::UiDocError,
    interact::{
        Input, Key, Modifiers, PointerButton, PointerId, PointerInput, PointerPhase, ScrollAxis,
        mouse,
    },
    menu::{Command, Item, Menu, Write},
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{ContextRequest, ReadValue, Reads, ScrollSnap, Skin, SnapMode, UiEvent, WriteValue},
    source::{MemResolver, UiConfig},
    view,
};

pub(crate) const WINDOW: (u32, u32) = (240, 160);
pub(crate) const INNER: Pt = Pt { x: 20.0, y: 20.0 };
pub(crate) const OUTER: Pt = Pt { x: 20.0, y: 100.0 };
pub(crate) const BARE: Pt = Pt { x: 200.0, y: 20.0 };
pub(crate) const EQ_AT: Pt = Pt { x: 48.0, y: 36.0 };
pub(crate) const ZONES: &str = r#"Row(size:(w:Fill,h:Fill),gap:0.,pad:0.,children:[Column(id:"outer",context:(menu:"outer",with:{}),gap:0.,pad:0.,size:(w:Fixed(160.),h:Fill),children:[Column(id:"inner",context:(menu:"inner",with:{"deck":"a"}),gap:0.,pad:0.,size:(w:Fixed(80.),h:Fixed(80.)),children:[Pressable(id:"face",button:(name:"Inner"),press:Command(id:"tap-inner"),child:Spacer(id:"inner-face",size:Some((w:Fill,h:Fill))))]),Pressable(id:"under",button:(name:"Under"),press:Command(id:"tap-under"),child:Spacer(id:"under-face",size:Some((w:Fill,h:Fill))))]),Spacer(id:"bare",size:Some((w:Fill,h:Fill)))])"#;
pub(crate) const HOLD: &str = r#"Scroll(id:"list",size:(w:Fill,h:Fill),child:Column(gap:0.,pad:0.,children:[Pressable(id:"row",context:(menu:"row",hold_ms:Some(600),with:{"id":"a"}),button:(name:"Row"),press:Command(id:"tap-row"),child:Spacer(id:"row-face",size:Some((w:Fill,h:Fixed(40.))))),Spacer(id:"tail",size:Some((w:Fill,h:Fixed(240.))))]))"#;
pub(crate) const KEYS: &str = r#"Scroll(id:"list",size:(w:Fill,h:Fill),child:Column(gap:0.,pad:0.,children:[Pressable(id:"a",context:(menu:"row",with:{"id":"a"}),button:(name:"A"),press:Command(id:"tap-a"),child:Spacer(id:"a-face",size:Some((w:Fill,h:Fixed(40.))))),Pressable(id:"b",context:(menu:"row",with:{"id":"b"}),button:(name:"B"),press:Command(id:"tap-b"),child:Spacer(id:"b-face",size:Some((w:Fill,h:Fixed(40.)))))]))"#;
pub(crate) const PARENT: &str = r#"Pressable(id:"parent",button:(name:"Parent"),press:Command(id:"tap-parent"),child:Column(size:(w:Fill,h:Fixed(80.)),gap:0.,pad:0.,children:[Optional(id:"child",hidden:Model(id:"eq.open"),child:Pressable(id:"a",context:(menu:"row",with:{}),button:(name:"Child"),press:Command(id:"tap-a"),child:Spacer(id:"face",size:Some((w:Fill,h:Fixed(40.))))))]))"#;
pub(crate) const EQ: &str = r#"Popover(id:"eq-menu",open:Model(id:"eq.open"),at:Pointer,align:Start,anchor:Pressable(id:"eq",press:Command(id:"eq.toggle"),child:Spacer(id:"eq-face",size:Some((w:Fill,h:Fixed(80.))))),content:Spacer(id:"eq-menu-content",size:Some((w:Fixed(60.),h:Fixed(24.)))))"#;

pub(crate) fn settings(menus: &[&str]) -> UiConfig {
    let mut config = UiConfig::default();
    config.context_menus = menus.iter().map(|menu| (*menu).to_owned()).collect();
    config
}

pub(crate) fn documents(root: &str) -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert("page.klayout.ron", r#"(schema:"kithara.layout",version:1,id:"page",resize_edges:false,root:Module(instance:"demo",source:"page.kmodule.ron",size:(w:Fill,h:Fill)))"#);
    resolver.insert(
        "page.kmodule.ron",
        &format!(r#"(schema:"kithara.module",version:1,id:"page",chrome:Plain,root:{root})"#),
    );
    resolver
}

pub(crate) fn endpoints() -> MapEndpoints {
    let mut registry = MapEndpoints::default();
    for id in [
        "tap-inner",
        "tap-parent",
        "tap-under",
        "tap-row",
        "tap-a",
        "tap-b",
        "eq.toggle",
        "pick",
        "nop",
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger),
        );
    }
    registry.insert(
        EndpointCategory::Model,
        "eq.open",
        EndpointDesc::new(ValueKind::Bool),
    );
    registry
}

pub(crate) fn compiled(root: &str, menus: &[&str]) -> CompiledUi {
    try_compile(root, menus).unwrap_or_else(|error| panic!("context fixture must compile: {error}"))
}

pub(crate) fn try_compile(root: &str, menus: &[&str]) -> Result<CompiledUi, UiDocError> {
    compile(
        "page.klayout.ron",
        &documents(root),
        &endpoints(),
        builtin::skin_doc(),
        builtin::text_doc(),
        &settings(menus),
        &view::EMPTY,
    )
}

fn command(title: &str, id: &str, is_enabled: bool) -> Item {
    Item::Command(Command {
        title: title.to_owned(),
        write: Write {
            id: id.to_owned(),
            scope: BTreeMap::new(),
        },
        icon: None,
        shortcut: None,
        is_enabled,
    })
}

pub(crate) fn answer(menu: &str) -> Menu {
    match menu {
        "outer" | "inner" => [command("Pick", "pick", true)].into_iter().collect(),
        "row" => [command("Nope", "nop", false), command("Pick", "pick", true)]
            .into_iter()
            .collect(),
        _ => Menu::new(),
    }
}

#[derive(Clone, Default)]
pub(crate) struct Board {
    requests: Vec<ContextRequest>,
    writes: Vec<String>,
    pub(crate) open: Cell<bool>,
    pub(crate) replace: RefCell<Option<ScrollSnap>>,
    pub(crate) snap: Option<ScrollSnap>,
}

impl Board {
    pub(crate) fn rebind(&self, snap: ScrollSnap) {
        *self.replace.borrow_mut() = Some(snap);
    }

    fn apply(&mut self) {
        if let Some(snap) = self.replace.get_mut().take() {
            self.snap = Some(snap);
        }
    }
}

impl Reads for Board {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        (endpoint == "eq.open").then_some(ReadValue::Bool(self.open.get()))
    }

    fn scroll(&self, _: &str) -> Option<&ScrollSnap> {
        self.snap.as_ref()
    }
}

impl App for Board {
    fn context_menu(&self, request: &ContextRequest) -> Option<Menu> {
        Some(answer(&request.menu)).filter(|menu| !menu.is_empty())
    }

    fn document(&self) -> &str {
        "page.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        builtin::skin()
    }

    fn tick(&mut self) {
        self.apply();
    }

    fn update(&mut self, event: UiEvent) {
        self.apply();
        if matches!(&event, UiEvent::Write { key, value: WriteValue::Trigger } if key == "eq.toggle")
        {
            self.open.set(!self.open.get());
        }
        match event {
            UiEvent::Context(request) => self.requests.push(request),
            UiEvent::Write { key, .. } => self.writes.push(key),
            _ => {}
        }
    }
}

pub(crate) fn mount(board: Board, root: &str, menus: &[&str]) -> Ui<'static, Board> {
    let mut ui = Ui::new(
        board,
        Config::builder()
            .endpoints(Box::leak(Box::new(endpoints())))
            .resolver(Box::leak(Box::new(documents(root))))
            .text(builtin::text_doc())
            .settings(Box::leak(Box::new(settings(menus))))
            .build(),
        WINDOW,
        1.0,
    )
    .unwrap_or_else(|error| panic!("context fixture must mount: {error}"));
    paint(&mut ui);
    ui
}

pub(crate) fn paint(ui: &mut Ui<'_, Board>) {
    ui.frame(Duration::ZERO);
    ui.render()
        .unwrap_or_else(|error| panic!("context fixture must lay out: {error}"));
    ui.complete_frame();
}

pub(crate) fn gesture(ui: &mut Ui<'_, Board>, at: Pt, secondary: bool) {
    for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
        let mut event = mouse(phase, Some(at));
        if secondary {
            event.button = Some(PointerButton::Secondary);
        }
        ui.input(Input::Pointer(event));
    }
}

pub(crate) fn click(ui: &mut Ui<'_, Board>, at: Pt) {
    gesture(ui, at, false);
}

pub(crate) fn secondary(ui: &mut Ui<'_, Board>, at: Pt) {
    gesture(ui, at, true);
}

pub(crate) fn finger(ui: &mut Ui<'_, Board>, phase: PointerPhase, at: Pt) {
    ui.input(Input::Pointer(PointerInput::new(
        PointerId::finger(3),
        None,
        phase,
        Some(at),
        1,
    )));
}

pub(crate) fn key(ui: &mut Ui<'_, Board>, key: Key<'_>, modifiers: Modifiers) {
    ui.input(Input::KeyPressed {
        key,
        modifiers,
        text: None,
    });
}

pub(crate) fn requests(board: &Board) -> &[ContextRequest] {
    &board.requests
}

pub(crate) fn writes(board: &Board) -> Vec<&str> {
    board.writes.iter().map(String::as_str).collect()
}

pub(crate) fn item_at(at: Pt, row: usize) -> Pt {
    let item_h = builtin::skin().dual_ring_knob.menu_item_height;
    Pt {
        x: at.x + 12.0,
        y: at.y + item_h * if row == 0 { 0.0 } else { 1.0 } + item_h / 2.0,
    }
}

pub(crate) fn slotted(a: u64, b: Option<u64>) -> ScrollSnap {
    let mut slots = BTreeMap::from([("demo/a".to_owned(), a)]);
    let mut keys = vec![a];
    if let Some(b) = b {
        slots.insert("demo/b".to_owned(), b);
        keys.push(b);
    }
    ScrollSnap::builder()
        .axis(ScrollAxis::Vertical)
        .snap(SnapMode::Item {
            extent: 40.0,
            band: 0.5,
        })
        .keys(keys)
        .slots(slots)
        .threshold(8.0)
        .build()
}

pub(crate) fn reordered() -> ScrollSnap {
    let mut snap = slotted(10, Some(20));
    snap.keys.reverse();
    snap
}

pub(crate) fn keyed(a: u64, b: Option<u64>) -> Board {
    Board {
        snap: Some(slotted(a, b)),
        ..Board::default()
    }
}
