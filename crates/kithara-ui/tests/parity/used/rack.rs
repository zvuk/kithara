use std::{cell::Cell, sync::LazyLock};

use iced::{
    keyboard::key::{Code, Named},
    time::Instant,
    window::Event::RedrawRequested,
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Ui},
    builtin,
    draw::{Pt, Rect},
    ids::SourceUri,
    interact::{Input, Key, MOUSE, PointerButton, PointerId, PointerInput, PointerPhase},
    render::{ReadValue, Reads, Skin, UiEvent, WriteValue},
    skin::parse_skin_over,
    source::MemResolver,
};

use super::{
    dial::{config as dial_config, endpoints as dial_endpoints, write as dial_write},
    modal::{
        Holds, Page, Step, WINDOW, both, centre, compile_page, compiled, laid, modal, page,
        play_retained, query, with_retained,
    },
    press::trigger,
};
use crate::immediate::Immediate;

/// A strip that stays fixed above a rack and a page that stays fixed below
/// it. The rack holds free space, a knob and five rows. The last two rows
/// collapse once a query is typed. `{modal}` stands first.
const RACK: &str = r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
    {modal}
    Row(size: (w: Fill, h: Fixed(40.0)), gap: 0.0, pad: 0.0, children: [
        Pressable(id: "header", press: Command(id: "fixture.shut"),
            child: Spacer(id: "header-face", size: Some((w: Fixed(200.0), h: Fixed(40.0))))),
        Search(id: "query", size: (w: Fixed(160.0), h: Fixed(26.0)),
            read: Model(id: "fixture.query"), write: Command(id: "fixture.query")),
    ]),
    Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)),
        child: Column(gap: 0.0, pad: 0.0, children: [
            Spacer(id: "free", size: Some((w: Fill, h: Fixed(40.0)))),
            Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(49.0)),
                read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")),
            Pressable(id: "row0", press: Command(id: "fixture.row0"),
                child: Spacer(id: "row0-face", size: Some((w: Fill, h: Fixed(40.0))))),
            Pressable(id: "row1", press: Command(id: "fixture.row1"),
                child: Spacer(id: "row1-face", size: Some((w: Fill, h: Fixed(40.0))))),
            Pressable(id: "row2", press: Command(id: "fixture.row2"),
                child: Spacer(id: "row2-face", size: Some((w: Fill, h: Fixed(40.0))))),
            Optional(id: "tail", hidden: Model(id: "fixture.open"),
                child: Column(gap: 0.0, pad: 0.0, children: [
                    Pressable(id: "row3", press: Command(id: "fixture.row3"),
                        child: Spacer(id: "row3-face", size: Some((w: Fill, h: Fixed(40.0))))),
                    Pressable(id: "row4", press: Command(id: "fixture.row4"),
                        child: Spacer(id: "row4-face", size: Some((w: Fill, h: Fixed(40.0))))),
                ])),
        ])),
    Pressable(id: "page", press: Command(id: "fixture.page"),
        child: Spacer(id: "page-face", size: Some((w: Fill, h: Fill)))),
])"#;

const END: Step = Step::Key(Key::End, Named::End, Code::End);
const HOME: Step = Step::Key(Key::Home, Named::Home, Code::Home);
const PAGE_DOWN: Step = Step::Key(Key::PageDown, Named::PageDown, Code::PageDown);
const PAGE_UP: Step = Step::Key(Key::PageUp, Named::PageUp, Code::PageUp);

pub(super) const fn pt(x: f32, y: f32) -> Pt {
    Pt { x, y }
}

/// The shipped skin with the list dressed as a rack.
fn racked() -> &'static Skin {
    static SKIN: LazyLock<Skin> = LazyLock::new(|| {
        let origin = SourceUri("racked.kskin.ron".to_owned());
        let text = r#"(schema: "kithara.skin", version: 1, id: "racked",
            overrides: {"demo/list": (scroll: (style: Rack))})"#;
        let document = parse_skin_over(builtin::skin_doc(), text, &origin)
            .unwrap_or_else(|error| panic!("the rack patch parses: {error}"));
        Skin::resolve(document, builtin::text_doc(), &origin, &builtin::resolver())
            .unwrap_or_else(|error| panic!("the rack skin resolves: {error}"))
    });
    &SKIN
}

/// The rack page with no modal over it, in a module of this id.
pub(super) fn rack_page(module: &str, resize_edges: bool) -> MemResolver {
    page(module, &RACK.replace("{modal}", ""), resize_edges)
}

pub(super) fn documents() -> MemResolver {
    rack_page("page", false)
}

pub(super) fn app() -> Page {
    Page {
        skin: Some(racked()),
        ..Page::default()
    }
}

/// The same application with its modal or menu open.
fn opened() -> Page {
    Page {
        open: true,
        shuts: true,
        ..app()
    }
}

/// The rack's box on the retained host: under the strip, over the page, as
/// wide as the page.
pub(super) fn list() -> Rect {
    with_retained(&documents(), app(), |ui| {
        let strip = laid(ui, "demo/header-face");
        let page = laid(ui, "demo/page-face");
        let y = strip.y + strip.h;
        Rect {
            x: page.x,
            y,
            w: page.w,
            h: page.y - y,
        }
    })
}

/// Ten points below the top of the rack, midway across: the probe that says
/// which row the rack shows at its top.
pub(super) fn probe(list: Rect) -> Pt {
    pt(list.x + list.w / 2.0, list.y + 10.0)
}

