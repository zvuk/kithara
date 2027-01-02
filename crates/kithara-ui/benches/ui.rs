use std::{collections::BTreeMap, sync::LazyLock};

use criterion::{BenchmarkId, Criterion};
use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    geom::Rect,
    ids::{DocId, EndpointId, NodeId, SourceUri},
    module::{
        BindingRef, ButtonStyle, ControlNode, FaderStyle, KnobOrigin, KnobStyle, ModuleDoc,
        ScalarFormat, TableColumn, TableColumnStyle, TextAlign, VuStereoStyle, WaveStyle,
        parse_module,
    },
    param::Param,
    registry::{EndpointCategory, EndpointDesc, EndpointRegistry, ValueKind},
    render::{
        Clock, ControlAction, Ctx, Published, ReadValue, Reads, StereoLevels, TableCell, TableRow,
        WaveBands, WaveBucket, WaveformView, tree,
    },
    source::{Limits, MemResolver, UiConfig},
    view,
};
use num_traits::cast::AsPrimitive;
use ron::ser::to_string;

static ROWS: LazyLock<Vec<TableRow<'static>>> = LazyLock::new(|| {
    vec![
        TableRow::new(vec![TableCell::text("name", "Signal Path")], true),
        TableRow::new(vec![TableCell::text("name", "Four Decks")], false),
        TableRow::new(vec![TableCell::text("name", "Continuous Drag")], false),
    ]
});

struct Fixture {
    registry: BenchRegistry,
    resolver: MemResolver,
    config: UiConfig,
}

impl Fixture {
    fn compile(&self) -> CompiledUi {
        compile(
            "bench.klayout.ron",
            &self.resolver,
            &self.registry,
            builtin::skin_doc(),
            builtin::text_doc(),
            &self.config,
            &view::EMPTY,
        )
        .unwrap_or_else(|error| panic!("benchmark fixture must compile: {error}"))
    }
}

#[derive(Default)]
struct BenchRegistry {
    endpoints: BTreeMap<(EndpointCategory, EndpointId), EndpointDesc>,
}

impl BenchRegistry {
    fn insert(&mut self, id: &str, kind: ValueKind) {
        self.endpoints.insert(
            (EndpointCategory::Model, EndpointId(id.to_owned())),
            EndpointDesc::new(kind),
        );
    }
}

impl EndpointRegistry for BenchRegistry {
    fn endpoint(&self, category: EndpointCategory, id: &EndpointId) -> Option<&EndpointDesc> {
        self.endpoints.get(&(category, id.clone()))
    }
}

struct BenchReads {
    levels: [StereoLevels; 8],
    waveforms: [Vec<WaveBucket>; 4],
    phase: f32,
    scalar: f64,
}

impl Default for BenchReads {
    fn default() -> Self {
        Self {
            levels: [StereoLevels::default(); 8],
            phase: 0.0,
            scalar: 0.7,
            waveforms: std::array::from_fn(waveform),
        }
    }
}

impl BenchReads {
    fn apply(&mut self, event: &Published) {
        let Published::Gesture { path, action } = event else {
            return;
        };
        let ControlAction::SetScalar(value) = action else {
            return;
        };
        if path == "nested/level-0/fader-0-0" {
            self.scalar = value.clamp(0.0, 1.0);
        }
    }

    fn push(&mut self) {
        self.phase += 0.037;
        for (index, waveform) in self.waveforms.iter_mut().enumerate() {
            waveform.rotate_left(1);
            let offset = u16::try_from(index).map_or(0.0, f32::from);
            if let Some(bucket) = waveform.last_mut() {
                *bucket = wave_bucket(self.phase + offset * 0.71);
            }
        }
        for (index, levels) in self.levels.iter_mut().enumerate() {
            let offset = u16::try_from(index).map_or(0.0, f32::from);
            let carrier = self.phase.mul_add(2.3, offset * 0.47).sin();
            let noise = self.phase.mul_add(31.7, offset * 7.13).sin();
            levels.l = (carrier.mul_add(0.32, noise * 0.08 + 0.54)).clamp(0.0, 1.0);
            levels.r = ((carrier + 0.63).sin().mul_add(0.3, noise * 0.09 + 0.5)).clamp(0.0, 1.0);
            levels.volume = self.scalar.as_();
        }
    }
}

