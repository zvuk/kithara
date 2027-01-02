use std::cell::Cell;

use kithara_platform::time::Duration;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    registry::{
        EndpointCategory::{Command, Model},
        EndpointDesc, MapEndpoints,
        ValueKind::{Bool, Text, Trigger},
    },
    render::{
        ReadValue, Reads, Skin, UiEvent,
        presentation::{InputPolicy, LayerKey, Role, Timing, Track, Transition},
    },
    source::MemResolver,
};

pub(super) struct Pages {
    pub(super) hidden: Cell<bool>,
    pub(super) actions: usize,
    pub(super) last: Option<String>,
    pub(super) selected: Cell<usize>,
    pub(super) rule: Transition,
}

impl Reads for Pages {
    fn get(&self, name: &str) -> Option<ReadValue<'_>> {
        (name == "fixture.hidden").then(|| ReadValue::Bool(self.hidden.get()))
    }
}

impl App for Pages {
    fn document(&self) -> &str {
        ["first.ron", "second.ron", "bad.ron"][self.selected.get()]
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        builtin::skin()
    }

    fn transition(&self) -> Option<&Transition> {
        (self.selected.get() != 0).then_some(&self.rule)
    }

    fn update(&mut self, event: UiEvent) {
        if let UiEvent::Write { key, .. } = event {
            self.last = Some(key);
        }
        self.actions += 1;
    }
}

pub(super) fn documents(buttons: bool) -> (MemResolver, MapEndpoints) {
    let mut map = MapEndpoints::default();
    for (kind, key, value) in [
        (Model, "fixture.hidden", Bool),
        (Model, "fixture.query", Text),
        (Command, "fixture.query", Text),
        (Command, "fixture.fire", Trigger),
        (Command, "fixture.next", Trigger),
    ] {
        map.insert(kind, key, EndpointDesc::new(value));
    }
    let mut resolver = MemResolver::default();
    for (name, x) in [("first", 0), ("second", 40), ("bad", 10)] {
        resolver.insert(&format!("{name}.ron"),&format!(r#"(schema:"kithara.layout",version:1,id:"{name}",root:Module(instance:"demo",source:"{name}.module.ron",size:(w:Fill,h:Fill)))"#));
        let extra = match name {
            "bad" => {
                r#",Object(id:"copy",layer:Some("art"),child:Text(id:"copy-label",label:"COPY"))"#
            }
            "first" if buttons => {
                r#",Object(id:"other",layer:Some("next"),transform:(position:(80.0,0.0)),
                child:Button(id:"next",label:"Next",write:Command(id:"fixture.next"),size:(w:Fixed(32.0),h:Fixed(48.0))))"#
            }
            _ => "",
        };
        let card = if buttons && name != "bad" {
            format!(
                r#"Optional(id:"panel",hidden:Model(id:"fixture.hidden"),child:Object(id:"card",layer:Some("art"),transform:(position:({x}.0,0.0)),
                child:Stage(id:"ink",size:Some((w:Fixed(64.0),h:Fixed(48.0))),children:[
                Button(id:"fire",label:"Go",write:Command(id:"fixture.fire"),size:(w:Fixed(64.0),h:Fixed(48.0))),
                Text(id:"label",label:"Top",size:(w:Fixed(64.0),h:Fixed(48.0)))])))"#
            )
        } else {
            format!(
                r#"Object(id:"card",layer:Some("art"),layer_opacity:Some(0.5),layer_clip:Some((x:0.0,y:0.0,w:110.0,h:64.0)),
                transform:(position:({x}.0,0.0)),child:Text(id:"title",style:Body,label:"MMMMMM",size:(w:Fixed(64.0),h:Fixed(48.0))))"#
            )
        };
        let module = format!(
            r#"(schema:"kithara.module",version:1,id:"cards",chrome:Plain,
            root:Stage(id:"deck",size:Some((w:Fill,h:Fill)),children:[{card}{extra}]))"#
        );
        resolver.insert(&format!("{name}.module.ron"), &module);
    }
    (resolver, map)
}

pub(super) fn pages() -> Pages {
    let duration = Duration::from_millis(400);
    let timing = Timing::builder().duration(duration).build();
    let track = Track::builder()
        .key(LayerKey::try_new("art").expect("valid card key"))
        .input(InputPolicy::Destination)
        .role(Role::Shared)
        .timing(timing)
        .build();
    Pages {
        hidden: Cell::new(false),
        actions: 0,
        last: None,
        selected: Cell::new(0),
        rule: Transition::builder()
            .scope("demo/deck".to_owned())
            .revision(1)
            .tracks(vec![track])
            .build(),
    }
}

pub(super) fn mount<'a>(resolver: &'a MemResolver, endpoints: &'a MapEndpoints) -> Ui<'a, Pages> {
    let config = Config::builder()
        .resolver(resolver)
        .endpoints(endpoints)
        .text(builtin::text_doc())
        .build();
    let mut ui = Ui::new(pages(), config, (128, 64), 1.0).expect("mount card stage");
    ui.render().expect("render initial card stage");
    ui.complete_frame();
    ui
}
