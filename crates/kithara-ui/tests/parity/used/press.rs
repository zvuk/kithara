use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    compile::compile,
    draw::Pt,
    ids::EndpointId,
    interact::{Input, MOUSE, PointerInput, PointerPhase},
    registry::{EndpointCategory, EndpointDesc, EndpointRegistry, ValueKind},
    render::{ReadValue, Reads, Skin, UiEvent, WriteValue},
    source::{MemResolver, UiConfig},
    view,
};

use crate::immediate::Immediate;

const OVER_THE_PAGE: &str = r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
    Popover(id: "menu", open: View(id: "menu"), align: Start,
        anchor: Pressable(id: "burger", press: View(id: "menu"),
            child: Spacer(id: "anchor", size: Some((w: Fixed(40.0), h: Fixed(20.0))))),
        content: Pressable(id: "item", press: Command(id: "fixture.pick"),
            child: Spacer(id: "item-face", size: Some((w: Fixed(100.0), h: Fixed(26.0)))))),
    Pressable(id: "page", press: Command(id: "fixture.page"),
        child: Spacer(id: "page-face", size: Some((w: Fill, h: Fill)))),
])"#;

const WINDOW: (u32, u32) = (240, 160);
const MENU: &str = "demo/menu";

struct Played {
    points: Vec<Pt>,
    published: Vec<UiEvent>,
    open: bool,
}

#[derive(Default)]
pub(super) struct Menu {
    pub(super) published: Vec<UiEvent>,
}

impl Reads for Menu {
    fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
        None
    }
}

impl App for Menu {
    fn document(&self) -> &str {
        "menu.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        builtin::skin()
    }

    fn update(&mut self, event: UiEvent) {
        self.published.push(event);
    }
}

struct Commands {
    press: EndpointDesc,
}

impl Default for Commands {
    fn default() -> Self {
        Self {
            press: EndpointDesc::new(ValueKind::Trigger),
        }
    }
}

impl EndpointRegistry for Commands {
    fn endpoint(&self, category: EndpointCategory, id: &EndpointId) -> Option<&EndpointDesc> {
        match (category, id.0.as_str()) {
            (EndpointCategory::Command, "fixture.pick" | "fixture.page") => Some(&self.press),
            _ => None,
        }
    }
}

fn documents() -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "menu.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "menu",
            root: Module(instance: "demo", source: "menu.kmodule.ron", size: (w: Fill, h: Fill)))"#,
    );
    resolver.insert(
        "menu.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1, id: "menu", chrome: Plain,
                root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0,
                    children: [{OVER_THE_PAGE}]))"#
        ),
    );
    resolver
}

pub(super) fn trigger(key: &str) -> UiEvent {
    UiEvent::Write {
        key: key.to_owned(),
        value: WriteValue::Trigger,
    }
}

fn retained(steps: &[&str]) -> Played {
    let (endpoints, resolver) = (Commands::default(), documents());
    let mut ui = Ui::new(
        Menu::default(),
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        WINDOW,
        1.0,
    )
    .unwrap_or_else(|error| panic!("the menu fixture must mount: {error}"));
    let mut points = Vec::with_capacity(steps.len());
    for path in steps {
        let rect = ui
            .rect_of(path)
            .unwrap_or_else(|| panic!("the retained host stands no control at {path}"));
        let at = Pt {
            x: rect.x + rect.w / 2.0,
            y: rect.y + rect.h / 2.0,
        };
        points.push(at);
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
    Played {
        points,
        open: ui.view().flag(MENU),
        published: ui.app().published.clone(),
    }
}

fn immediate(points: &[Pt]) -> Played {
    let (endpoints, resolver) = (Commands::default(), documents());
    let ui = compile(
        "menu.klayout.ron",
        &resolver,
        &endpoints,
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .unwrap_or_else(|error| panic!("both hosts open the same document: {error}"));
    let mut host = Immediate::mount(Menu::default(), &ui, builtin::skin(), WINDOW);
    for point in points {
        host.click_at(*point);
    }
    Played {
        open: host.view().flag(MENU),
        published: host.app().published.clone(),
        points: points.to_vec(),
    }
}

#[kithara::test]
fn both_hosts_answer_a_press_in_an_open_menu_with_the_row_it_landed_on() {
    let retained = retained(&["demo/anchor", "demo/item-face"]);
    let immediate = immediate(&retained.points);

    assert_eq!(retained.published, [trigger("fixture.pick")]);
    assert_eq!(
        immediate.published, retained.published,
        "the two hosts disagree on what a press inside an open menu reaches, at {:?}",
        retained.points
    );
}

#[kithara::test]
fn a_press_in_an_open_menu_activates_the_row_it_landed_on() {
    let retained = retained(&["demo/anchor", "demo/item-face"]);

    assert!(
        retained.published.contains(&trigger("fixture.pick")),
        "the retained host published {:?} for a press at {:?}",
        retained.published,
        retained.points
    );
}

#[kithara::test]
fn both_hosts_shut_the_menu_when_the_burger_is_pressed_again() {
    let retained = retained(&["demo/anchor", "demo/anchor"]);
    let immediate = immediate(&retained.points);

    assert_eq!(
        immediate.open, retained.open,
        "the two hosts disagree on whether the menu still stands, published {:?} and {:?}",
        retained.published, immediate.published
    );
}

#[kithara::test(timeout(Long))]
fn a_second_press_on_the_burger_shuts_the_menu() {
    let retained = retained(&["demo/anchor", "demo/anchor"]);

    assert!(
        !retained.open,
        "the retained host published {:?}",
        retained.published
    );
}

#[kithara::test]
fn both_hosts_answer_a_press_on_the_bare_page_with_the_page_control() {
    let retained = retained(&["demo/page-face"]);
    let immediate = immediate(&retained.points);

    assert_eq!(retained.published, [trigger("fixture.page")]);
    assert_eq!(
        immediate.published, retained.published,
        "the two hosts disagree on what a press on the bare page reaches, at {:?}",
        retained.points
    );
}