/// Both hosts published `expected` for the steps.
pub(super) fn assert_both(
    resolver: &MemResolver,
    steps: &[Step],
    expected: &[UiEvent],
    what: &str,
) {
    assert_both_from(app, resolver, steps, expected, what);
}

/// The same from the page `start` builds.
fn assert_both_from(
    start: impl Fn() -> Page,
    resolver: &MemResolver,
    steps: &[Step],
    expected: &[UiEvent],
    what: &str,
) {
    let [retained, immediate] = both(resolver, start, steps);
    assert_eq!(retained, expected, "the retained host: {what}");
    assert_eq!(immediate, expected, "the immediate host: {what}");
}

/// Wheel, either rail, page keys and boundary keys move the rack the same
/// way on both hosts. The strip above and the page below stay where they are,
/// and content scrolled out of the rack takes no press.
#[kithara::test]
fn both_hosts_move_the_rack_alike_and_keep_its_siblings_fixed() {
    let resolver = documents();
    let list = list();
    let top = probe(list);
    let header = pt(100.0, 20.0);
    let below = pt(top.x, list.y + list.h + 10.0);
    let under = pt(list.x + 2.0, top.y);
    let rail = |x: f32| Step::Drag(pt(x, list.y + 5.0), pt(x, list.y + 35.0));
    for (steps, expected, what) in [
        (
            [
                vec![Step::Wheel(top, -2.0); 12],
                vec![Step::Click(top), Step::Click(below)],
            ]
            .concat(),
            vec![trigger("fixture.row3"), trigger("fixture.page")],
            "the wheel to the end, then the page below",
        ),
        (
            vec![Step::Click(top), END, Step::Click(top), Step::Click(header)],
            vec![trigger("fixture.row3"), trigger("fixture.shut")],
            "End, then the strip over a row scrolled away",
        ),
        (
            vec![
                Step::Click(top),
                END,
                HOME,
                PAGE_DOWN,
                PAGE_DOWN,
                PAGE_UP,
                Step::Click(top),
            ],
            vec![trigger("fixture.row0")],
            "Home, two pages down and one up",
        ),
        (
            vec![rail(list.x + 2.0), END, Step::Click(top)],
            vec![trigger("fixture.row3")],
            "End after a press on the left rail",
        ),
        (
            vec![Step::Click(top), Step::Click(header), END, Step::Click(top)],
            vec![trigger("fixture.shut")],
            "End after a press outside the rack",
        ),
        (
            vec![Step::Click(top), Step::Click(below), END, Step::Click(top)],
            vec![trigger("fixture.page")],
            "End after a press below the rack",
        ),
        (
            vec![rail(list.x + list.w - 2.0), Step::Click(top)],
            vec![trigger("fixture.row0")],
            "the right rail",
        ),
        (
            [
                vec![Step::Click(top), END, Step::Click(under)],
                vec![Step::Wheel(under, 2.0); 12],
                vec![PAGE_DOWN, Step::Click(top)],
            ]
            .concat(),
            vec![trigger("fixture.row0")],
            "a click and a wheel on the rail over a row",
        ),
    ] {
        assert_both(&resolver, &steps, &expected, what);
    }
}

/// A collapse below a scrolled rack pulls it back to its new end.
#[kithara::test]
fn a_collapse_pulls_the_rack_back_to_its_new_end() {
    let resolver = documents();
    let top = probe(list());
    let field = with_retained(&resolver, app(), |ui| centre(laid(ui, "demo/query")));
    assert_both(
        &resolver,
        &[
            Step::Click(top),
            END,
            Step::Click(field),
            Step::Type("x", Code::KeyX),
            Step::Click(top),
        ],
        &[query("x"), trigger("fixture.row1")],
        "the tail collapsed while the rack stood at its end",
    );
}

/// The rack page with a modal over it. Its first row opens the modal.
fn guarded() -> MemResolver {
    let root = RACK
        .replace("{modal}", &modal(100.0, 60.0))
        .replace("fixture.row0", "fixture.burger");
    page("page", &root, false)
}

/// A press on the scrim over a rack does not give the rack the keys.
#[kithara::test]
fn a_press_on_a_scrim_gives_the_rack_below_no_keys() {
    let top = probe(list());
    assert_both_from(
        opened,
        &guarded(),
        &[Step::Click(top), Step::Escape, END, Step::Click(top)],
        &[trigger("fixture.close")],
        "End after a press on the scrim",
    );
}

/// A modal keeps the wheel and the keys from the rack that opened it. The rack
/// has the keys again after the modal closes, also after a press on the scrim.
#[kithara::test]
fn a_rack_has_its_keys_again_after_a_modal() {
    let top = probe(list());
    let wheel = Step::Wheel(top, -1.0);
    let press = Step::Click(top);
    let closed = || Page {
        shuts: true,
        ..app()
    };
    for (under, after, what) in [
        ([wheel, END, Step::Escape], "burger", "under the modal"),
        ([press, Step::Escape, END], "row3", "after the modal"),
    ] {
        let steps = [&[wheel, wheel, press][..], &under, &[press]].concat();
        let expected = ["burger", "close", after].map(|name| trigger(&format!("fixture.{name}")));
        assert_both_from(closed, &guarded(), &steps, &expected, what);
    }
}

