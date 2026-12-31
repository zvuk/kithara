use std::{cell::Cell, collections::BTreeMap, sync::LazyLock};

use kithara_ui::{
    app::Config,
    builtin,
    compile::{CompiledUi, compile},
    draw::{DrawListBuilder, Rect, Rgba},
    ids::EndpointId,
    module::IconName,
    registry::{EndpointCategory, EndpointDesc, EndpointRegistry, ValueKind},
    render::{
        CustomSkin, PortalMapView, PortalTarget, ReadValue, Reads, ScalarRange, StereoLevels,
        TableCell, TableRow, TreeRow, UiEvent, WaveBands, WaveBucket, WaveformView, WindowCommand,
        custom::{CustomKinds, CustomWidget, Size2, SizeLimits, TextMeasurer},
    },
    source::{MemResolver, UiConfig},
    view,
};
use num_traits::cast::AsPrimitive;

use crate::scenarios::consts;

/// The readings every census control binds to, all moved by one call so a
/// data-change frame is a frame the reading really did move under.
pub(crate) struct CensusReads {
    flag: Cell<bool>,
    level: Cell<f32>,
    position: Cell<f64>,
    scalar: Cell<f64>,
    text: Cell<&'static str>,
}

impl Default for CensusReads {
    fn default() -> Self {
        Self {
            flag: Cell::new(true),
            level: Cell::new(0.4),
            position: Cell::new(0.15),
            scalar: Cell::new(0.25),
            text: Cell::new("All Tracks"),
        }
    }
}

impl CensusReads {
    pub(crate) fn bump(&self) {
        let scalar = self.scalar.get();
        self.scalar
            .set(if scalar > 0.9 { 0.1 } else { scalar + 0.05 });
        let level = self.level.get();
        self.level.set(if level > 0.9 { 0.1 } else { level + 0.05 });
        let position = self.position.get();
        self.position.set(if position > 0.85 {
            0.15
        } else {
            position + 0.0002
        });
        self.flag.set(!self.flag.get());
        self.text.set(if self.flag.get() {
            "All Tracks"
        } else {
            "Folder"
        });
    }
}

impl Reads for CensusReads {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        static PORTALS: [PortalTarget; 2] = [
            PortalTarget {
                bpm: 93.0,
                is_selected: true,
            },
            PortalTarget {
                bpm: 165.33,
                is_selected: false,
            },
        ];

        static WAVE: LazyLock<Vec<WaveBucket>> = LazyLock::new(|| {
            (0..4_000_u32)
                .map(|i| {
                    let idx = AsPrimitive::<f32>::as_(i);
                    let beat_pos = AsPrimitive::<f32>::as_(i % 16);
                    let in_bar = (i / 16) % 4;
                    let kick = (-beat_pos * 0.45).exp() * 0.92;
                    let bass = (1.0 - (-beat_pos * 0.3).exp()) * 0.36;
                    let pad = (idx * 0.017).sin().mul_add(0.08, 0.38);
                    let snare = if in_bar == 1 || in_bar == 3 {
                        (-beat_pos * 0.6).exp() * 0.86
                    } else {
                        0.0
                    };
                    let hat_pos = AsPrimitive::<f32>::as_((i + 8) % 16);
                    let hat = (-hat_pos * 0.9).exp() * 0.78;
                    let left = [
                        kick.max(bass),
                        pad.max(kick * 0.3),
                        snare.max(pad * 0.8),
                        hat.max(snare * 0.4).max(pad * 0.3),
                    ]
                    .map(|value| AsPrimitive::<u8>::as_((value.clamp(0.0, 1.0) * 255.0).round()));
                    let right = [
                        left[0],
                        AsPrimitive::<u8>::as_((f32::from(left[1]) * 0.92).round()),
                        AsPrimitive::<u8>::as_((f32::from(left[2]) * 0.95).round()),
                        left[3],
                    ];
                    WaveBucket { left, right }
                })
                .collect()
        });

        static BEATS: LazyLock<Vec<f32>> = LazyLock::new(|| {
            (1..256_u32)
                .map(|i| AsPrimitive::<f32>::as_(i) / 256.0)
                .collect()
        });

        static DOWNBEATS: LazyLock<Vec<f32>> = LazyLock::new(|| {
            (1..64_u32)
                .map(|i| AsPrimitive::<f32>::as_(i) / 64.0)
                .collect()
        });

        static CUES: [f32; 4] = [0.2, 0.4, 0.6, 0.8];

