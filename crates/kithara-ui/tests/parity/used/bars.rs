use iced::{
    Point as IcedPoint, Rectangle, Size, Vector,
    advanced::{
        layout::{Layout, Limits},
        widget::Tree,
    },
};
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    compile::{CompiledUi, compile},
    draw::{Pt, Rect},
    interact::{Input, MOUSE, PointerInput, PointerPhase},
    render::{Clock, Ctx, ReadValue, Reads, Scope, Skin, UiEvent, WriteValue, tree},
    source::{MemResolver, UiConfig},
    view,
};
use num_traits::cast::AsPrimitive;

use crate::shared::{Endpoints, collect_rows, renderer};

mod consts {
    pub(super) const BARS: [&str; 2] = ["narrow", "wide"];
    pub(super) const CASES: [(u32, u32, &str); 2] = [(400, 240, "narrow"), (400, 480, "wide")];
    pub(super) const ROWS: [&str; 2] = ["head", "item"];
}

fn documents() -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "bars.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "bars",
            root: Split(axis: Vertical, measure: Height, size: (w: Fill, h: Fill), children: [
                (until: Some(300.0), node: Module(instance: "narrow", source: "bar.kmodule.ron",
                    size: (w: Fill, h: Fixed(42.0)))),
                (from: 300.0, node: Module(instance: "wide", source: "bar.kmodule.ron",
                    size: (w: Fill, h: Fixed(42.0)))),
                (weight: 1.0, node: Module(instance: "body", source: "body.kmodule.ron",
                    size: (w: Fill, h: Fill))),
            ]))"#,
    );
    resolver.insert(
        "bar.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "bar", chrome: Plain,
            root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
                Popover(id: "pop", open: Model(id: "fixture.menu"), align: Start,
                    anchor: Pressable(id: "burger", press: Command(id: "fixture.toggle"),
                        child: Spacer(id: "anchor", size: Some((w: Fixed(40.0), h: Fixed(42.0))))),
                    content: Column(id: "surface", size: (w: Fixed(180.0), h: Shrink), gap: 0.0,
                        children: [
                            Spacer(id: "head", size: Some((w: Fill, h: Fixed(26.0)))),
                            Spacer(id: "item", size: Some((w: Fill, h: Fixed(24.0)))),
                        ])),
            ]))"#,
    );
    resolver.insert(
        "body.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "body", chrome: Plain,
            root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: []))"#,
    );
    resolver
}

#[derive(Default)]
struct Bars {
    open: bool,
}

impl Reads for Bars {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = Scope::split(endpoint).0;
        (id == "fixture.menu").then_some(ReadValue::Bool(self.open))
    }
}

impl App for Bars {
    fn document(&self) -> &str {
        "bars.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        builtin::skin()
    }

    fn update(&mut self, event: UiEvent) {
        if let UiEvent::Write {
            key,
            value: WriteValue::Trigger,
        } = event
            && Scope::split(&key).0 == "fixture.toggle"
        {
            self.open = !self.open;
        }
    }
}

fn centre(rect: Rect) -> Pt {
    Pt {
        x: rect.x + rect.w / 2.0,
        y: rect.y + rect.h / 2.0,
    }
}

fn click_at(ui: &mut Ui<'_, Bars>, at: Pt) {
    for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
        ui.input(Input::Pointer(PointerInput::new(
            MOUSE,
            None,
            phase,
            Some(at),
            1,
        )));
    }
}

fn mount_bars<'a>(
    endpoints: &'a Endpoints,
    resolver: &'a MemResolver,
    size: (u32, u32),
) -> Ui<'a, Bars> {
    Ui::new(
        Bars::default(),
        Config::builder()
            .endpoints(endpoints)
            .resolver(resolver)
            .text(builtin::text_doc())
            .build(),
        size,
        1.0,
    )
    .unwrap_or_else(|error| panic!("the bar fixture must mount: {error}"))
}