/// A rack in a modal takes the keys while the modal stands. After it closed
/// the rack takes none, so it opens again where it stood.
#[kithara::test]
fn a_rack_in_a_modal_takes_keys_only_while_it_stands() {
    let resolver = Holds::Listing.documents();
    let row = with_retained(&resolver, opened(), |ui| centre(laid(ui, "demo/row0-face")));
    let field = with_retained(&resolver, app(), |ui| centre(laid(ui, "demo/query")));
    assert_both_from(
        opened,
        &resolver,
        &[
            Step::Click(row),
            END,
            Step::Click(row),
            HOME,
            Step::Escape,
            END,
            Step::Click(field),
            Step::Type("x", Code::KeyX),
            Step::Click(row),
        ],
        &[
            trigger("fixture.row0"),
            trigger("fixture.row3"),
            trigger("fixture.close"),
            query("x"),
            trigger("fixture.row0"),
        ],
        "End in the open modal, then after it closed",
    );
}

/// A larger window pulls the rack back to its new end. A smaller window and
/// another skin at the same path leave it where it stands.
#[kithara::test]
fn a_resize_and_a_skin_change_keep_a_valid_position() {
    let tall = RACK.replace("h: Fixed(80.0)", "h: Fill");
    let resolver = page("page", &tall.replace("{modal}", ""), false);
    let top = probe(list());
    let dressed = || Page {
        redress: Some(builtin::skin()),
        ..app()
    };
    let steps = [
        Step::Click(top),
        END,
        Step::Click(top),
        Step::Resize((WINDOW.0, WINDOW.1 + 100)),
        Step::Click(top),
        Step::Resize(WINDOW),
        Step::Click(top),
        Step::Click(pt(100.0, 20.0)),
        Step::Click(top),
    ];
    let expected =
        ["row1", "row0", "row0", "shut", "row0"].map(|name| trigger(&format!("fixture.{name}")));
    let what = "the row at the top after each change";
    assert_both_from(dressed, &resolver, &steps, &expected, what);
}

/// A Search at the root of a module that is a rack keeps its own keys.
/// The rack takes the keys that the Search leaves.
#[kithara::test]
fn a_rack_takes_only_the_keys_its_controls_leave() {
    let rooted = r#"Scroll(id: "list", size: (w: Fill, h: Fill),
        child: Column(gap: 0.0, pad: 0.0, children: [
            Search(id: "query", size: (w: Fixed(160.0), h: Fixed(26.0)),
                read: Model(id: "fixture.query"), write: Command(id: "fixture.query")),
            Pressable(id: "row0", press: Command(id: "fixture.row0"),
                child: Spacer(id: "row0-face", size: Some((w: Fill, h: Fixed(40.0))))),
            Spacer(id: "tail", size: Some((w: Fill, h: Fixed(2000.0)))),
        ]))"#;
    let resolver = page("app-bar", rooted, false);
    let (field, row) = with_retained(&resolver, app(), |ui| {
        (
            centre(laid(ui, "demo/query")),
            centre(laid(ui, "demo/row0-face")),
        )
    });
    assert_both(
        &resolver,
        &[
            Step::Click(field),
            Step::Type("a", Code::KeyA),
            HOME,
            Step::Type("z", Code::KeyZ),
            END,
            Step::Click(row),
            Step::Click(field),
            PAGE_DOWN,
            Step::Click(row),
        ],
        &[query("a"), query("za"), trigger("fixture.row0")],
        "Home and End in the Search, then PageDown in the rack",
    );
}

/// A window of an engine-owned module over a picker near its bottom edge.
const PICKER: &str = r#"Column(gap: 0.0, pad: 0.0, children: [
    Scroll(id: "list", size: (w: Fill, h: Fixed(60.0)),
        child: Column(gap: 0.0, pad: 0.0, children: [
            Spacer(id: "free", size: Some((w: Fill, h: Fixed(30.0)))),
            ContextBar(id: "bar", read: Model(id: "fixture.query"), scope_items: ["ALL", "MINE"],
                scope: Model(id: "fixture.dial"), write: Command(id: "fixture.scope")),
            Spacer(id: "tail", size: Some((w: Fill, h: Fixed(200.0)))),
        ]))])"#;

/// The box of the picker in [`PICKER`], and the point that opens its menu.
fn picker(resolver: &MemResolver) -> (Rect, Pt) {
    let bar = with_retained(resolver, Page::default(), |ui| laid(ui, "demo/bar"));
    (bar, pt(bar.x + 40.0, bar.y + bar.h / 2.0))
}

/// A window clips its content, not the menu that a control in it opened.
#[kithara::test]
fn a_menu_item_past_the_edge_of_a_window_takes_a_press() {
    let resolver = page("app-bar", PICKER, false);
    let (bar, face) = picker(&resolver);
    let item = pt(face.x, bar.y + bar.h + 27.0);
    let picked = UiEvent::Write {
        key: "fixture.scope".to_owned(),
        value: WriteValue::Index(1),
    };
    assert_both(
        &resolver,
        &[Step::Click(face), Step::Click(item)],
        &[picked],
        "an item past the edge",
    );
}

/// The menu layer of the retained host stands outside the window, so the
/// window alone does not move it.
#[kithara::test]
fn an_open_menu_is_drawn_where_its_rack_moved_it() {
    let resolver = page("app-bar", PICKER, false);
    let (_, face) = picker(&resolver);
    let wheel = Step::Wheel(pt(20.0, 10.0), -1.0);
    let drawn = |steps: [Step; 2]| {
        with_retained(&resolver, app(), |ui| {
            let [_, last] = steps.map(|step| {
                play_retained(ui, &[step]);
                let scene = ui.scene();
                let scene = scene.unwrap_or_else(|error| panic!("the page paints: {error}"));
                scene.encoding().transforms.clone()
            });
            last
        })
    };

    let moved = drawn([Step::Click(face), wheel]);
    let opened = drawn([wheel, Step::Click(pt(face.x, face.y - 40.0))]);
    assert_eq!(moved, opened);
}