        static TREE_ROWS: [TreeRow<'static>; 8] = [TreeRow {
            label: "Folder",
            count: Some(8),
            expanded: Some(true),
            page: false,
            icon: IconName::Folder,
            muted: false,
            selected: false,
            depth: 0,
        }; 8];

        static TABLE_ROWS: LazyLock<Vec<TableRow<'static>>> = LazyLock::new(|| {
            vec![TableRow::new(vec![TableCell::text("title", "Midnight Circuit")], false); 8]
        });

        let id = endpoint.split_once('@').map_or(endpoint, |(id, _scope)| id);
        match id {
            "deck.playback.tempo" | "deck.track.title" | "library.breadcrumb" | "library.query" => {
                Some(ReadValue::Text(self.text.get()))
            }
            "deck.playback.playing"
            | "deck.playback.looping"
            | "deck.playback.synced"
            | "ui.menu.open" => Some(ReadValue::Bool(self.flag.get())),
            "deck.playback.reverse" => Some(ReadValue::Bool(!self.flag.get())),
            "deck.playback.position_normalized" => Some(ReadValue::Scalar(self.position.get())),
            "library.scope" => Some(ReadValue::Scalar(if self.flag.get() { 1.0 } else { 0.0 })),
            "deck.view.zoom" | "player.output.volume" | "vis.preset" => {
                Some(ReadValue::Scalar(self.scalar.get()))
            }
            "library.tree" => Some(ReadValue::Tree(&TREE_ROWS)),
            "library.visible_tracks" => Some(ReadValue::Table(&TABLE_ROWS[..])),
            "deck.playback.waveform" | "demo.wave" => Some(ReadValue::Waveform(WaveformView {
                bands: WaveBands::Four,
                beats: &BEATS,
                buckets: &WAVE,
                revision: 1,
                cues: &CUES,
                downbeats: &DOWNBEATS,
                unready: &[],
                bpm: Some(128.0),
                r#loop: Some([0.25, 0.35]),
            })),
            "player.output.levels" => Some(ReadValue::Stereo(StereoLevels {
                l: self.level.get(),
                r: 1.0 - self.level.get(),
                volume: self.level.get(),
            })),
            "pivot.map" => Some(ReadValue::PortalMap(PortalMapView {
                master: 88.0 + self.level.get() * 88.0,
                min: 88.0,
                max: 176.0,
                targets: &PORTALS,
            })),
            "pivot.range" => Some(ReadValue::Range(ScalarRange {
                min: self.level.get() * 0.4,
                max: 0.6 + self.level.get() * 0.4,
            })),
            _ => None,
        }
    }
}

#[derive(Default)]
struct CensusRegistry {
    endpoints: BTreeMap<(EndpointCategory, EndpointId), EndpointDesc>,
}

impl CensusRegistry {
    fn insert(&mut self, category: EndpointCategory, id: &str, description: EndpointDesc) {
        self.endpoints
            .insert((category, EndpointId(id.to_owned())), description);
    }
}

impl EndpointRegistry for CensusRegistry {
    fn endpoint(&self, category: EndpointCategory, id: &EndpointId) -> Option<&EndpointDesc> {
        self.endpoints.get(&(category, id.clone()))
    }
}

fn census_registry() -> CensusRegistry {
    let mut registry = CensusRegistry::default();
    for id in [
        "deck.transport.jump_back",
        "deck.transport.jump_forward",
        "deck.transport.set_cue",
        "deck.transport.toggle_loop",
        "deck.transport.toggle_play",
        "deck.transport.toggle_reverse",
        "deck.transport.toggle_sync",
        "deck.view.zoom_in",
        "deck.view.zoom_out",
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger).with_scope("deck"),
        );
    }
    registry.insert(
        EndpointCategory::Command,
        "deck.transport.seek_normalized",
        EndpointDesc::new(ValueKind::Scalar).with_scope("deck"),
    );
    for id in [
        "deck.playback.looping",
        "deck.playback.playing",
        "deck.playback.reverse",
        "deck.playback.synced",
    ] {
        registry.insert(
            EndpointCategory::Telemetry,
            id,
            EndpointDesc::new(ValueKind::Bool).with_scope("deck"),
        );
    }
    for id in ["deck.playback.tempo", "deck.track.title"] {
        registry.insert(
            EndpointCategory::Telemetry,
            id,
            EndpointDesc::new(ValueKind::Text).with_scope("deck"),
        );
    }
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.playback.position_normalized",
        EndpointDesc::new(ValueKind::Scalar).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.playback.waveform",
        EndpointDesc::new(ValueKind::Waveform).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Telemetry,
        "player.output.levels",
        EndpointDesc::new(ValueKind::Stereo),
    );
    registry.insert(
        EndpointCategory::Parameter,
        "player.output.volume",
        EndpointDesc::new(ValueKind::Scalar),
    );
    models(&mut registry);
    registry
}