impl Reads for BenchReads {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let value = match endpoint {
            "bench.bool" => ReadValue::Bool(true),
            "bench.scalar" => ReadValue::Scalar(self.scalar),
            "bench.text" => ReadValue::Text("Kithara benchmark"),
            "bench.tracks" => ReadValue::Table(&ROWS),
            "bench.wave.0" => waveform_value(&self.waveforms[0]),
            "bench.wave.1" => waveform_value(&self.waveforms[1]),
            "bench.wave.2" => waveform_value(&self.waveforms[2]),
            "bench.wave.3" => waveform_value(&self.waveforms[3]),
            "bench.level.0" => ReadValue::Stereo(self.levels[0]),
            "bench.level.1" => ReadValue::Stereo(self.levels[1]),
            "bench.level.2" => ReadValue::Stereo(self.levels[2]),
            "bench.level.3" => ReadValue::Stereo(self.levels[3]),
            "bench.level.4" => ReadValue::Stereo(self.levels[4]),
            "bench.level.5" => ReadValue::Stereo(self.levels[5]),
            "bench.level.6" => ReadValue::Stereo(self.levels[6]),
            "bench.level.7" => ReadValue::Stereo(self.levels[7]),
            _ => return None,
        };
        Some(value)
    }
}

fn bench_compile_expand(c: &mut Criterion) {
    let mut group = c.benchmark_group("ui/compile_expand");
    for depth in [1, 4, 8] {
        for width in [10, 100, 300] {
            let fixture = nested_fixture(depth, width, false);
            group.bench_with_input(
                BenchmarkId::new("compile", format!("depth_{depth}_width_{width}")),
                &(depth, width),
                |b, _| {
                    b.iter(|| std::hint::black_box(fixture.compile()));
                },
            );
        }
    }
    group.finish();
}

fn bench_view_build(c: &mut Criterion) {
    let ui = realistic_fixture().compile();
    let reads = BenchReads::default();
    c.bench_function("ui/view_build/250-controls", |b| {
        b.iter(|| {
            std::hint::black_box(tree::render(
                &ui.root,
                Ctx::new(
                    &ui,
                    &reads,
                    &view::EMPTY,
                    builtin::skin().document(),
                    Clock::default(),
                )
                .with_viewport(Some(Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 1280.0,
                    h: 760.0,
                })),
                builtin::skin(),
            ));
        });
    });
}

fn bench_data_push(c: &mut Criterion) {
    let ui = realistic_fixture().compile();
    let mut reads = BenchReads::default();
    c.bench_function("ui/data_push/8192-wave-8-stereo-view", |b| {
        b.iter(|| {
            reads.push();
            std::hint::black_box(tree::render(
                &ui.root,
                Ctx::new(
                    &ui,
                    &reads,
                    &view::EMPTY,
                    builtin::skin().document(),
                    Clock::default(),
                )
                .with_viewport(Some(Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 1280.0,
                    h: 760.0,
                })),
                builtin::skin(),
            ));
        });
    });
}

fn bench_event_apply(c: &mut Criterion) {
    let mut group = c.benchmark_group("ui/event_apply");
    for depth in [1, 4, 8] {
        let ui = nested_fixture(depth, 10, true).compile();
        let mut reads = BenchReads::default();
        let event = Published::Gesture {
            path: "nested/level-0/fader-0-0".to_owned(),
            action: ControlAction::SetScalar(0.63),
        };
        group.bench_with_input(
            BenchmarkId::new("apply", format!("depth_{depth}")),
            &depth,
            |b, _| {
                b.iter(|| {
                    reads.apply(std::hint::black_box(&event));
                    std::hint::black_box(tree::render(
                        &ui.root,
                        Ctx::new(
                            &ui,
                            &reads,
                            &view::EMPTY,
                            builtin::skin().document(),
                            Clock::default(),
                        )
                        .with_viewport(Some(Rect {
                            x: 0.0,
                            y: 0.0,
                            w: 1280.0,
                            h: 760.0,
                        })),
                        builtin::skin(),
                    ));
                });
            },
        );
    }
    group.finish();
}

