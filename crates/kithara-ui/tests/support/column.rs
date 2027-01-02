use std::cell::Cell;

use kithara_platform::time::Duration;

use super::ui::{
    app::{App, Config, Ui},
    builtin,
    interact::ScrollAxis,
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{ReadValue, Reads, ScrollSnap, Skin, SnapMode, UiEvent, custom::CustomKinds},
    source::MemResolver,
};

pub(crate) struct Board {
    skin: &'static Skin,
    pub(crate) document: Cell<&'static str>,
    pub(crate) replace: Cell<Option<ScrollSnap>>,
    snap: ScrollSnap,
    pub(crate) events: Vec<UiEvent>,
}

impl Reads for Board {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "fixture.dial" => Some(ReadValue::Scalar(0.5)),
            "fixture.flag" => Some(ReadValue::Bool(false)),
            _ => None,
        }
    }

    fn scroll(&self, _: &str) -> Option<&ScrollSnap> {
        Some(&self.snap)
    }
}

impl App for Board {
    fn document(&self) -> &'static str {
        self.document.get()
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        self.skin
    }

    fn tick(&mut self) {
        if let Some(snap) = self.replace.take() {
            self.snap = snap;
        }
    }

    fn update(&mut self, event: UiEvent) {
        self.events.push(event);
    }
}

pub(crate) fn column() -> ScrollSnap {
    ScrollSnap::builder()
        .axis(ScrollAxis::Vertical)
        .snap(SnapMode::Item {
            extent: 40.0,
            band: 0.5,
        })
        .keys(vec![0, 1, 2, 3, 4, 5])
        .max_coast(Duration::from_millis(240))
        .build()
}

pub(crate) fn mount(
    skin: &'static Skin,
    root: &str,
    snap: ScrollSnap,
    probe: impl FnOnce(&mut Ui<'_, Board>),
) {
    mount_with(skin, root, snap, &CustomKinds::default(), probe);
}

pub(super) fn mount_with(
    skin: &'static Skin,
    root: &str,
    snap: ScrollSnap,
    kinds: &CustomKinds,
    probe: impl FnOnce(&mut Ui<'_, Board>),
) {
    let mut registry = MapEndpoints::default();
    for category in [EndpointCategory::Model, EndpointCategory::Parameter] {
        registry.insert(
            category,
            "fixture.dial",
            EndpointDesc::new(ValueKind::Scalar),
        );
    }
    registry.insert(
        EndpointCategory::Model,
        "fixture.flag",
        EndpointDesc::new(ValueKind::Bool),
    );
    registry.insert(
        EndpointCategory::Command,
        "fixture.fire",
        EndpointDesc::new(ValueKind::Trigger),
    );
    let mut resolver = MemResolver::default();
    for document in ["page.klayout.ron", "next.klayout.ron"] {
        resolver.insert(
            document,
            r#"(schema: "kithara.layout", version: 1, id: "page", resize_edges: false,
        root: Module(instance: "demo", source: "page.kmodule.ron", size: (w: Fill, h: Fill)))"#,
        );
    }
    resolver.insert(
        "page.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1,
        id: "page", chrome: Plain, root: {root})"#
        ),
    );
    let mut ui = Ui::new(
        Board {
            skin,
            snap,
            document: Cell::new("page.klayout.ron"),
            events: Vec::new(),
            replace: Cell::default(),
        },
        Config::builder()
            .endpoints(&registry)
            .resolver(&resolver)
            .kinds(kinds)
            .text(builtin::text_doc())
            .build(),
        (240, 160),
        1.0,
    )
    .unwrap_or_else(|error| panic!("mount failed: {error}"));
    ui.frame(Duration::ZERO);
    ui.render().expect("initial column");
    ui.complete_frame();
    probe(&mut ui);
}