#[kithara::test]
fn a_menu_item_drag_over_a_knob_writes_only_the_scope() {
    const OVERLAID: &str = r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
    ContextBar(id: "bar", read: Model(id: "fixture.query"), scope_items: ["ALL", "MINE"],
        scope: Model(id: "fixture.dial"), write: Command(id: "fixture.scope")),
    Knob(id: "dial", size: (w: Fill, h: Fixed(49.0)),
        read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")),
])"#;

    let picked = [super::dial::write("fixture.scope", WriteValue::Index(1))];
    for module in super::dial::MODULES {
        let resolver = page(module, OVERLAID, false);
        let (bar, face) = picker(&resolver);
        let item = pt(face.x, bar.y + bar.h + 27.0);
        let moved = pt(item.x, item.y + 3.0);
        let dial = with_retained(&resolver, Page::default(), |ui| laid(ui, "demo/dial"));
        assert!(dial.contains(item) && dial.contains(moved));
        with_retained(&resolver, Page::default(), |ui| {
            play_retained(ui, &[Step::Click(face)]);
            let button = Some(PointerButton::Secondary);
            for phase in [PointerPhase::Down, PointerPhase::Up] {
                let click = PointerInput::new(MOUSE, button, phase, Some(item), 1);
                ui.input(Input::Pointer(click));
            }
            play_retained(ui, &[END, Step::Click(item)]);
            assert_eq!(ui.app().published, picked, "{module}");
        });
        let drag = [Step::Click(face), Step::Drag(item, moved)];
        assert_both(&resolver, &drag, &picked, module);
    }
}

#[kithara::test]
#[case::shown("4.0", "fixture.save")]
#[case::hidden("40.0", "fixture.pick")]
fn a_button_that_its_window_hides_takes_no_press(#[case] inside: &str, #[case] expected: &str) {
    const BURIED: &str = r#"Modal(id: "settings", open: Model(id: "fixture.open"),
    close: Command(id: "fixture.close"),
    content: Column(id: "surface", size: (w: Fixed(200.0), h: Fixed(100.0)), gap: 0.0, pad: 0.0,
        children: [
            Scroll(id: "inner", size: (w: Fill, h: Fixed(40.0)),
                child: Column(gap: 0.0, pad: 0.0, children: [
                    Spacer(id: "inside", size: Some((w: Fill, h: Fixed({inside})))),
                    Button(id: "save", label: "SAVE", write: Command(id: "fixture.save"),
                        size: (w: Fill, h: Fixed(26.0))),
                    Spacer(id: "below", size: Some((w: Fill, h: Fixed(80.0)))),
                ])),
            Pressable(id: "pick", press: Command(id: "fixture.pick"),
                child: Spacer(id: "pick-face", size: Some((w: Fill, h: Fixed(60.0))))),
        ])),"#;

    let modal = BURIED.replace("{inside}", inside);
    let resolver = page("app-bar", &RACK.replace("{modal}", &modal), false);
    let save = with_retained(&resolver, opened(), |ui| centre(laid(ui, "demo/save")));
    assert_both_from(
        opened,
        &resolver,
        &[Step::Click(save)],
        &[trigger(expected)],
        "a press where the button is laid out",
    );
}

/// A rack whose last rows hang the menu `{menu}` from a control. The menu opens
/// below the control.
const MENUED: &str = r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
    Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)),
        child: Column(gap: 0.0, pad: 0.0, children: [
            Spacer(id: "free", size: Some((w: Fill, h: Fixed(200.0)))),
            Popover(id: "menu", open: Model(id: "fixture.open"), align: Start,
                anchor: Pressable(id: "burger", press: Command(id: "fixture.burger"),
                    child: Spacer(id: "anchor", size: Some((w: Fixed(40.0), h: Fixed(20.0))))),
                content: {menu}),
            Spacer(id: "tail", size: Some((w: Fill, h: Fixed(60.0)))),
        ])),
    Pressable(id: "page", press: Command(id: "fixture.page"),
        child: Spacer(id: "page-face", size: Some((w: Fill, h: Fill)))),
])"#;

/// A rack hides a button of its own past its edge, not one in a menu that hangs
/// over the edge.
#[kithara::test]
fn a_menu_button_past_the_edge_of_a_rack_takes_a_press() {
    let menu = r#"Button(id: "save", label: "SAVE", write: Command(id: "fixture.save"),
        size: (w: Fixed(100.0), h: Fixed(40.0)))"#;
    let resolver = page("app-bar", &MENUED.replace("{menu}", menu), false);
    let past = pt(58.0, 90.0);
    let steps = [
        &[Step::Wheel(pt(240.0, 40.0), -1.0); 4][..],
        &[Step::Click(past)],
    ];
    assert_both_from(
        opened,
        &resolver,
        &steps.concat(),
        &[trigger("fixture.save")],
        "a menu button past the edge",
    );
}

