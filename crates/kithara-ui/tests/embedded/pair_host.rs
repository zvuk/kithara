use std::cell::Cell;

use kithara_platform::time::Duration;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    draw::{Pt, Rect},
    interact::{Input, Modifiers, PointerPhase, mouse},
    registry::{
        EndpointCategory::{Command, Model},
        EndpointDesc, MapEndpoints, ValueKind,
    },
    render::{
        ReadValue, Reads, Skin, UiEvent, WriteValue,
        custom::{CustomKinds, Half, Size2, Surface, TwoAxis},
    },
    source::MemResolver,
};

#[path = "../parity/pair_skins.rs"]
mod pair_skins;

pub(super) const MODULE: &str = r#"(schema:"kithara.module",version:1,id:"panel",chrome:Plain,
root:Row(pad:0.0,gap:0.0,children:[
Custom(id:"pair",kind:"two-axis",size:(w:Fixed(140.0),h:Fixed(100.0))),
Custom(id:"rect",kind:"two-axis-rect",size:(w:Fixed(140.0),h:Fixed(100.0)))]))"#;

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
    for (category, key, kind) in [
        (Model, "fixture.open", ValueKind::Bool),
        (Command, "fixture.close", ValueKind::Trigger),
    ] {
        endpoints.insert(category, key, EndpointDesc::new(kind));
    }
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .kinds(kinds)
        .text(builtin::text_doc())
        .build();
    let panel = Panel {
        skins: pair_skins::skins(),
        light: Cell::new(false),
        open: Cell::new(false),
        events: Vec::new(),
    };
    let mut ui = Ui::new(panel, config, (640, 960), 1.0).expect("panel");
    frame(&mut ui);
    run(&mut ui);
}

pub(super) fn area() -> Surface {
    Surface::rectangle(Size2::new(140.0, 100.0), [5.0; 4], Size2::new(10.0, 10.0)).expect("area")
}

pub(super) fn arc() -> TwoAxis {
    let band = area()
        .semicircle(Half::Upper, Pt { x: 70.0, y: 70.0 }, 20.0, 60.0, Some(10.0))
        .expect("band");
    TwoAxis::new(7, ["Angle", "Radius"], [0.5; 2], 0.25, band).expect("arc")
}

pub(super) fn point(rect: Rect, x: f32, y: f32) -> Pt {
    Pt {
        x: rect.x + x,
        y: rect.y + y,
    }
}

pub(super) fn send(ui: &mut Ui<'_, Panel>, rect: Rect, phase: PointerPhase, x: f32, y: f32) {
    ui.input(Input::Pointer(mouse(phase, Some(point(rect, x, y)))));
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