fn models(registry: &mut CensusRegistry) {
    for (id, kind) in [
        ("deck.view.zoom", ValueKind::Scalar),
        ("library.breadcrumb", ValueKind::Text),
        ("library.query", ValueKind::Text),
        ("library.scope", ValueKind::Scalar),
        ("library.tree", ValueKind::Tree),
        ("library.visible_tracks", ValueKind::Table),
        ("demo.wave", ValueKind::Waveform),
        ("pivot.map", ValueKind::PortalMap),
        ("ui.menu.open", ValueKind::Bool),
        ("vis.preset", ValueKind::Scalar),
    ] {
        registry.insert(EndpointCategory::Model, id, EndpointDesc::new(kind));
    }
    registry.insert(
        EndpointCategory::Model,
        "pivot.range",
        EndpointDesc::new(ValueKind::Range),
    );
    registry.insert(
        EndpointCategory::Parameter,
        "pivot.range",
        EndpointDesc::new(ValueKind::Range),
    );
    registry.insert(
        EndpointCategory::Command,
        "library.select_scope",
        EndpointDesc::new(ValueKind::Index),
    );
    registry.insert(
        EndpointCategory::Command,
        "ui.menu.toggle",
        EndpointDesc::new(ValueKind::Trigger),
    );
}

/// Everything a host is handed that is not the host: the documents, the
/// endpoints they can bind to, and nothing that differs between the two.
pub(crate) struct Fixture {
    registry: CensusRegistry,
    kinds: CustomKinds,
    resolver: MemResolver,
}

struct CensusExtension;

impl CustomWidget for CensusExtension {
    type Action = ();

    fn measure(&mut self, _text: &mut TextMeasurer<'_>, _limits: SizeLimits) -> Size2 {
        Size2::new(40.0, 40.0)
    }

    fn paint(
        &mut self,
        list: &mut DrawListBuilder,
        _text: &mut TextMeasurer<'_>,
        bounds: Rect,
        _skin: &CustomSkin,
    ) {
        list.fill_rect(
            bounds,
            Rgba {
                a: 1.0,
                b: 1.0,
                g: 1.0,
                r: 1.0,
            },
        );
    }
}

pub(crate) fn census_kinds() -> CustomKinds {
    /// The kind named by the `Custom` scenario. This measures mounting a
    /// registered widget instead of falling back to an empty box when the name
    /// is missing from the registry.
    const KIND: &str = "census-extension";

    CustomKinds::default().with(
        KIND,
        || CensusExtension,
        |()| UiEvent::Window(WindowCommand::Minimize),
    )
}

impl Fixture {
    const MODULE: &str = "fixture.kmodule.ron";

    /// The one source the census table names beside a control. Only the shader
    /// row asks for it.
    const SOURCES: &[(&str, &str)] = &[(
        "census.wgsl",
        r"
@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    return vec4<f32>(kithara.level.x, position.x / kithara.viewport.x, 0.0, 1.0);
}
",
    )];

    pub(crate) fn new(control: &str) -> Self {
        const LAYOUT_RON: &str = r#"(schema: "kithara.layout", version: 1, id: "fixture",
    root: Module(instance: "demo", source: "fixture.kmodule.ron", size: (w: Fill, h: Fill)))"#;

        let mut resolver = MemResolver::default();
        resolver.insert(consts::LAYOUT, LAYOUT_RON);
        resolver.insert(
            Self::MODULE,
            &format!(
                r#"(schema: "kithara.module", version: 1, id: "census", chrome: Plain,
                    root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [{control}]))"#
            ),
        );
        for (name, body) in Self::SOURCES {
            resolver.insert(name, body);
        }
        Self {
            resolver,
            kinds: census_kinds(),
            registry: census_registry(),
        }
    }

    pub(crate) fn compiled(&self) -> CompiledUi {
        compile(
            consts::LAYOUT,
            &self.resolver,
            &self.registry,
            builtin::skin_doc(),
            builtin::text_doc(),
            &UiConfig::builder().custom_kinds(self.kinds.names()).build(),
            &view::EMPTY,
        )
        .unwrap_or_else(|error| panic!("the frame-perf fixture must compile: {error}"))
    }

    pub(crate) fn config(&self) -> Config<'_> {
        Config::builder()
            .endpoints(&self.registry)
            .resolver(&self.resolver)
            .text(builtin::text_doc())
            .kinds(&self.kinds)
            .build()
    }
}
