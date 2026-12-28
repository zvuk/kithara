use std::cell::Cell;

use kithara_platform::time::Duration;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    draw::{Pt, Rect},
    ids::SourceUri,
    interact::{Input, Modifiers, PointerPhase, mouse},
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{ReadValue, Reads, Skin, UiEvent, WriteValue, custom::CustomKinds},
    shaping::FontPolicy,
    skin::load_skin,
    source::{Limits, MemResolver},
};

pub(super) struct Panel {
    skins: [Skin; 2],
    light: Cell<bool>,
    pub(super) open: Cell<bool>,
    pub(super) events: Vec<UiEvent>,
}

impl Reads for Panel {
    fn get(&self, key: &str) -> Option<ReadValue<'_>> {
        (key == "fixture.open").then(|| ReadValue::Bool(self.open.get()))
    }
}

impl App for Panel {
    fn document(&self) -> &str {
        "panel.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        &self.skins[usize::from(self.light.get())]
    }

    fn update(&mut self, event: UiEvent) {
        self.events.push(event);
    }
}

pub(super) fn frame(ui: &mut Ui<'_, Panel>) {
    ui.frame(Duration::ZERO);
    ui.render().expect("layout");
    ui.complete_frame();
}

pub(super) fn mount(kinds: &CustomKinds, module: &str, run: impl FnOnce(&mut Ui<'_, Panel>)) {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "panel.klayout.ron",
        r#"(schema:"kithara.layout",version:1,id:"panel",resize_edges:false,
        root:Module(instance:"demo",source:"panel.kmodule.ron",size:(w:Fill,h:Fill)))"#,
    );
    resolver.insert("panel.kmodule.ron", module);
    let mut endpoints = MapEndpoints::default();
    endpoints.insert(
        EndpointCategory::Command,
        "gallery.module.collapse",
        EndpointDesc::new(ValueKind::Trigger).with_scope("module"),
    );
    endpoints.insert(
        EndpointCategory::Model,
        "fixture.open",
        EndpointDesc::new(ValueKind::Bool),
    );
    endpoints.insert(
        EndpointCategory::Command,
        "fixture.close",
        EndpointDesc::new(ValueKind::Trigger),
    );
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .kinds(kinds)
        .text(builtin::text_doc())
        .build();
    let skins = ["kithara-dark.kskin.ron", "kithara-light.kskin.ron"].map(|path| {
        let source = builtin::resolver();
        let doc = load_skin(&source, path, &Limits::default()).expect("document");
        Skin::resolve_with_font_policy(
            doc,
            builtin::text_doc(),
            &SourceUri(path.into()),
            &source,
            FontPolicy::Embedded,
        )
        .expect("skin")
    });
    let mut ui = Ui::new(
        Panel {
            skins,
            light: Cell::new(false),
            open: Cell::new(false),
            events: Vec::new(),
        },
        config,
        (640, 960),
        1.0,
    )
    .expect("panel");
    frame(&mut ui);
    run(&mut ui);
}

pub(super) fn send(ui: &mut Ui<'_, Panel>, rect: Rect, phase: PointerPhase, x: f32, y: f32) {
    ui.input(Input::Pointer(mouse(
        phase,
        Some(Pt {
            x: rect.x + x,
            y: rect.y + y,
        }),
    )));
}

pub(super) fn switch(ui: &mut Ui<'_, Panel>) {
    ui.app().light.set(!ui.app().light.get());
    ui.input(Input::ModifiersChanged(Modifiers::default()));
    frame(ui);
}

pub(super) fn write(key: &str, x: f32, y: f32) -> UiEvent {
    UiEvent::Write {
        key: key.into(),
        value: WriteValue::Point(Pt { x, y }),
    }
}