/// A menu follows the control the rack moves. After the wheel its row answers
/// where it now stands on both hosts. After a key the retained host moves it
/// at once, before the pointer stirs.
#[kithara::test]
fn a_menu_follows_its_anchor_through_the_rack() {
    let menu = r#"Pressable(id: "menu-row", press: Command(id: "fixture.pick"),
        child: Spacer(id: "menu-face", size: Some((w: Fixed(100.0), h: Fixed(40.0)))))"#;
    let resolver = page("page", &MENUED.replace("{menu}", menu), false);
    let row = pt(58.0, 40.0);
    let free = pt(240.0, 40.0);
    assert_both_from(
        opened,
        &resolver,
        &[vec![Step::Wheel(free, -2.0); 12], vec![Step::Click(row)]].concat(),
        &[trigger("fixture.pick")],
        "a menu row after the wheel",
    );

    with_retained(&resolver, app(), |ui| {
        let burger = pt(20.0, 50.0);
        play_retained(
            ui,
            &[Step::Click(free), PAGE_DOWN, PAGE_DOWN, Step::Click(burger)],
        );
        let opened = laid(ui, "demo/menu-face").y;
        play_retained(ui, &[END]);
        let moved = centre(laid(ui, "demo/menu-face"));
        assert!(moved.y < opened, "End left the menu at {opened}");
        play_retained(ui, &[Step::Click(moved)]);
        assert_eq!(ui.app().published.last(), Some(&trigger("fixture.pick")));
    });
}

fn fielded(clipped: bool) -> (MemResolver, [Pt; 3]) {
    const SEARCH: &str = r#"Search(id: "query", size: (w: Fixed(160.0), h: Fixed(26.0)),
        read: Model(id: "fixture.query"), write: Command(id: "fixture.query"))"#;
    const FIELDED: &str = r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
    Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(49.0)),
        read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")),
    Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)),
        child: Column(gap: 0.0, pad: 0.0, children: [
            {field},
            Spacer(id: "tail", size: Some((w: Fill, h: Fixed(200.0)))),
        ])),
    Pressable(id: "page", press: Command(id: "fixture.page"),
        child: Spacer(id: "page-face", size: Some((w: Fill, h: Fill)))),
])"#;

    let field = if clipped {
        format!("Row(size:(w:Fill,h:Fixed(26.0)),gap:0.0,pad:0.0,children:[{SEARCH}])")
    } else {
        SEARCH.to_owned()
    };
    let resolver = page("page", &FIELDED.replace("{field}", &field), false);
    let points = with_retained(&resolver, Page::default(), |ui| {
        ["demo/query", "demo/dial", "demo/page-face"].map(|path| centre(laid(ui, path)))
    });
    (resolver, points)
}

#[kithara::test]
fn a_page_press_takes_the_keys_from_the_dial() {
    let (resolver, [_, dial, below]) = fielded(false);
    let steps = [Step::Click(dial), Step::Click(below), END];
    let expected = [trigger("fixture.page")];
    assert_both_from(Page::default, &resolver, &steps, &expected, "dial");
}

#[kithara::test]
fn a_press_outside_a_window_blurs_the_field_inside_it() {
    let (resolver, [field, dial, below]) = fielded(false);
    for (outside, pressed) in [(dial, None), (below, Some(trigger("fixture.page")))] {
        let expected: Vec<UiEvent> = std::iter::once(query("a")).chain(pressed).collect();
        assert_both_from(
            Page::default,
            &resolver,
            &[
                Step::Click(field),
                Step::Type("a", Code::KeyA),
                Step::Click(outside),
                Step::Type("b", Code::KeyB),
            ],
            &expected,
            "a field after a press outside its window",
        );
    }
}

#[kithara::test]
fn a_press_above_the_window_blurs_a_scrolled_away_field() {
    let (resolver, [field, dial, _]) = fielded(true);
    let steps = [
        Step::Click(field),
        Step::Type("a", Code::KeyA),
        Step::Wheel(field, -1.0),
        Step::Click(dial),
        Step::Type("b", Code::KeyB),
    ];
    let expected = [query("a")];
    assert_both_from(Page::default, &resolver, &steps, &expected, "clipped");
}

/// A rack takes no keys after a press on a control that stands over its
/// hidden part. It also takes no keys while the window around it hides all
/// of it.
#[kithara::test]
fn a_hidden_rack_takes_no_keys() {
    let nested = r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
        Scroll(id: "outer", size: (w: Fill, h: Fixed(80.0)), child: Column(gap: 0.0, pad: 0.0, children: [
            Spacer(id: "lead", size: Some((w: Fill, h: Fixed(40.0)))),
            Scroll(id: "list", size: (w: Fixed(200.0), h: Fixed(80.0)), child: Column(gap: 0.0, pad: 0.0, children: [
                Pressable(id: "row0", press: Command(id: "fixture.row0"),
                    child: Spacer(id: "row0-face", size: Some((w: Fill, h: Fixed(40.0))))),
                Spacer(id: "tail", size: Some((w: Fill, h: Fixed(400.0)))),
            ])),
            Spacer(id: "rest", size: Some((w: Fill, h: Fixed(200.0)))),
        ])),
        Search(id: "query", size: (w: Fixed(160.0), h: Fixed(26.0)),
            read: Model(id: "fixture.query"), write: Command(id: "fixture.query")),
    ])"#;
    let resolver = page("app-bar", nested, false);
    let field = with_retained(&resolver, app(), |ui| centre(laid(ui, "demo/query")));
    let (row, free) = (Step::Click(pt(100.0, 60.0)), pt(400.0, 60.0));
    let steps = [
        &[Step::Click(field), PAGE_DOWN, row][..],
        &[Step::Wheel(free, -1.0); 4],
        &[END],
        &[Step::Wheel(free, 1.0); 4],
        &[row],
    ];
    let row = trigger("fixture.row0");
    let what = "PageDown over the hidden part, then End while hidden";
    assert_both(&resolver, &steps.concat(), &[row.clone(), row], what);
}

