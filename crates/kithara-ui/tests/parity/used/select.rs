use std::cell::Cell;

use iced::{
    Size,
    advanced::{
        layout::{Layout, Limits},
        widget::Tree,
    },
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    compile::compile,
    draw::{Pt, Rect},
    ids::EndpointId,
    interact::{Input, MOUSE, PointerInput, PointerPhase},
    registry::{EndpointCategory, EndpointDesc, EndpointRegistry, ValueKind},
    render::{Clock, Ctx, ReadValue, Reads, Skin, UiEvent, WriteValue, tree},
    source::{MemResolver, UiConfig},
    view,
};
use masonry::{accesskit::Role, core::Handled};
use num_traits::cast::AsPrimitive;

use crate::{immediate::Immediate, shared::renderer};

const WINDOW: (u32, u32) = (400, 40);
const PICKER: &str = "row/picker";
const NEIGHBOUR: &str = "row/neighbour";
const EPS: f32 = 1e-3;

struct SelectRegistry {
    endpoint: EndpointDesc,
    active: EndpointDesc,
}

impl SelectRegistry {
    fn new() -> Self {
        Self {
            endpoint: EndpointDesc::new(ValueKind::Text),
            active: EndpointDesc::new(ValueKind::Bool),
        }
    }
}

impl EndpointRegistry for SelectRegistry {
    fn endpoint(&self, category: EndpointCategory, id: &EndpointId) -> Option<&EndpointDesc> {
        match (category, id.0.as_str()) {
            (EndpointCategory::Model, "demo.select" | "demo.bpm" | "demo.timer") => {
                Some(&self.endpoint)
            }
            (EndpointCategory::Model, "demo.record") => Some(&self.active),
            (EndpointCategory::Parameter, "demo.next") => Some(&self.endpoint),
            _ => None,
        }
    }
}

struct SelectState<'state> {
    value: &'state Cell<Option<&'static str>>,
}

impl Reads for SelectState<'_> {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        if matches!(
            kithara_ui::render::Scope::split(endpoint).0,
            "demo.select" | "deck.stream.quality"
        ) {
            self.value.get().map(ReadValue::Text)
        } else {
            None
        }
    }
}

impl App for SelectState<'_> {
    fn document(&self) -> &str {
        "select.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        builtin::skin()
    }

    fn update(&mut self, _: UiEvent) {}
}

fn documents(options: &str) -> MemResolver {
    row(options, "Shrink", "")
}

fn row(options: &str, width: &str, prefix: &str) -> MemResolver {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "select.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "select",
            root: Module(instance: "row", source: "select.kmodule.ron", size: (w: Fill, h: Fill)))"#,
    );
    resolver.insert(
        "select.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1, id: "select", chrome: Plain,
            root: Row(
                size: (w: Fill, h: Fill),
                gap: 8.0,
                pad: 0.0,
                children: [
                    {prefix}
                    Select(
                        id: "picker",
                        size: (w: {width}, h: Fixed(26.0)),
                        {options}
                        read: Model(id: "demo.select"),
                    ),
                    PresetSelector(
                        id: "neighbour",
                        write: Parameter(id: "demo.next"),
                        size: (w: Fixed(64.0), h: Fixed(26.0)),
                    ),
                ],
            ))"#,
        ),
    );
    resolver
}

fn immediate_row_boxes(
    ui: &kithara_ui::compile::CompiledUi,
    reads: &dyn Reads,
    skin: &Skin,
) -> (Rect, Rect) {
    let mut element = tree::render(
        &ui.root,
        Ctx::new(ui, reads, &view::EMPTY, skin.document(), Clock::default()).with_viewport(Some(
            Rect {
                x: 0.0,
                y: 0.0,
                w: WINDOW.0.as_(),
                h: WINDOW.1.as_(),
            },
        )),
        skin,
    );
    let mut state = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut state,
        &renderer(),
        &Limits::new(Size::ZERO, Size::new(WINDOW.0.as_(), WINDOW.1.as_())),
    );
    let mut layout = Layout::new(&node);
    while layout.children().count() == 1 {
        layout = layout
            .children()
            .next()
            .expect("single-child wrapper must have a child");
    }
    let mut children = layout.children();
    (
        children.next().expect("select child").bounds().into(),
        children.next().expect("neighbour child").bounds().into(),
    )
}