fn nested_fixture(depth: usize, width: usize, bound: bool) -> Fixture {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "bench.klayout.ron",
        r#"(
            schema: "kithara.layout",
            version: 1,
            id: "bench-nested",
            root: Module(instance: "nested", source: "level-0.kmodule.ron"),
        )"#,
    );
    for level in 0..depth {
        let mut children: Vec<_> = (0..width)
            .map(|index| {
                if bound {
                    fader(&format!("fader-{level}-{index}"), "bench.scalar")
                } else {
                    spacer(&format!("spacer-{level}-{index}"))
                }
            })
            .collect();
        if level + 1 < depth {
            children.push(ControlNode::Include {
                id: NodeId(format!("include-{level}")),
                source: format!("level-{}.kmodule.ron", level + 1),
                with: BTreeMap::new(),
            });
        }
        let root = column(Some(format!("level-{level}")), children);
        resolver.insert(
            &format!("level-{level}.kmodule.ron"),
            &module_text(&format!("level-{level}"), root),
        );
    }
    Fixture {
        resolver,
        registry: registry(),
        config: config(depth),
    }
}

fn realistic_fixture() -> Fixture {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "bench.klayout.ron",
        r#"(
            schema: "kithara.layout",
            version: 1,
            id: "bench-realistic",
            root: Module(instance: "dj", source: "dj.kmodule.ron"),
        )"#,
    );
    resolver.insert("dj.kmodule.ron", &module_text("dj", realistic_root()));
    Fixture {
        resolver,
        registry: registry(),
        config: config(8),
    }
}

fn realistic_root() -> ControlNode {
    let mut modules: Vec<_> = (0..4).map(deck).collect();
    modules.push(module_controls("mixer", 49, Vec::new()));
    modules.push(module_controls(
        "library",
        41,
        vec![table("tracks", "bench.tracks")],
    ));
    row(Some("dj".to_owned()), modules)
}

fn deck(index: usize) -> ControlNode {
    let level = index * 2;
    module_controls(
        &format!("deck-{index}"),
        40,
        vec![
            wave(&format!("wave-{index}"), &format!("bench.wave.{index}")),
            vu(
                &format!("level-left-{index}"),
                &format!("bench.level.{level}"),
            ),
            vu(
                &format!("level-right-{index}"),
                &format!("bench.level.{}", level + 1),
            ),
        ],
    )
}

fn module_controls(scope: &str, count: usize, mut children: Vec<ControlNode>) -> ControlNode {
    children.extend((children.len()..count).map(|index| generic_control(scope, index)));
    column(Some(scope.to_owned()), children)
}

fn generic_control(scope: &str, index: usize) -> ControlNode {
    let id = format!("{scope}-{index}");
    match index % 4 {
        0 => knob(&id, "bench.scalar"),
        1 => fader(&id, "bench.scalar"),
        2 => scalar(&id, "bench.scalar"),
        _ => button(&id, "bench.bool"),
    }
}

fn module_text(id: &str, root: ControlNode) -> String {
    const MODULE_SKELETON: &str = r#"(
    schema: "kithara.module",
    version: 1,
    id: "bench",
    root: Column(children: []),
)"#;

    let origin = SourceUri(format!("{id}.kmodule.ron"));
    let mut document: ModuleDoc = parse_module(MODULE_SKELETON, &origin)
        .unwrap_or_else(|error| panic!("module skeleton must parse: {error}"));
    document.id = DocId(id.to_owned());
    document.root = root;
    to_string(&document).unwrap_or_else(|error| panic!("benchmark module must serialize: {error}"))
}

fn config(depth: usize) -> UiConfig {
    let limits = Limits::builder()
        .max_bytes(2 * 1024 * 1024)
        .max_depth(depth.max(8))
        .max_nodes(20_000)
        .build();
    UiConfig::builder()
        .limits(limits)
        .max_arena_bytes(2 * 1024 * 1024)
        .build()
}

fn registry() -> BenchRegistry {
    let mut registry = BenchRegistry::default();
    for (id, kind) in [
        ("bench.bool", ValueKind::Bool),
        ("bench.scalar", ValueKind::Scalar),
        ("bench.text", ValueKind::Text),
        ("bench.tracks", ValueKind::Table),
    ] {
        registry.insert(id, kind);
    }
    for index in 0..4 {
        registry.insert(&format!("bench.wave.{index}"), ValueKind::Waveform);
    }
    for index in 0..8 {
        registry.insert(&format!("bench.level.{index}"), ValueKind::Stereo);
    }
    registry
}

