use std::cell::Cell;

#[cfg(feature = "masonry")]
use kithara_ui::{
    app::{App, Config, Ui},
    render::Skin,
};
use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    error::UiDocError,
    registry::{
        EndpointCategory::{Command, Model, Parameter, Telemetry},
        EndpointDesc, MapEndpoints,
        ValueKind::{Bool, Scalar, Trigger},
    },
    render::{ReadValue, Reads, ScrollSnap, UiEvent, WriteValue},
    source::{MemResolver, UiConfig},
    view,
};

pub(crate) struct Fixture {
    pub(crate) endpoints: MapEndpoints,
    pub(crate) resolver: MemResolver,
}

pub(crate) const FADER: &str = r#"Fader(id:"level",size:Some((w:Fill,h:Fill)),read:Model(id:"level"),write:Parameter(id:"level"))"#;

impl Fixture {
    pub(crate) fn new(root: &str, declaration: &str) -> Self {
        let mut endpoints = MapEndpoints::default();
        for (category, id, kind) in [
            (Command, "fire", Trigger),
            (Command, "twice", Trigger),
            (Model, "active", Bool),
            (Model, "off", Bool),
            (Model, "level", Scalar),
            (Telemetry, "deck.playback.position_normalized", Scalar),
            (Telemetry, "deck.playback.position_ms", Scalar),
            (Parameter, "level", Scalar),
            (Parameter, "gain", Scalar),
        ] {
            endpoints.insert(category, id, EndpointDesc::new(kind));
        }
        let mut resolver = MemResolver::default();
        resolver.insert("layout.ron",r#"(schema:"kithara.layout",version:1,id:"panel",resize_edges:false,root:Module(instance:"demo",source:"module.ron",size:(w:Fill,h:Fill)))"#);
        resolver.insert("module.ron",&format!(r#"(schema:"kithara.module",version:1,id:"panel",chrome:Plain,root:{root},interactions:{{{declaration}}})"#));
        resolver.insert("empty.ron", r#"(schema:"kithara.layout",version:1,id:"empty",resize_edges:false,root:Module(instance:"other",source:"empty-module.ron",size:(w:Fill,h:Fill)))"#);
        resolver.insert("empty-module.ron",r#"(schema:"kithara.module",version:1,id:"blank",chrome:Plain,root:Spacer(id:"blank",size:Some((w:Fill,h:Fill))))"#);
        Self {
            endpoints,
            resolver,
        }
    }

    pub(crate) fn compile(&self) -> Result<CompiledUi, UiDocError> {
        let (skin, text) = (builtin::skin_doc(), builtin::text_doc());
        let (r, e) = (&self.resolver, &self.endpoints);
        let config = UiConfig::default();
        compile("layout.ron", r, e, skin, text, &config, &view::EMPTY)
    }

    pub(crate) fn curve(angular: bool, radius: f32) -> Self {
        Self::posed(angular, radius, "{fader}")
    }

    pub(crate) fn posed(angular: bool, radius: f32, root: &str) -> Self {
        let curve = format!(
            r#""level":Curved(center:(60.,60.),radius:{radius:?},start_turns:0.,sweep_turns:0.5,clockwise:true,angular:{angular},top:10.,height:100.,range:(0.,10.),detent:(value:5.,low:4.,high:6.),region:AnnularSector(center:(60.,60.),inner:12.,outer:59.,start:0.,end:360.))"#
        );
        Self::new(&root.replace("{fader}", FADER), &curve)
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn mount(&self, scale: u32) -> Ui<'_, Panel> {
        self.mount_panel(scale, Panel::default())
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn mount_panel(&self, scale: u32, panel: Panel) -> Ui<'_, Panel> {
        let config = Config::builder()
            .endpoints(&self.endpoints)
            .resolver(&self.resolver)
            .text(builtin::text_doc())
            .build();
        let size = (120 * scale, 120 * scale);
        Ui::new(panel, config, size, f64::from(scale))
            .unwrap_or_else(|e| panic!("mount input fixture: {e:?}"))
    }

    pub(crate) fn pad(art: bool, policy: &str) -> Self {
        let labels = r#"label:"Pad",read:Model(id:"active"),disabled:Model(id:"off"),art:(normal:Icon(Play),pressed:Icon(Plus),active:Icon(Pause),disabled:Icon(Lock)),"#;
        let image = if art { labels } else { "" };
        let twice = r#"double:Command(id:"twice"),"#;
        let has_double = policy.contains("double_ms");
        let double = if has_double { twice } else { "" };
        let pad = format!(
            r#"Pressable(id:"pad",press:Command(id:"fire"),{image}{double}child:Spacer(id:"face",size:Some((w:Fill,h:Fill))))"#
        );
        Self::new(&pad, &format!(r#""pad":Press(tolerance:8.,{policy})"#))
    }
}

#[derive(Default)]
pub(crate) struct Panel {
    #[cfg(feature = "masonry")]
    pub(crate) skin: Option<Skin>,
    #[cfg(feature = "masonry")]
    pub(crate) removed: Cell<bool>,
    #[cfg(feature = "masonry")]
    pub(crate) disable_on_down: bool,
    pub(crate) rebound: Cell<bool>,
    pub(crate) replacement: Option<ScrollSnap>,
    pub(crate) snap: Option<ScrollSnap>,
    pub(crate) active: Cell<bool>,
    pub(crate) off: Cell<bool>,
    pub(crate) playback_ms: Cell<f64>,
    pub(crate) position_read: Cell<Option<f64>>,
    pub(crate) time_read: Cell<Option<f64>>,
    pub(crate) missing: Cell<bool>,
    pub(crate) level: Cell<f64>,
    pub(crate) events: Vec<UiEvent>,
}

impl Reads for Panel {
    fn get(&self, key: &str) -> Option<ReadValue<'_>> {
        let ms = self.playback_ms.get();
        let read = |cell: &Cell<_>, v| {
            cell.set(Some(v));
            Some(ReadValue::Scalar(v))
        };
        match key {
            "deck.playback.position_normalized" => read(&self.position_read, ms / 100_000.),
            "deck.playback.position_ms" => read(&self.time_read, ms),
            "level" if !self.missing.get() => Some(ReadValue::Scalar(self.level.get())),
            "active" => Some(ReadValue::Bool(self.active.get())),
            "off" => Some(ReadValue::Bool(self.off.get())),
            _ => None,
        }
    }

    fn scroll(&self, _: &str) -> Option<&ScrollSnap> {
        [&self.snap, &self.replacement][usize::from(self.rebound.get())].as_ref()
    }
}

impl Panel {
    pub(crate) fn receive(&mut self, event: UiEvent) {
        if let UiEvent::Write {
            value: WriteValue::Scalar(value),
            ..
        } = &event
        {
            self.level.set(*value);
        }
        self.events.push(event);
    }
}

#[cfg(feature = "masonry")]
impl App for Panel {
    fn document(&self) -> &str {
        ["layout.ron", "empty.ron"][usize::from(self.removed.get())]
    }

    fn reads<R>(&self, f: impl FnOnce(&dyn Reads) -> R) -> R {
        f(self)
    }

    fn skin(&self) -> &Skin {
        self.skin.as_ref().unwrap_or_else(|| builtin::skin())
    }

    fn update(&mut self, event: UiEvent) {
        if self.disable_on_down
            && matches!(&event, UiEvent::Press{event,..} if event.kind == kithara_ui::interact::PressKind::Down)
        {
            self.off.set(true);
        }
        self.receive(event);
    }
}