fn assert_same_rect(label: &str, before: Rect, after: Rect) {
    assert!(
        (before.x - after.x).abs() <= EPS
            && (before.y - after.y).abs() <= EPS
            && (before.w - after.w).abs() <= EPS
            && (before.h - after.h).abs() <= EPS,
        "{label} moved: {before:?} -> {after:?}"
    );
}

#[kithara::test]
fn a_select_keeps_its_box_and_sibling_position_across_options_on_both_hosts() {
    let endpoints = SelectRegistry::new();
    let resolver = documents(r#"options: ["A", "Scarlett 4i4 USB"],"#);
    let skin = builtin::skin();
    let value = Cell::new(Some("A"));

    let mut retained = Ui::new(
        SelectState { value: &value },
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        WINDOW,
        1.0,
    )
    .unwrap_or_else(|error| panic!("retained select layout must mount: {error}"));
    let ret_picker_short = retained
        .rect_of(PICKER)
        .unwrap_or_else(|| panic!("missing retained {PICKER}"));
    let ret_neighbour_short = retained
        .rect_of(NEIGHBOUR)
        .unwrap_or_else(|| panic!("missing retained {NEIGHBOUR}"));
    assert!(
        ret_picker_short.w < 200.0,
        "shrink select must size to content, got {}",
        ret_picker_short.w
    );
    assert!(
        (ret_neighbour_short.x - (ret_picker_short.x + ret_picker_short.w + 8.0)).abs() <= EPS,
        "neighbour must sit right after select: {ret_picker_short:?} -> {ret_neighbour_short:?}"
    );

    let compiled = compile(
        "select.klayout.ron",
        &resolver,
        &endpoints,
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .unwrap_or_else(|error| panic!("select layout must compile: {error}"));
    let (imm_picker_short, imm_neighbour_short) =
        immediate_row_boxes(&compiled, &SelectState { value: &value }, skin);

    value.set(Some("Scarlett 4i4 USB"));
    retained.frame(Duration::from_millis(16));
    let ret_picker_long = retained
        .rect_of(PICKER)
        .unwrap_or_else(|| panic!("missing retained {PICKER}"));
    let ret_neighbour_long = retained
        .rect_of(NEIGHBOUR)
        .unwrap_or_else(|| panic!("missing retained {NEIGHBOUR}"));
    let (imm_picker_long, imm_neighbour_long) =
        immediate_row_boxes(&compiled, &SelectState { value: &value }, skin);

    assert_same_rect("retained select", ret_picker_short, ret_picker_long);
    assert_same_rect(
        "retained neighbour",
        ret_neighbour_short,
        ret_neighbour_long,
    );
    assert_same_rect("immediate select", imm_picker_short, imm_picker_long);
    assert_same_rect(
        "immediate neighbour",
        imm_neighbour_short,
        imm_neighbour_long,
    );
    assert_same_rect("host parity select", ret_picker_short, imm_picker_short);
    assert_same_rect(
        "host parity neighbour",
        ret_neighbour_short,
        imm_neighbour_short,
    );
}

#[kithara::test]
fn a_shrink_select_without_options_relayouts_when_its_value_grows_on_both_hosts() {
    let endpoints = SelectRegistry::new();
    let resolver = documents("");
    let skin = builtin::skin();
    let value = Cell::new(Some("A"));

    let mut retained = Ui::new(
        SelectState { value: &value },
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        WINDOW,
        1.0,
    )
    .unwrap_or_else(|error| panic!("retained select layout must mount: {error}"));
    let ret_picker_short = retained
        .rect_of(PICKER)
        .unwrap_or_else(|| panic!("missing retained {PICKER}"));
    let ret_neighbour_short = retained
        .rect_of(NEIGHBOUR)
        .unwrap_or_else(|| panic!("missing retained {NEIGHBOUR}"));

    let compiled = compile(
        "select.klayout.ron",
        &resolver,
        &endpoints,
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .unwrap_or_else(|error| panic!("select layout must compile: {error}"));
    let (imm_picker_short, imm_neighbour_short) =
        immediate_row_boxes(&compiled, &SelectState { value: &value }, skin);

    value.set(Some("Scarlett 4i4 USB"));
    retained.frame(Duration::from_millis(16));
    let ret_picker_long = retained
        .rect_of(PICKER)
        .unwrap_or_else(|| panic!("missing retained {PICKER}"));
    let ret_neighbour_long = retained
        .rect_of(NEIGHBOUR)
        .unwrap_or_else(|| panic!("missing retained {NEIGHBOUR}"));
    let (imm_picker_long, imm_neighbour_long) =
        immediate_row_boxes(&compiled, &SelectState { value: &value }, skin);

    assert!(
        ret_picker_long.w > ret_picker_short.w + 20.0,
        "retained select without options must grow: {ret_picker_short:?} -> {ret_picker_long:?}"
    );
    assert!(
        ret_neighbour_long.x > ret_neighbour_short.x + 20.0,
        "retained neighbour must shift right: {ret_neighbour_short:?} -> {ret_neighbour_long:?}"
    );
    assert_same_rect(
        "host parity short select",
        ret_picker_short,
        imm_picker_short,
    );
    assert_same_rect(
        "host parity short neighbour",
        ret_neighbour_short,
        imm_neighbour_short,
    );
    value.set(Some("A"));
    retained.frame(Duration::from_millis(16));
    let (picker, neighbour) = immediate_row_boxes(&compiled, &SelectState { value: &value }, skin);
    assert_same_rect("shrunk select", ret_picker_short, picker);
    assert_same_rect("shrunk neighbour", ret_neighbour_short, neighbour);
    assert_same_rect("retained shrink", picker, retained.rect_of(PICKER).unwrap());
    assert_same_rect(
        "retained return",
        neighbour,
        retained.rect_of(NEIGHBOUR).unwrap(),
    );
    assert_same_rect("host parity long select", ret_picker_long, imm_picker_long);
    assert_same_rect(
        "host parity long neighbour",
        ret_neighbour_long,
        imm_neighbour_long,
    );
}

#[kithara::test]
fn a_select_restores_its_fallback_box_when_the_binding_disappears_on_both_hosts() {
    const LONG: &str = "WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW";
    for options in [
        r#"label: "Choose an audio output device", options: ["A", "Mid", "Scarlett 4i4 USB"],"#,
        r#"options: ["Scarlett 4i4 USB", "Mid", "A"],"#,
        r#"label: "Choose an audio output device","#,
        "",
    ] {
        let endpoints = SelectRegistry::new();
        let resolver = documents(options);
        let skin = builtin::skin();
        let value = Cell::new(Some("A"));
        let mut retained = Ui::new(
            SelectState { value: &value },
            Config::builder()
                .endpoints(&endpoints)
                .resolver(&resolver)
                .text(builtin::text_doc())
                .build(),
            WINDOW,
            1.0,
        )
        .unwrap_or_else(|error| panic!("retained select must mount: {error}"));
        let compiled = compile(
            "select.klayout.ron",
            &resolver,
            &endpoints,
            builtin::skin_doc(),
            builtin::text_doc(),
            &UiConfig::default(),
            &view::EMPTY,
        )
        .unwrap_or_else(|error| panic!("select must compile: {error}"));
        let mut before = None;
        for next in [
            Some("A"),
            Some("Mid"),
            Some("Scarlett 4i4 USB"),
            Some("Mid"),
            Some("A"),
            None,
            Some("Mid"),
            Some(LONG),
            Some("A"),
        ] {
            value.set(next);
            retained.frame(Duration::from_millis(16));
            let ret_picker = retained.rect_of(PICKER).expect("select stays mounted");
            let ret_neighbour = retained
                .rect_of(NEIGHBOUR)
                .expect("neighbour stays mounted");
            let (imm_picker, imm_neighbour) =
                immediate_row_boxes(&compiled, &SelectState { value: &value }, skin);
            if next == Some(LONG) && options.contains("options:") {
                assert!(
                    ret_picker.w < 300.0 && imm_picker.w < 300.0,
                    "external value: Iced {imm_picker:?}, Masonry {ret_picker:?}"
                );
            }
            assert_same_rect("host parity select", ret_picker, imm_picker);
            assert_same_rect("host parity neighbour", ret_neighbour, imm_neighbour);
            if !options.is_empty() && options.contains("options:") {
                if let Some((picker, neighbour)) = before {
                    assert_same_rect("fallback select", picker, ret_picker);
                    assert_same_rect("fallback neighbour", neighbour, ret_neighbour);
                }
                before = Some((ret_picker, ret_neighbour));
            }
        }
    }
}

#[kithara::test]
fn a_long_multiword_quality_stays_one_line_on_both_hosts() {
    let mut endpoints = kithara_ui::registry::MapEndpoints::default();
    builtin::endpoints::insert_builtin_endpoints(&mut endpoints);
    let mut resolver = builtin::resolver();
    resolver.insert(
        "select.klayout.ron",
        r#"(schema: "kithara.layout", version: 1,
        id: "quality", root: Module(instance: "row", source: "modules/deck/quality.kmodule.ron",
            with: { "deck": "a", "menu": "quality" }, size: (w: Fill, h: Fill)))"#,
    );
    let value = Cell::new(Some("AUTO"));
    let skin = builtin::skin();
    let mut retained = Ui::new(
        SelectState { value: &value },
        Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .build(),
        WINDOW,
        1.0,
    )
    .unwrap_or_else(|error| panic!("quality module must mount: {error}"));
    let compiled = compile(
        "select.klayout.ron",
        &resolver,
        &endpoints,
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .unwrap_or_else(|error| panic!("quality module must compile: {error}"));
    let mut baseline = None;
    for label in [
        "AUTO",
        "Studio Master Lossless High Resolution Audio Variant",
        "AUTO",
    ] {
        value.set(Some(label));
        retained.frame(Duration::from_millis(16));
        let retained_box = retained
            .rect_of("row/value")
            .expect("quality value stays mounted");
        let reads = SelectState { value: &value };
        let mut element = tree::render(
            &compiled.root,
            Ctx::new(
                &compiled,
                &reads,
                &view::EMPTY,
                skin.document(),
                Clock::default(),
            )
            .with_viewport(Some(Rect {
                x: 0.0,
                y: 0.0,
                w: 400.0,
                h: 40.0,
            })),
            skin,
        );
        let mut state = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut state,
            &renderer(),
            &Limits::new(Size::ZERO, Size::new(400.0, 40.0)),
        );
        let mut layouts = vec![Layout::new(&node)];
        let immediate_box = loop {
            let layout = layouts.pop().expect("quality value has its fixed width");
            let bounds = Rect::from(layout.bounds());
            if (bounds.w - 60.0).abs() <= EPS {
                break bounds;
            }
            layouts.extend(layout.children());
        };
        assert_eq!(retained_box.w, 60.0);
        assert_eq!(
            crate::shared::snapped(retained_box)[3],
            crate::shared::snapped(immediate_box)[3]
        );
        assert!(
            retained_box.h < 20.0,
            "quality must stay one line: {retained_box:?}"
        );
        if let Some((retained_before, immediate_before)) = baseline {
            assert_same_rect("retained quality", retained_before, retained_box);
            assert_same_rect("immediate quality", immediate_before, immediate_box);
        }
        baseline = Some((retained_box, immediate_box));
    }
}

struct Live<'fixture> {
    step: &'fixture Cell<usize>,
    long: &'fixture str,
    events: Vec<UiEvent>,
}

impl Reads for Live<'_> {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let step = self.step.get();
        match endpoint {
            "demo.bpm" => Some(ReadValue::Text(if step == 0 { "99" } else { "100" })),
            "demo.record" => Some(ReadValue::Bool((2..5).contains(&step))),
            "demo.timer" => Some(ReadValue::Text(if step < 3 { "09:59" } else { "10:00" })),
            "demo.select" => Some(ReadValue::Text(if step < 4 { "A" } else { self.long })),
            _ => None,
        }
    }
}

