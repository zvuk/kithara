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
    draw::Rect,
    ids::EndpointId,
    registry::{EndpointCategory, EndpointDesc, EndpointRegistry, ValueKind},
    render::{Clock, Ctx, ReadValue, Reads, Skin, UiEvent, tree},
    source::{MemResolver, UiConfig},
    view,
};
use num_traits::cast::AsPrimitive;

use crate::shared::renderer;

const WINDOW: (u32, u32) = (400, 40);
const PICKER: &str = "row/picker";
const NEIGHBOUR: &str = "row/neighbour";
const EPS: f32 = 1e-3;

struct SelectRegistry {
    endpoint: EndpointDesc,
}

impl SelectRegistry {
    fn new() -> Self {
        Self {
            endpoint: EndpointDesc::new(ValueKind::Text),
        }
    }
}

impl EndpointRegistry for SelectRegistry {
    fn endpoint(&self, category: EndpointCategory, id: &EndpointId) -> Option<&EndpointDesc> {
        (category == EndpointCategory::Model && id.0 == "demo.select").then_some(&self.endpoint)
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
                size: (w: Fill, h: Fixed(26.0)),
                gap: 8.0,
                pad: 0.0,
                children: [
                    Select(
                        id: "picker",
                        size: (w: Shrink, h: Fixed(26.0)),
                        {options}
                        read: Model(id: "demo.select"),
                    ),
                    Button(
                        id: "neighbour",
                        label: "NEXT",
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
    let picker = Rect::from(
        children
            .next()
            .expect("select control must appear first")
            .bounds(),
    );
    let neighbour = Rect::from(
        children
            .next()
            .expect("neighbour button must appear second")
            .bounds(),
    );
    (picker, neighbour)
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
    assert_same_rect("host parity long select", ret_picker_long, imm_picker_long);
    assert_same_rect(
        "host parity long neighbour",
        ret_neighbour_long,
        imm_neighbour_long,
    );
}

#[kithara::test]
fn a_select_restores_its_fallback_box_when_the_binding_disappears_on_both_hosts() {
    for options in [
        r#"label: "Choose an audio output device", options: ["A", "USB"],"#,
        r#"options: ["Scarlett 4i4 USB", "A"],"#,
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
        for next in [Some("A"), None, Some("USB")] {
            value.set(next);
            retained.frame(Duration::from_millis(16));
            let ret_picker = retained.rect_of(PICKER).expect("select stays mounted");
            let ret_neighbour = retained
                .rect_of(NEIGHBOUR)
                .expect("neighbour stays mounted");
            let (imm_picker, imm_neighbour) =
                immediate_row_boxes(&compiled, &SelectState { value: &value }, skin);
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
            with: { "deck": "a" }, size: (w: Fill, h: Fill)))"#,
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
