use std::{cell::RefCell, collections::BTreeSet};

use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    draw::Rect,
    error::UiDocError,
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{Clock, Ctx, ReadValue, Reads, tree},
    source::UiConfig,
    view,
};

struct Flags {
    off: bool,
    seen: RefCell<BTreeSet<String>>,
}

impl Reads for Flags {
    fn get(&self, key: &str) -> Option<ReadValue<'_>> {
        self.seen.borrow_mut().insert(key.to_owned());
        match key {
            "test.off" => Some(ReadValue::Bool(self.off)),
            "test.wave" => Some(ReadValue::Text("wave")),
            _ => None,
        }
    }
}

fn document(target: &str) -> Result<CompiledUi, UiDocError> {
    let mut resolver = builtin::resolver();
    resolver.insert("stage.klayout.ron", r#"(schema: "kithara.layout", version: 1, id: "stage",
        root: Split(axis: Vertical, measure: Height, size: (w: Fill, h: Fill), children: [
            (node: Module(instance: "bar", source: "bar.kmodule.ron", size: (w: Fill, h: Fixed(40.0)))),
            (from: 100.0, node: Optional(id: "overview-block", hidden: Model(id: "test.off"),
                node: Module(instance: "overview", source: "overview.kmodule.ron"))),
        ]))"#);
    resolver.insert("bar.kmodule.ron", &format!(r#"(schema: "kithara.module", version: 1, id: "bar", chrome: Plain,
        root: Row(gap: 0.0, pad: 0.0, children: [
            Optional(id: "stand-in", hidden: Model(id: "ui.module.placed", with: {{ "instance": "{target}" }}),
                child: Text(id: "wave", read: Model(id: "test.wave"))),
        ]))"#));
    resolver.insert(
        "overview.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "overview", chrome: Plain,
        root: Text(id: "view", size: (w: Fill, h: Fill), label: "overview"))"#,
    );
    let mut endpoints = MapEndpoints::default();
    endpoints.insert(
        EndpointCategory::Model,
        "test.off",
        EndpointDesc::new(ValueKind::Bool),
    );
    endpoints.insert(
        EndpointCategory::Model,
        "test.wave",
        EndpointDesc::new(ValueKind::Text),
    );
    compile(
        "stage.klayout.ron",
        &resolver,
        &endpoints,
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
}

#[kithara::test]
fn stand_in_reads_placement_at_the_exact_boundary_and_returns_when_user_hides_target() {
    let ui = document("overview").unwrap();
    for (height, off, expected) in [
        (99.0, false, false),
        (100.0, false, true),
        (101.0, false, true),
        (101.0, true, false),
        (99.0, true, false),
    ] {
        let reads = Flags {
            off,
            seen: RefCell::default(),
        };
        let viewport = Rect {
            x: 0.0,
            y: 0.0,
            w: 400.0,
            h: height,
        };
        let ctx = Ctx::new(
            &ui,
            &reads,
            &view::EMPTY,
            builtin::skin_doc(),
            Clock::default(),
        )
        .with_viewport(Some(viewport));
        let placed = ctx.modules_at(viewport);
        assert_eq!(placed.iter().any(|(name, _)| *name == "overview"), expected);
        assert_eq!(
            ctx.get("ui.module.placed@instance=overview"),
            Some(ReadValue::Bool(expected))
        );
        drop(tree::render_frame(&ui.root, ctx, builtin::skin()));
        assert_eq!(
            reads.seen.borrow().contains("test.wave"),
            !expected,
            "height={height}, off={off}: stand-in must leave layout, paint and reads together"
        );
    }
}

#[kithara::test]
fn a_stand_in_naming_an_unknown_module_is_rejected() {
    let error = document("missing").unwrap_err();
    assert!(matches!(
        error,
        UiDocError::InvalidId { id, reason, .. }
            if id == "missing" && reason.contains("unknown module")
    ));
}