impl App for Live<'_> {
    fn document(&self) -> &str {
        "select.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        builtin::skin()
    }

    fn update(&mut self, event: UiEvent) {
        self.events.push(event);
    }
}

fn retained_row(ui: &mut Ui<'_, Live<'_>>, expected: &str) -> Rect {
    ui.set_access_tree(true).expect("enable access tree");
    let (_, update) = ui.render().expect("render retained row").split();
    let nodes = update.expect("access tree update").nodes;
    let (picker, select) = nodes
        .iter()
        .find(|(_, node)| node.role() == Role::ComboBox)
        .expect("select access node");
    assert_eq!(select.value(), Some(expected));
    let (_, row) = nodes
        .iter()
        .find(|(_, node)| node.children().contains(picker))
        .expect("select parent");
    assert_eq!(row.children().len(), 5);
    assert_eq!(row.children()[3], *picker);
    let bounds = row
        .transform()
        .expect("row transform")
        .transform_rect_bbox(row.bounds().expect("row bounds"));
    Rect {
        x: bounds.x0.as_(),
        y: bounds.y0.as_(),
        w: bounds.width().as_(),
        h: bounds.height().as_(),
    }
}

#[kithara::test(timeout(Long))]
fn size_stability_keeps_the_pressed_neighbour_across_live_updates_on_both_hosts() {
    for (options, width) in [(r#"options: ["A", "B"],"#, "Shrink"), ("", "Fixed(120.0)")] {
        let resolver = row(
            options,
            width,
            r#"
            Text(id: "bpm", style: Mono, read: Model(id: "demo.bpm"), size: (w: Fixed(40.0), h: Fixed(26.0))),
            Button(id: "rec", label: "REC", read: Model(id: "demo.record"), size: (w: Fixed(48.0), h: Fixed(26.0))),
            Text(id: "timer", style: Mono, read: Model(id: "demo.timer"), size: (w: Fixed(60.0), h: Fixed(26.0))),
        "#,
        );
        let endpoints = SelectRegistry::new();
        let step = Cell::new(0);
        let long = "W".repeat(128);
        let app = || Live {
            step: &step,
            long: &long,
            events: Vec::new(),
        };
        let compiled = compile(
            "select.klayout.ron",
            &resolver,
            &endpoints,
            builtin::skin_doc(),
            builtin::text_doc(),
            &UiConfig::default(),
            &view::EMPTY,
        )
        .unwrap();
        let mut iced = Immediate::mount(app(), &compiled, builtin::skin(), WINDOW);
        let mut retained = Ui::new(
            app(),
            Config::builder()
                .endpoints(&endpoints)
                .resolver(&resolver)
                .text(builtin::text_doc())
                .build(),
            WINDOW,
            1.0,
        )
        .unwrap();
        let paths = ["row/bpm", "row/rec", "row/timer", PICKER, NEIGHBOUR];
        let before = paths.map(|path| retained.rect_of(path).unwrap());
        if options.is_empty() {
            assert_eq!(before[3].w, 120.0);
        }
        let at = Pt {
            x: before[4].x + before[4].w * 0.25,
            y: before[4].y + 10.0,
        };
        let pointer = |phase| Input::Pointer(PointerInput::new(MOUSE, None, phase, Some(at), 1));
        retained.input(pointer(PointerPhase::Move));
        let row = retained_row(&mut retained, "A");
        assert_eq!(retained.input(pointer(PointerPhase::Down)), Handled::Yes);
        assert!(iced.press_at(at));
        for index in 0..=5 {
            step.set(index);
            retained.frame(Duration::from_millis(16));
            let (_, update) = retained.render().unwrap().split();
            if index == 4 {
                let expected = long.as_str();
                assert!(
                    update
                        .unwrap()
                        .nodes
                        .iter()
                        .any(|(_, node)| node.value() == Some(expected))
                );
            }
            assert!(iced.hover_at(at));
            let semantics = iced.semantics();
            let now = paths.map(|path| semantics.bounds(path).unwrap());
            assert_same_rect(
                "retained row",
                row,
                retained_row(&mut retained, if index >= 4 { long.as_str() } else { "A" }),
            );
            assert_same_rect("immediate row", row, semantics.parent(PICKER).unwrap());
            let mounted = paths.map(|path| retained.rect_of(path).unwrap());
            assert_eq!(now.len(), paths.len());
            assert!(
                (now[3].w - before[3].w).abs() <= EPS && (mounted[3].w - before[3].w).abs() <= EPS,
                "step {index}: initial {:?}, Iced {now:?}, Masonry {mounted:?}",
                before
            );
            for (i, path) in paths.iter().enumerate() {
                assert_same_rect(path, before[i], mounted[i]);
                assert_same_rect(path, before[i], now[i]);
            }
            for boxes in [&now[..], &mounted[..]] {
                assert_eq!(
                    boxes.iter().position(|r| r.x <= at.x
                        && at.x < r.x + r.w
                        && r.y <= at.y
                        && at.y < r.y + r.h),
                    Some(4)
                );
            }
            assert!(iced.app().events.is_empty());
            assert_eq!(retained.app().events, iced.app().events);
            assert_eq!(
                semantics.value(PICKER),
                Some(if index >= 4 { long.as_str() } else { "A" })
            );
        }
        assert_eq!(retained.input(pointer(PointerPhase::Up)), Handled::Yes);
        assert!(iced.release_at(at));
        assert_eq!(
            retained.app().events,
            [UiEvent::Write {
                key: "demo.next".to_owned(),
                value: WriteValue::Text(builtin::MICRO_PRESET.to_owned()),
            }]
        );
        assert_eq!(iced.app().events, retained.app().events);
    }
}