fn model(id: &str) -> BindingRef {
    BindingRef::Model {
        id: EndpointId(id.to_owned()),
        with: BTreeMap::new(),
    }
}

fn row(id: Option<String>, children: Vec<ControlNode>) -> ControlNode {
    ControlNode::Row {
        children,
        id: id.map(NodeId),
        context: None,
        side: None,
        size: None,
        measure: None,
        gap: None,
        align: TextAlign::Center,
        pad: None,
        pad_x: None,
        pad_y: None,
        frame: None,
        background: None,
        background_alpha: None,
        active: None,
        active_background: None,
        frame_color: None,
        active_frame_color: None,
        write: None,
        reset: None,
        entry: None,
    }
}

fn column(id: Option<String>, children: Vec<ControlNode>) -> ControlNode {
    ControlNode::Column {
        children,
        id: id.map(NodeId),
        context: None,
        size: None,
        measure: None,
        gap: None,
        align: TextAlign::Start,
        pad: None,
        pad_x: None,
        pad_y: None,
        frame: None,
        frame_color: None,
        background: None,
        background_alpha: None,
        write: None,
        reset: None,
        entry: None,
    }
}

fn spacer(id: &str) -> ControlNode {
    ControlNode::Spacer {
        id: NodeId(id.to_owned()),
        size: None,
        read: None,
        write: None,
    }
}

fn knob(id: &str, endpoint: &str) -> ControlNode {
    ControlNode::Knob {
        id: NodeId(id.to_owned()),
        context: None,
        size: None,
        read: Some(model(endpoint)),
        write: None,
        style: KnobStyle::default(),
        origin: KnobOrigin::default(),
        label: None,
        reset: None,
        disabled: None,
        hint: None,
    }
}

fn fader(id: &str, endpoint: &str) -> ControlNode {
    ControlNode::Fader {
        id: NodeId(id.to_owned()),
        size: None,
        read: Some(model(endpoint)),
        write: None,
        style: FaderStyle::default(),
        label: None,
    }
}

fn scalar(id: &str, endpoint: &str) -> ControlNode {
    ControlNode::Scalar {
        id: NodeId(id.to_owned()),
        size: None,
        read: Some(model(endpoint)),
        write: None,
        format: ScalarFormat::default(),
        framed: true,
    }
}

fn button(id: &str, endpoint: &str) -> ControlNode {
    ControlNode::Button {
        art: None,
        disabled: None,
        id: NodeId(id.to_owned()),
        size: None,
        read: Some(model(endpoint)),
        write: None,
        label: "PLAY".to_owned(),
        active_label: Some("PAUSE".to_owned()),
        style: ButtonStyle::default(),
        icon: None,
        frame: None,
    }
}

fn wave(id: &str, endpoint: &str) -> ControlNode {
    ControlNode::Wave {
        id: NodeId(id.to_owned()),
        size: None,
        read: Some(model(endpoint)),
        write: None,
        style: WaveStyle::default(),
        zoom: None,
        write_zoom: None,
        write_loop_start: None,
        write_loop_end: None,
    }
}

fn vu(id: &str, endpoint: &str) -> ControlNode {
    ControlNode::VuStereo {
        id: NodeId(id.to_owned()),
        size: None,
        read: Some(model(endpoint)),
        write: None,
        style: VuStereoStyle::default(),
    }
}

fn table(id: &str, endpoint: &str) -> ControlNode {
    ControlNode::Table {
        id: NodeId(id.to_owned()),
        size: None,
        read: Some(model(endpoint)),
        write: None,
        columns: Some(Param::Fixed(vec![TableColumn::new(
            "name",
            "NAME",
            TableColumnStyle::Primary,
            180.0,
            true,
        )])),
        columns_state: None,
        status: None,
        footer: true,
        padding_left: 0.0,
        padding_right: 0.0,
        write_width: None,
    }
}

fn waveform(index: usize) -> Vec<WaveBucket> {
    let offset = u16::try_from(index).map_or(0.0, f32::from);
    (0_u16..8_192)
        .map(|bucket| wave_bucket(f32::from(bucket).mul_add(0.013, offset)))
        .collect()
}