fn visible_rows(ui: &Ui<'_, Bars>, bar: &str) -> Vec<Rect> {
    consts::ROWS
        .iter()
        .filter_map(|row| ui.rect_of(&format!("{bar}/{row}")))
        .filter(|rect| rect.w > 0.0 && rect.h > 0.0)
        .collect()
}

fn compile_bars(resolver: &MemResolver) -> CompiledUi {
    compile(
        "bars.klayout.ron",
        resolver,
        &Endpoints::default(),
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .unwrap_or_else(|error| panic!("the bar fixture must compile: {error}"))
}

fn compiled() -> CompiledUi {
    compile_bars(&documents())
}

fn retained_menus(standing: &str, width: u32, height: u32) -> Vec<Vec<Rect>> {
    let endpoints = Endpoints::default();
    let resolver = documents();
    let mut ui = mount_bars(&endpoints, &resolver, (width, height));
    let anchor = ui
        .rect_of(&format!("{standing}/anchor"))
        .expect("the bar the room reached must be laid out");
    click_at(&mut ui, centre(anchor));
    assert!(
        ui.app().open,
        "the press on the burger that stands must open the menu"
    );
    ui.scene()
        .unwrap_or_else(|error| panic!("the retained host must draw the open menu: {error}"));
    consts::BARS
        .iter()
        .map(|bar| visible_rows(&ui, bar))
        .filter(|menu| !menu.is_empty())
        .collect()
}

fn neutral_menus(width: u32, height: u32) -> Vec<Vec<Rect>> {
    let ui = compiled();
    let reads = Bars { open: true };
    let renderer = renderer();
    let viewport = Size::new(width.as_(), height.as_());
    let mut element = tree::render(
        &ui.root,
        Ctx::new(
            &ui,
            &reads,
            &view::EMPTY,
            builtin::skin().document(),
            Clock::default(),
        )
        .with_viewport(Some(Rect {
            x: 0.0,
            y: 0.0,
            w: viewport.width,
            h: viewport.height,
        })),
        builtin::skin(),
    );
    let mut state = Tree::new(element.as_widget());
    let node =
        element
            .as_widget_mut()
            .layout(&mut state, &renderer, &Limits::new(Size::ZERO, viewport));
    let bounds = Rectangle::new(IcedPoint::ORIGIN, viewport);
    let Some(mut overlay) = element.as_widget_mut().overlay(
        &mut state,
        Layout::new(&node),
        &renderer,
        &bounds,
        Vector::ZERO,
    ) else {
        return Vec::new();
    };
    let node = overlay.as_overlay_mut().layout(&renderer, viewport);
    let mut menus = Vec::new();
    collect_menus(Layout::new(&node), viewport, &mut menus);
    menus
}

fn collect_menus(layout: Layout<'_>, viewport: Size, menus: &mut Vec<Vec<Rect>>) {
    for child in layout.children() {
        if fills(child.bounds(), viewport) {
            collect_menus(child, viewport, menus);
            continue;
        }
        let mut rows = Vec::new();
        collect_rows(child, &mut rows);
        menus.push(rows);
    }
}

fn fills(bounds: Rectangle, viewport: Size) -> bool {
    bounds.width == viewport.width && bounds.height == viewport.height
}

#[kithara::test]
fn both_hosts_stand_the_same_number_of_menus() {
    for (width, height, standing) in consts::CASES {
        assert_eq!(
            retained_menus(standing, width, height).len(),
            neutral_menus(width, height).len(),
            "at {width}x{height} the two hosts disagree on how many menus one press opens"
        );
    }
}

#[kithara::test]
fn both_hosts_lay_an_opened_menu_out_the_same_way() {
    for (width, height, standing) in consts::CASES {
        assert_eq!(
            retained_menus(standing, width, height),
            neutral_menus(width, height),
            "at {width}x{height} the menu opened from the `{standing}` bar was laid out \
             differently by the two hosts"
        );
    }
}