/// A rack that has settled asks for no more frames.
#[kithara::test]
fn a_settled_rack_asks_for_no_frames() {
    let resolver = documents();
    let top = probe(list());
    let ui = compiled(&resolver);
    let mut host = Immediate::mount(app(), &ui, racked(), WINDOW);
    host.wheel_at(top, -2.0);
    let settled = host.frames();

    host.hover_at(top);
    host.window_at(top, RedrawRequested(Instant::now()));

    assert_eq!(host.frames(), settled);
}

#[kithara::test]
fn a_rail_over_a_full_width_field_takes_the_press() {
    let rooted = r#"Scroll(id: "list", size: (w: Fill, h: Fill),
        child: Column(gap: 0.0, pad: 0.0, children: [
            Search(id: "query", size: (w: Fill, h: Fixed(26.0)),
                read: Model(id: "fixture.query"), write: Command(id: "fixture.query")),
            Spacer(id: "tail", size: Some((w: Fill, h: Fixed(2000.0)))),
        ]))"#;
    let resolver = page("app-bar", rooted, false);
    let field = with_retained(&resolver, app(), |ui| laid(ui, "demo/query"));
    let inside = centre(field);
    for rail in [
        pt(field.x + 2.0, inside.y),
        pt(field.x + field.w - 2.0, inside.y),
    ] {
        assert_both(
            &resolver,
            &[
                Step::Click(rail),
                Step::Type("a", Code::KeyA),
                Step::Click(inside),
                Step::Type("b", Code::KeyB),
            ],
            &[query("b")],
            "a rail press over a full-width field, then a press in the field",
        );
    }
}

#[kithara::test]
fn the_section_header_covers_rows_only_after_it_reaches_the_edge() {
    let source = r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)),
        child: Pressable(id: "start", press: Command(id: "fixture.row0"),
            child: Spacer(id: "start-face", size: (w: Fill, h: Fixed(40.0)))),
        section: Some((
            header: Pressable(id: "head", press: Command(id: "fixture.shut"),
                child: Spacer(id: "head-face", size: (w: Fill, h: Fixed(20.0)))),
            rows: Column(gap: 0.0, pad: 0.0, children: [
                Pressable(id: "first", press: Command(id: "fixture.row1"),
                    child: Spacer(id: "first-face", size: (w: Fill, h: Fixed(100.0)))),
                Pressable(id: "last", press: Command(id: "fixture.row2"),
                    child: Spacer(id: "last-face", size: (w: Fill, h: Fixed(40.0))))]),
        ))), Spacer(id: "foot", size: (w: Fill, h: Fill))])"#;
    let resolver = page("page", source, false);
    let top = pt(100.0, 10.0);
    let lower = pt(100.0, 50.0);
    assert_both(
        &resolver,
        &[
            Step::Click(top),
            Step::Click(lower),
            END,
            Step::Click(top),
            Step::Click(pt(100.0, 25.0)),
            Step::Click(lower),
            HOME,
            Step::Click(top),
            Step::Click(lower),
        ],
        &[
            trigger("fixture.row0"),
            trigger("fixture.shut"),
            trigger("fixture.shut"),
            trigger("fixture.row1"),
            trigger("fixture.row2"),
            trigger("fixture.row0"),
            trigger("fixture.shut"),
        ],
        "the header takes the covered press and returns to its flow position",
    );
}

#[kithara::test]
fn the_pinned_header_does_not_take_a_held_dial_when_the_dock_collapses() {
    use super::dial::write;
    let source = r#"Column(gap: 0.0, pad: 0.0, size: (w: Fill, h: Fill), children: [
        Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)),
            child: Column(gap: 0.0, pad: 0.0, size: (w: Fill, h: Shrink), children: [
                Spacer(id: "short", size: (w: Fill, h: Fixed(40.0))),
                Optional(id: "dock", hidden: Model(id: "fixture.open"),
                    child: Spacer(id: "tall", size: (w: Fill, h: Fixed(60.0))))]),
            section: Some((
                header: Pressable(id: "head", press: Command(id: "fixture.shut"),
                    child: Spacer(id: "head-face", size: (w: Fill, h: Fixed(20.0)))),
                rows: Column(gap: 0.0, pad: 0.0, children: [
                    BipolarKnob(id: "dial", read: Model(id: "fixture.dial"),
                        write: Parameter(id: "fixture.dial"), press: Command(id: "fixture.burger")),
                    Spacer(id: "tail", size: (w: Fill, h: Fixed(160.0)))]),
            ))),
        Spacer(id: "foot", size: (w: Fill, h: Fill)),
    ])"#;
    let resolver = page("page", source, false);
    let start = [Step::Click(pt(100.0, 10.0)), PAGE_DOWN];
    let dial = with_retained(&resolver, app(), |ui| {
        play_retained(ui, &start);
        centre(laid(ui, "demo/dial"))
    });
    let over = pt(dial.x, dial.y - 35.0);
    let steps = [
        start.as_slice(),
        &[
            Step::Touch(1, PointerPhase::Down, dial),
            Step::Touch(1, PointerPhase::Move, over),
            Step::Touch(1, PointerPhase::Cancel, over),
            Step::Resize((360, 320)),
            Step::Click(pt(100.0, 10.0)),
        ],
    ]
    .concat();
    assert_both(
        &resolver,
        &steps,
        &[
            trigger("fixture.burger"),
            write("fixture.dial", WriteValue::Scalar(0.75)),
            write("fixture.dial", WriteValue::Scalar(0.5)),
            trigger("fixture.shut"),
        ],
        "a covered dial keeps its finger until cancellation",
    );
}