fn wave_bucket(phase: f32) -> WaveBucket {
    let side = [
        phase.sin().mul_add(0.34, 0.52),
        (phase * 1.73).sin().mul_add(0.29, 0.45),
        (phase * 2.13).sin().mul_add(0.24, 0.4),
        (phase * 3.11).sin().mul_add(0.2, 0.34),
    ]
    .map(|value| (value.clamp(0.0, 1.0) * 255.0).round().as_());
    WaveBucket {
        left: side,
        right: side,
    }
}

const fn waveform_value(waveform: &[WaveBucket]) -> ReadValue<'_> {
    ReadValue::Waveform(WaveformView {
        bands: WaveBands::Three,
        buckets: waveform,
        revision: 0,
        beats: &[],
        downbeats: &[],
        unready: &[],
        bpm: None,
        r#loop: None,
        cues: &[],
    })
}

fn criterion_benchmarks(c: &mut Criterion) {
    bench_compile_expand(c);
    bench_view_build(c);
    bench_data_push(c);
    bench_event_apply(c);
}

fn compile_prepare(index: usize) -> Fixture {
    let depth = [1, 4, 8][index / 3];
    let width = [10, 100, 300][index % 3];
    nested_fixture(depth, width, false)
}

#[metabench::benchmark(UI_COMPILE, "ui/compile_expand", "compile", gungraun_setup = compile_prepare)]
#[bench::depth_1_width_10(0_usize)]
#[bench::depth_1_width_100(1_usize)]
#[bench::depth_1_width_300(2_usize)]
#[bench::depth_4_width_10(3_usize)]
#[bench::depth_4_width_100(4_usize)]
#[bench::depth_4_width_300(5_usize)]
#[bench::depth_8_width_10(6_usize)]
#[bench::depth_8_width_100(7_usize)]
#[bench::depth_8_width_300(8_usize)]
fn native_compile(fixture: Fixture) -> (Fixture, CompiledUi) {
    let compiled = fixture.compile();
    (fixture, compiled)
}

struct ViewPrepared {
    ui: CompiledUi,
    reads: BenchReads,
}

fn view_prepare() -> ViewPrepared {
    ViewPrepared {
        ui: realistic_fixture().compile(),
        reads: BenchReads::default(),
    }
}

fn render_view(prepared: &ViewPrepared) {
    std::hint::black_box(tree::render(
        &prepared.ui.root,
        Ctx::new(
            &prepared.ui,
            &prepared.reads,
            &view::EMPTY,
            builtin::skin().document(),
            Clock::default(),
        )
        .with_viewport(Some(Rect {
            x: 0.0,
            y: 0.0,
            w: 1280.0,
            h: 760.0,
        })),
        builtin::skin(),
    ));
}

#[metabench::benchmark(UI_VIEW_BUILD, "ui/view_build", "250-controls", gungraun_setup = view_prepare)]
fn native_view_build(prepared: ViewPrepared) -> ViewPrepared {
    render_view(&prepared);
    prepared
}

#[metabench::benchmark(UI_DATA_PUSH, "ui/data_push", "8192-wave-8-stereo-view", gungraun_setup = view_prepare)]
fn native_data_push(mut prepared: ViewPrepared) -> ViewPrepared {
    prepared.reads.push();
    render_view(&prepared);
    prepared
}

struct EventPrepared {
    view: ViewPrepared,
    event: Published,
}

fn event_prepare(depth: usize) -> EventPrepared {
    EventPrepared {
        view: ViewPrepared {
            ui: nested_fixture(depth, 10, true).compile(),
            reads: BenchReads::default(),
        },
        event: Published::Gesture {
            path: "nested/level-0/fader-0-0".to_owned(),
            action: ControlAction::SetScalar(0.63),
        },
    }
}

#[metabench::benchmark(UI_EVENT_APPLY, "ui/event_apply", "apply", gungraun_setup = event_prepare)]
#[bench::depth_1(1_usize)]
#[bench::depth_4(4_usize)]
#[bench::depth_8(8_usize)]
fn native_event_apply(mut prepared: EventPrepared) -> EventPrepared {
    prepared
        .view
        .reads
        .apply(std::hint::black_box(&prepared.event));
    render_view(&prepared.view);
    prepared
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [UI_COMPILE, UI_VIEW_BUILD, UI_DATA_PUSH, UI_EVENT_APPLY],
    allocator = std::alloc::System,
);