struct DockApp {
    dial: Cell<f64>,
    gain: Cell<f64>,
    hidden: Cell<bool>,
    slot: Cell<usize>,
    published: Vec<UiEvent>,
}

impl DockApp {
    fn new() -> Self {
        Self {
            dial: Cell::new(0.5),
            gain: Cell::new(0.5),
            hidden: Cell::new(false),
            slot: Cell::new(0),
            published: Vec::new(),
        }
    }
}

impl Reads for DockApp {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "fixture.mode" => Some(ReadValue::Scalar(if self.slot.get() == 0 {
                0.0
            } else {
                1.0
            })),
            "fixture.disabled" => Some(ReadValue::Bool(self.hidden.get())),
            "fixture.dial" => Some(ReadValue::Scalar(self.dial.get())),
            "fixture.gain" => Some(ReadValue::Scalar(self.gain.get())),
            _ => None,
        }
    }
}

impl App for DockApp {
    fn document(&self) -> &str {
        "page.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        racked()
    }

    fn update(&mut self, event: UiEvent) {
        match &event {
            UiEvent::Write {
                key,
                value: WriteValue::Scalar(value),
            } if key == "fixture.dial" => self.dial.set(*value),
            UiEvent::Write {
                key,
                value: WriteValue::Scalar(value),
            } if key == "fixture.gain" => self.gain.set(*value),
            UiEvent::Write {
                key,
                value: WriteValue::Trigger,
            } if key == "fixture.show1" => self.slot.set(1),
            _ => {}
        }
        self.published.push(event);
    }
}

fn dock_rack(control: &str) -> MemResolver {
    let mut resolver = page(
        "page",
        r#"Column(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
            Optional(id: "rack", hidden: Model(id: "fixture.disabled"),
                child: Scroll(id: "list", size: (w: Fill, h: Fixed(180.0)),
                    child: Adaptive(id: "dock", measure: Read(Model(id: "fixture.mode")),
                        base: Include(id: "dock0", source: "dock0.kmodule.ron"),
                        steps: [(from: 1.0, node: Include(id: "dock1", source: "dock1.kmodule.ron"))]),
                    section: Some((
                        header: Spacer(id: "head", size: (w: Fill, h: Fixed(20.0))),
                        rows: Column(gap: 0.0, pad_x: 16.0, pad_y: 0.0, children: [
                            BipolarKnob(id: "cell", read: Model(id: "fixture.dial"),
                                write: Parameter(id: "fixture.dial"), press: Command(id: "fixture.show1")),
                            Spacer(id: "tail", size: (w: Fill, h: Fixed(120.0))),
                        ]),
                    )))),
        ])"#,
        false,
    );
    for (file, id, param) in [
        ("dock0.kmodule.ron", "dock-zero", "fixture.dial"),
        ("dock1.kmodule.ron", "dock-one", "fixture.gain"),
    ] {
        resolver.insert(
            file,
            &format!(
                r#"(schema: "kithara.module", version: 1, id: "{id}",
                    root: Row(size: (w: Fill, h: Fixed(48.0)), gap: 0.0, pad_x: 16.0, pad_y: 0.0, children: [
                        {control}(id: "p0", size: (w: Fixed(34.0), h: Fixed(34.0)),
                            read: Model(id: "{param}"), write: Parameter(id: "{param}")),
                    ]))"#
            ),
        );
    }
    resolver
}

fn retained_dock_events(resolver: &MemResolver, end_with_cancel: bool) -> (Pt, Pt, Vec<UiEvent>) {
    let endpoints = dial_endpoints();
    let mut ui = Ui::new(
        DockApp::new(),
        dial_config(&endpoints, resolver),
        WINDOW,
        1.0,
    )
    .expect("retained dock mounts");
    let knob = centre(laid(&ui, "demo/dock0/p0"));
    let cell = centre(laid(&ui, "demo/cell"));
    let knob_up = pt(knob.x, knob.y - 14.0);
    let knob_more = pt(knob.x, knob.y - 28.0);
    let cell_up = pt(cell.x, cell.y - 35.0);
    let touch = |ui: &mut Ui<'_, DockApp>, id, phase, at| {
        let input = PointerInput::new(PointerId::finger(id), None, phase, Some(at), 1);
        ui.input(Input::Pointer(input));
    };
    let step_frame = |ui: &mut Ui<'_, DockApp>| {
        ui.frame(Duration::ZERO);
        ui.scene().expect("retained dock draws");
    };

    touch(&mut ui, 1, PointerPhase::Down, knob);
    touch(&mut ui, 1, PointerPhase::Move, knob_up);
    ui.app().slot.set(1);
    step_frame(&mut ui);
    touch(&mut ui, 1, PointerPhase::Move, knob_more);
    if end_with_cancel {
        touch(&mut ui, 1, PointerPhase::Cancel, knob_more);
    }
    touch(&mut ui, 1, PointerPhase::Up, knob_more);

    touch(&mut ui, 1, PointerPhase::Down, knob);
    touch(&mut ui, 1, PointerPhase::Move, knob_up);
    if end_with_cancel {
        touch(&mut ui, 1, PointerPhase::Cancel, knob_up);
    }
    touch(&mut ui, 1, PointerPhase::Up, knob_up);

    ui.app().slot.set(0);
    ui.app().dial.set(0.5);
    step_frame(&mut ui);
    touch(&mut ui, 2, PointerPhase::Down, cell);
    touch(&mut ui, 2, PointerPhase::Move, cell_up);
    touch(&mut ui, 2, PointerPhase::Up, cell_up);

    ui.app().dial.set(0.5);
    ui.app().gain.set(0.5);
    step_frame(&mut ui);
    touch(&mut ui, 3, PointerPhase::Down, knob);
    touch(&mut ui, 3, PointerPhase::Move, knob_up);
    ui.app().hidden.set(true);
    step_frame(&mut ui);
    touch(&mut ui, 3, PointerPhase::Move, knob_more);
    if end_with_cancel {
        touch(&mut ui, 3, PointerPhase::Cancel, knob_more);
    }
    touch(&mut ui, 3, PointerPhase::Up, knob_more);
    ui.app().hidden.set(false);
    step_frame(&mut ui);
    touch(&mut ui, 4, PointerPhase::Down, knob);
    touch(&mut ui, 4, PointerPhase::Move, knob_up);
    touch(&mut ui, 4, PointerPhase::Up, knob_up);

    (knob, cell, ui.app().published.clone())
}

fn immediate_dock_events(
    resolver: &MemResolver,
    knob: Pt,
    cell: Pt,
    end_with_cancel: bool,
) -> Vec<UiEvent> {
    let endpoints = dial_endpoints();
    let compiled_ui = compile_page(resolver, &endpoints).expect("dock fixture compiles");
    let mut host = Immediate::mount(DockApp::new(), &compiled_ui, racked(), WINDOW);
    let knob_up = pt(knob.x, knob.y - 14.0);
    let knob_more = pt(knob.x, knob.y - 28.0);
    let cell_up = pt(cell.x, cell.y - 35.0);

    host.finger_at(1, PointerPhase::Down, knob);
    host.finger_at(1, PointerPhase::Move, knob_up);
    host.app().slot.set(1);
    host.finger_at(1, PointerPhase::Move, knob_more);
    if end_with_cancel {
        host.finger_at(1, PointerPhase::Cancel, knob_more);
    }
    host.finger_at(1, PointerPhase::Up, knob_more);

    host.finger_at(1, PointerPhase::Down, knob);
    host.finger_at(1, PointerPhase::Move, knob_up);
    if end_with_cancel {
        host.finger_at(1, PointerPhase::Cancel, knob_up);
    }
    host.finger_at(1, PointerPhase::Up, knob_up);

    host.app().slot.set(0);
    host.app().dial.set(0.5);
    host.finger_at(2, PointerPhase::Down, cell);
    host.finger_at(2, PointerPhase::Move, cell_up);
    host.finger_at(2, PointerPhase::Up, cell_up);

    host.app().dial.set(0.5);
    host.app().gain.set(0.5);
    host.finger_at(3, PointerPhase::Down, knob);
    host.finger_at(3, PointerPhase::Move, knob_up);
    host.app().hidden.set(true);
    host.finger_at(3, PointerPhase::Move, knob_more);
    if end_with_cancel {
        host.finger_at(3, PointerPhase::Cancel, knob_more);
    }
    host.finger_at(3, PointerPhase::Up, knob_more);
    host.app().hidden.set(false);
    host.finger_at(4, PointerPhase::Down, knob);
    host.finger_at(4, PointerPhase::Move, knob_up);
    host.finger_at(4, PointerPhase::Up, knob_up);

    host.app().published.clone()
}

fn assert_close_events(host: &str, actual: &[UiEvent], expected: &[UiEvent]) {
    assert_eq!(actual.len(), expected.len(), "{host}: {actual:?}");
    for (got, want) in actual.iter().zip(expected) {
        let matches = match (got, want) {
            (
                UiEvent::Write {
                    key: got_key,
                    value: WriteValue::Scalar(got_val),
                },
                UiEvent::Write {
                    key: want_key,
                    value: WriteValue::Scalar(want_val),
                },
            ) => got_key == want_key && (got_val - want_val).abs() < 1.0e-5,
            _ => got == want,
        };
        assert!(matches, "{host}: {got:?} != {want:?}");
    }
}

#[kithara::test]
fn model_driven_dock_replacement_and_rack_removal_revoke_only_the_replaced_knob_capture() {
    for (control, end_with_cancel) in [
        ("Knob", false),
        ("BipolarKnob", false),
        ("BipolarKnob", true),
    ] {
        let resolver = dock_rack(control);
        let (knob, cell, retained) = retained_dock_events(&resolver, end_with_cancel);
        let immediate = immediate_dock_events(&resolver, knob, cell, end_with_cancel);
        let mut expected = vec![
            dial_write("fixture.dial", WriteValue::Scalar(0.6)),
            dial_write("fixture.gain", WriteValue::Scalar(0.6)),
        ];
        if end_with_cancel {
            expected.push(dial_write("fixture.gain", WriteValue::Scalar(0.5)));
        }
        expected.extend([
            trigger("fixture.show1"),
            dial_write("fixture.dial", WriteValue::Scalar(0.75)),
            dial_write("fixture.gain", WriteValue::Scalar(0.6)),
            dial_write("fixture.gain", WriteValue::Scalar(0.7)),
        ]);
        assert_close_events("retained", &retained, &expected);
        assert_close_events("immediate", &immediate, &expected);
    }
}
