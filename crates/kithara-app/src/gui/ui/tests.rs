use std::{cell::RefCell, collections::BTreeSet, path::Path};

use ::kithara::{
    effects::GainDb,
    platform::{
        sync::Arc,
        tokio::{runtime::Runtime, sync::mpsc},
    },
    play::TrackSettings,
    ui::{
        builtin,
        compile::{CompiledNode, CompiledUi, compiled_min},
        error::UiDocError,
        expand::{Binding, BindingKind, ControlSpec, ExpandedNode},
        ids::{InternId, SourceUri},
        module::{ButtonStyle, Deck, IconName, MeasureAxis, TextAlign, ViewSet, WaveStyle},
        registry::{EndpointCategory, ValueKind},
        render::{
            Clock, ControlAction, Ctx, Published, ReadValue, Reads, UiEvent, Walk, WriteValue, tree,
        },
        size::{Dim, SizeSpec, control_size},
        source::{FillDocument, SourceResolver, UiConfig},
        view::{self, ViewState},
    },
    warp::BeatGridId,
};
use arc_swap::ArcSwap;
use iced::window::Id;
#[cfg(feature = "zvuk")]
use keyring_core::mock::Store;
#[cfg(feature = "zvuk")]
use kithara_app_library::{Context, Environment, Secrets};
use kithara_app_library::{Document, Endpoint, PAGES, Registration, SourcePage};
#[cfg(feature = "zvuk")]
use kithara_app_zvuk::Source;
use kithara_test_utils::kithara;

use super::{
    cache::DeckLayout,
    compile::{AppUi, compile_package, compile_ui},
    modules::Modules,
    translate,
};
use crate::{
    deck::{EqMode, TempoPercent},
    engine::{Command, DeckSnapshot, EngineSnapshot, Envelope},
    gui::{
        app::Kithara,
        library::StartupSource,
        message::Message,
        reads::ReadRoot,
        test_fixture::{self, Probe},
        update::update,
    },
    mix::MixStrip,
    state::UiState,
};

const LAYOUTS: [DeckLayout; 2] = [DeckLayout::Single, DeckLayout::Dual];

fn dual_ui() -> CompiledUi {
    compile_ui(DeckLayout::Dual).expect("dual layout compiles")
}

fn each_expanded(node: &ExpandedNode, visit: &mut impl FnMut(&ExpandedNode)) {
    visit(node);
    match node {
        ExpandedNode::Row { children, .. }
        | ExpandedNode::Column { children, .. }
        | ExpandedNode::Slot { children, .. }
        | ExpandedNode::Stage { children, .. } => {
            for child in children {
                each_expanded(child, visit);
            }
        }
        ExpandedNode::Optional { child, .. }
        | ExpandedNode::Pressable { child, .. }
        | ExpandedNode::Reveal { child, .. }
        | ExpandedNode::Scroll { child, .. }
        | ExpandedNode::Object { child, .. }
        | ExpandedNode::Placed { child, .. }
        | ExpandedNode::Modal { content: child, .. } => each_expanded(child, visit),
        ExpandedNode::Adaptive { base, steps, .. } => {
            each_expanded(base, visit);
            for (_, branch) in steps {
                each_expanded(branch, visit);
            }
        }
        ExpandedNode::Popover {
            anchor, content, ..
        } => {
            each_expanded(anchor, visit);
            each_expanded(content, visit);
        }
        _ => {}
    }
}

fn for_each_compiled<'a>(root: &'a CompiledNode, mut visit: impl FnMut(&'a CompiledNode)) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        visit(node);
        match node {
            CompiledNode::Split { children, .. } => {
                stack.extend(children.iter().map(|cell| &cell.node));
            }
            CompiledNode::Optional { child, .. } => stack.push(child),
            CompiledNode::Adaptive { base, steps, .. } => {
                stack.push(base);
                stack.extend(steps.iter().map(|(_, branch)| branch));
            }
            _ => {}
        }
    }
}

fn each_node(ui: &CompiledUi, visit: &mut impl FnMut(&ExpandedNode)) {
    for_each_compiled(&ui.root, |node| {
        if let CompiledNode::Module { root, .. } = node {
            each_expanded(root, visit);
        }
    });
}

fn controls(ui: &CompiledUi) -> Vec<(&str, Vec<&str>)> {
    let mut out = Vec::new();
    each_node(ui, &mut |node| match node {
        ExpandedNode::Control {
            path, read, write, ..
        } => {
            let keys = [read.as_ref(), write.as_ref()]
                .into_iter()
                .flatten()
                .map(|binding| ui.resolve(binding.key))
                .collect();
            out.push((ui.resolve(*path), keys));
        }
        ExpandedNode::Row {
            surface: Some(surface),
            ..
        }
        | ExpandedNode::Column {
            surface: Some(surface),
            ..
        } => out.push((
            ui.resolve(surface.path),
            vec![ui.resolve(surface.write.key)],
        )),
        ExpandedNode::Pressable { path, press, .. } => {
            out.push((ui.resolve(*path), vec![ui.resolve(press.key)]));
        }
        ExpandedNode::Popover { path, open, .. } => {
            out.push((ui.resolve(*path), vec![ui.resolve(open.key)]));
        }
        _ => {}
    });
    out
}

fn control_paths(ui: &CompiledUi) -> Vec<&str> {
    controls(ui).into_iter().map(|(path, _)| path).collect()
}

fn surfaces(ui: &CompiledUi) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    each_node(ui, &mut |node| {
        if let ExpandedNode::Row {
            surface: Some(surface),
            ..
        }
        | ExpandedNode::Column {
            surface: Some(surface),
            ..
        } = node
        {
            out.push((ui.resolve(surface.path), ui.resolve(surface.write.key)));
        }
    });
    out
}

fn drop_targets(ui: &CompiledUi) -> Vec<(&str, Vec<String>)> {
    let mut out = Vec::new();
    for_each_compiled(&ui.root, |node| {
        let CompiledNode::Module {
            instance,
            drop: true,
            ..
        } = node
        else {
            return;
        };
        let instance = ui.resolve(*instance);
        let dropped = settle(
            ui,
            &mut ViewState::new(),
            &format!("{instance}/drop"),
            ControlAction::Record(test_fixture::dragged("https://example.com/a.mp3")),
        );
        let keys = match dropped {
            Some(UiEvent::Write { key, .. }) => vec![key],
            _ => Vec::new(),
        };
        out.push((instance, keys));
    });
    out
}

fn engine_descriptor_kind(spec: &ControlSpec) -> Option<&'static str> {
    match spec {
        ControlSpec::Button {
            icon: Some(IconName::PlayReverse),
            style,
            ..
        } if *style != ButtonStyle::MicroPrimary => None,
        ControlSpec::Button { .. } | ControlSpec::Toggle | ControlSpec::Checkbox => {
            Some("activation")
        }
        ControlSpec::Crossfader { .. } => Some("crossfader"),
        ControlSpec::Knob { .. } => Some("knob"),
        ControlSpec::BipolarKnob { .. } => Some("bipolar"),
        ControlSpec::VuStereo {
            style: ::kithara::ui::module::VuStereoStyle::Main,
        } => Some("stereo-meter"),
        ControlSpec::VuVertical { .. } => Some("vertical-vu"),
        ControlSpec::Wave {
            style: WaveStyle::Hero,
            ..
        } => Some("hero-wave"),
        ControlSpec::Wave { .. } => Some("wave"),
        _ => None,
    }
}

fn hosted_engine_claims(ui: &CompiledUi) -> Vec<(&str, &'static str)> {
    let mut claims = Vec::new();
    each_node(ui, &mut |node| {
        let ExpandedNode::Control { path, spec, .. } = node else {
            return;
        };
        let path = ui.resolve(*path);
        if (path.starts_with("deck-")
            || path.starts_with("mixer/")
            || path.starts_with("overview/")
            || path.starts_with("band/"))
            && let Some(kind) = engine_descriptor_kind(spec)
        {
            claims.push((path, kind));
        }
    });
    claims.sort_unstable();
    claims
}

#[kithara::test]
fn documents_compile_against_the_registry() {
    for layout in LAYOUTS {
        compile_ui(layout).unwrap();
    }
}

#[kithara::test]
fn the_mixer_is_channels_and_the_crossfader_without_a_fade_row() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let bindings = controls(&ui);
        let has_xfade = bindings.iter().any(|(path, _)| *path == "mixer/xfade");
        match layout {
            DeckLayout::Dual => assert!(has_xfade, "{layout:?}: the crossfader stands"),
            DeckLayout::Single => assert!(
                !has_xfade,
                "{layout:?}: a single-deck mixer has no crossfader: {bindings:?}"
            ),
        }
        assert!(
            bindings
                .iter()
                .all(|(path, _)| !path.starts_with("mixer/fade")),
            "{layout:?}: no mixer fade row remains: {bindings:?}"
        );
        assert!(
            bindings
                .iter()
                .filter(|(path, _)| path.starts_with("mixer/"))
                .all(|(_, keys)| keys
                    .iter()
                    .all(|key| !key.starts_with("mix.crossfade_duration"))),
            "{layout:?}: no mixer control binds the fade endpoints"
        );
    }
}

#[kithara::test]
fn the_settings_playback_section_binds_the_crossfade_value_and_unit() {
    let ui = dual_ui();
    let bindings = controls(&ui);
    let unit = bindings
        .iter()
        .find(|(path, _)| *path == "bar/settings/detail/settings-transport/crossfade-unit")
        .unwrap_or_else(|| panic!("the transport unit control stands: {bindings:?}"));
    assert_eq!(
        unit.1,
        [
            "mix.crossfade_duration_unit_index",
            "mix.crossfade_duration_unit"
        ]
    );
    let value = bindings
        .iter()
        .find(|(path, _)| *path == "bar/settings/detail/settings-transport/crossfade-value")
        .unwrap_or_else(|| panic!("the crossfade value stands: {bindings:?}"));
    assert_eq!(value.1, ["mix.crossfade_duration_value"]);
    let mut numeric_readout = false;
    let mut settings_row = false;
    let mut unit_labels = false;
    each_node(&ui, &mut |node| {
        if let ExpandedNode::Control {
            path,
            spec: ControlSpec::Segmented { items },
            ..
        } = node
            && ui.resolve(*path) == "bar/settings/detail/settings-transport/crossfade-unit"
        {
            assert_eq!(
                items.iter().map(|id| ui.resolve(*id)).collect::<Vec<_>>(),
                ["BARS", "SEC"]
            );
            unit_labels = true;
        }
        if let ExpandedNode::Row {
            id: Some(id),
            size: Some(size),
            ..
        } = node
            && ui.resolve(*id) == "crossfade"
        {
            assert_eq!(size.h, Dim::Fixed(36.0));
            settings_row = true;
        }
        if let ExpandedNode::Control {
            path,
            spec: ControlSpec::Scalar { .. },
            read: Some(read),
            ..
        } = node
            && ui.resolve(*path) == "bar/settings/detail/settings-transport/value"
        {
            assert_eq!(ui.resolve(read.key), "mix.crossfade_duration_value");
            numeric_readout = true;
        }
    });
    assert!(settings_row, "the crossfade uses a 36px Settings row");
    assert!(
        unit_labels,
        "the selected unit has localized readable captions"
    );
    assert!(
        numeric_readout,
        "the editable value uses the Scalar primitive"
    );
}

fn instances<'a>(ui: &'a CompiledUi, node: &'a CompiledNode) -> Vec<&'a str> {
    let mut out = Vec::new();
    for_each_compiled(node, |node| {
        if let CompiledNode::Module { instance, .. } = node {
            out.push(ui.resolve(*instance));
        }
    });
    out.sort_unstable();
    out
}

fn module<'a>(ui: &'a CompiledUi, want: &str) -> &'a CompiledNode {
    let mut found = None;
    for_each_compiled(&ui.root, |node| {
        if found.is_some() {
            return;
        }
        if let CompiledNode::Module { instance, .. } = node
            && ui.resolve(*instance) == want
        {
            found = Some(node);
        }
    });
    found.unwrap_or_else(|| panic!("no module instance `{want}`"))
}

fn cell_id<'a>(ui: &'a CompiledUi, node: &'a ExpandedNode) -> &'a str {
    match node {
        ExpandedNode::Control { path, .. }
        | ExpandedNode::Popover { path, .. }
        | ExpandedNode::Pressable { path, .. } => ui.resolve(*path),
        ExpandedNode::Optional { block, .. } => ui.resolve(block.path),
        ExpandedNode::Adaptive { base, .. } => cell_id(ui, base),
        ExpandedNode::Reveal { child, .. } | ExpandedNode::Scroll { child, .. } => {
            cell_id(ui, child)
        }
        ExpandedNode::Row { children, .. }
        | ExpandedNode::Column { children, .. }
        | ExpandedNode::Slot { children, .. } => {
            children.first().map_or("", |child| cell_id(ui, child))
        }
        _ => "",
    }
}

fn module_root<'a>(ui: &'a CompiledUi, instance: &str) -> &'a ExpandedNode {
    let CompiledNode::Module { root, .. } = module(ui, instance) else {
        panic!("`{instance}` is no module");
    };
    root
}

type Band = (f32, Option<f32>);
type Edit = fn(&str) -> String;

fn cells(node: &ExpandedNode, axis: MeasureAxis) -> Vec<(Band, &ExpandedNode)> {
    let (ExpandedNode::Row {
        measure, children, ..
    }
    | ExpandedNode::Column {
        measure, children, ..
    }) = node
    else {
        panic!("a container that measures itself is a row or a column");
    };
    assert_eq!(
        *measure,
        Some(axis),
        "a cell answers a threshold on the axis its container measures",
    );
    children
        .iter()
        .map(|child| match child {
            ExpandedNode::Reveal {
                from, until, child, ..
            } => ((*from, *until), &**child),
            child => ((0.0, None), child),
        })
        .collect()
}

fn root_cells(ui: &CompiledUi) -> Vec<(Band, &CompiledNode)> {
    let CompiledNode::Split {
        measure, children, ..
    } = &ui.root
    else {
        panic!("the window stacks its blocks in one split");
    };
    assert_eq!(
        *measure,
        Some(MeasureAxis::Height),
        "the window reads its own height",
    );
    children
        .iter()
        .map(|cell| ((cell.from, cell.until), &cell.node))
        .collect()
}

fn micro_bar(ui: &CompiledUi) -> &ExpandedNode {
    module_root(ui, "micro-bar")
}

fn bar_box(bar: &ExpandedNode) -> SizeSpec {
    let ExpandedNode::Column {
        size: Some(size), ..
    } = bar
    else {
        panic!("the micro bar declares its own box");
    };
    *size
}

fn list_min(pane: &ExpandedNode) -> f32 {
    let mut found = None;
    each_expanded(pane, &mut |node| {
        if let ExpandedNode::Control { spec, size, .. } = node
            && matches!(spec, ControlSpec::Table { .. })
        {
            found = Some(size.unwrap_or_else(|| control_size(spec, builtin::skin_doc())));
        }
    });
    found.expect("the browser panel draws a track list").h.min()
}

#[kithara::test(timeout(Long))]
fn the_bar_reveals_its_telemetry_as_the_window_widens() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();

        assert_eq!(
            cells(module_root(&ui, "bar"), MeasureAxis::Width)
                .into_iter()
                .map(|(band, cell)| (band, cell_id(&ui, cell)))
                .collect::<Vec<_>>(),
            [
                ((0.0, None), "bar/menu/pop"),
                ((1250.0, None), "bar/brand"),
                ((0.0, None), "bar/drag"),
                ((0.0, None), "bar/volume"),
                ((1120.0, None), "bar/cpu-block"),
                ((860.0, None), "bar/before-master"),
                ((740.0, None), "bar/before-rec"),
                ((0.0, None), "bar/notice-block"),
                ((0.0, None), "bar/before-settings"),
                ((0.0, None), "bar/window-block"),
            ],
            "{layout:?}",
        );
    }
}

#[kithara::test]
fn the_browser_panel_stands_once_the_window_is_tall_enough_for_it() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let cells = root_cells(&ui);
        let Some(((from, None), _)) = cells
            .iter()
            .copied()
            .find(|(_, node)| instances(&ui, node) == ["library"])
        else {
            panic!("{layout:?}: the window stands the browser over the bar");
        };

        assert_eq!(
            from,
            bar_box(micro_bar(&ui)).h.min() + list_min(module_root(&ui, "library")),
            "{layout:?}",
        );
    }
}

#[kithara::test]
fn the_window_minimum_holds_the_micro_bar() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();

        assert_eq!(
            ui.min,
            SizeSpec::new(Dim::Fixed(280.0), Dim::Fixed(42.0)),
            "{layout:?}",
        );
        assert_eq!(
            ui.min,
            compiled_min(module(&ui, "micro-bar"), builtin::skin_doc()),
            "{layout:?}",
        );
    }
}

#[kithara::test]
fn every_walker_reaches_the_nodes_the_documents_declare() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let dual = layout == DeckLayout::Dual;
        let expected = match layout {
            DeckLayout::Single => vec![
                ("overview", "ui.module.hidden@module=ov"),
                ("band", "ui.module.hidden@module=master"),
                ("library", "ui.module.hidden@module=lib"),
            ],
            DeckLayout::Dual => vec![
                ("overview", "ui.module.hidden@module=ov"),
                ("band", "ui.module.hidden@module=master"),
                ("mixer", "ui.module.hidden@module=mix"),
                ("library", "ui.module.hidden@module=lib"),
            ],
        };
        assert_eq!(
            optional_modules(&ui, "ui.module.hidden"),
            expected,
            "{layout:?}"
        );

        for (walker, found, floor) in [
            (
                "controls",
                controls(&ui).len(),
                if dual { 213 } else { 156 },
            ),
            ("surfaces", surfaces(&ui).len(), layout.letters().len()),
            (
                "pressables",
                pressables(&ui).len(),
                if dual { 47 } else { 36 },
            ),
            (
                "drop_targets",
                drop_targets(&ui).len(),
                layout.letters().len(),
            ),
            ("guarded_by", guarded_by(&ui, "ui.module.hidden").len(), 4),
        ] {
            assert!(
                found >= floor,
                "{layout:?}: `{walker}` reached {found} nodes, under the {floor} the documents declare",
            );
        }
    }
}

#[kithara::test(timeout(Long))]
fn the_cpu_cell_reads_engine_load_as_a_bar_and_a_number() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let mut bars = Vec::new();
        each_node(&ui, &mut |node| {
            if let ExpandedNode::Control {
                path,
                spec: ControlSpec::Meter,
                read: Some(read),
                ..
            } = node
            {
                bars.push((ui.resolve(*path), ui.resolve(read.key)));
            }
        });

        assert_eq!(bars, [("bar/cpu-bar", "engine.load")]);
        assert!(
            controls(&ui).contains(&("bar/cpu-value", vec!["engine.load"])),
            "{layout:?}: the CPU readout must stay on engine.load",
        );
    }
}

#[kithara::test]
fn the_bar_carries_the_recording_cell() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();

        assert!(
            controls(&ui).contains(&("bar/rec", vec!["recording.toggle"])),
            "{layout:?}: the bar REC cell must press the recording toggle",
        );

        let mut dots = Vec::new();
        each_expanded(module_root(&ui, "bar"), &mut |node| {
            if let ExpandedNode::Control {
                path,
                spec: ControlSpec::StatusDot { active, .. },
                ..
            } = node
            {
                dots.push((
                    ui.resolve(*path),
                    active.as_ref().map(|binding| ui.resolve(binding.key)),
                ));
            }
        });
        assert_eq!(
            dots,
            [("bar/rec-dot", Some("recording.active"))],
            "{layout:?}",
        );
    }
}

#[kithara::test(native, timeout(Long))]
fn bar_and_block_follow_one_recorder_across_visibility_changes() {
    use crate::{engine::AppCmd, gui::rig::Rig};

    let mut rig = Rig::offline();
    rig.ui.ui.cache.modules.request_front("master");
    rig.send("bar/menu/record-cut", ControlAction::Activate);
    assert!(matches!(
        rig.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    rig.send("bar/rec", ControlAction::Activate);
    assert!(matches!(
        rig.commands.try_recv().unwrap().command,
        Command::App(AppCmd::StartRecording)
    ));
    let mut shown = EngineSnapshot::clone(&rig.snapshots.load());
    shown.recording.is_recording = true;
    shown.recording.elapsed = "00:01:15".to_owned();
    rig.snapshots.store(Arc::new(shown));
    rig.frame();
    for visible in [true, false, true] {
        if rig.ui.ui.cache.modules.is_on("master") != visible {
            rig.ui.ui.cache.modules.toggle("master");
        }
        assert!(rig.flag("recording.active"));
        assert!(!rig.flag("broadcast.on_air"));
        for key in ["recording.timer", "recording.bar_timer", "recording.action"] {
            assert_eq!(rig.text(key).as_deref(), Some("00:01:15"));
        }
        if !visible {
            rig.send("bar/rec", ControlAction::Activate);
            assert!(matches!(
                rig.commands.try_recv().unwrap().command,
                Command::App(AppCmd::StopRecording)
            ));
        }
    }
    rig.send("band/front/master/rec", ControlAction::Activate);
    for path in ["bar/menu/record-cut", "band/front/master/body/rec/cut"] {
        rig.send(path, ControlAction::Activate);
        assert!(matches!(
            rig.commands.try_recv().unwrap().command,
            Command::App(AppCmd::CutRecording)
        ));
    }
    rig.send("band/front/master/body/rec/record", ControlAction::Activate);
    assert!(matches!(
        rig.commands.try_recv().unwrap().command,
        Command::App(AppCmd::StopRecording)
    ));
    assert!(matches!(
        rig.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[kithara::test]
fn the_bar_owns_the_window_chrome() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let mut seen = Vec::new();
        each_node(&ui, &mut |node| {
            if let ExpandedNode::Control { path, spec, .. } = node
                && matches!(
                    spec,
                    ControlSpec::WindowDrag | ControlSpec::WindowControls { .. }
                )
            {
                seen.push(ui.resolve(*path));
            }
        });
        seen.sort_unstable();
        seen.dedup();

        assert_eq!(
            seen,
            [
                "bar/drag",
                "bar/window",
                "micro-bar/drag",
                "micro-bar/window"
            ],
            "{layout:?}",
        );
        assert!(
            ui.resize_edges,
            "{layout:?}: the window has no other way to be resized"
        );
    }
}

const EQ_KNOBS: [&str; 7] = [
    "high-3",
    "mid-3",
    "low-3",
    "high-4",
    "high-mid-4",
    "low-mid-4",
    "low-4",
];

fn strip_controls<'a>(paths: &[&'a str], letter: &str) -> Vec<&'a str> {
    let prefix = format!("mixer/{letter}/");
    paths
        .iter()
        .copied()
        .filter_map(|path| path.strip_prefix(&prefix))
        .filter_map(|path| path.rsplit('/').next())
        .collect()
}

#[kithara::test]
fn every_channel_strip_carries_the_supported_control_set() {
    let ui = dual_ui();
    let paths = control_paths(&ui);
    for letter in ["a", "b"] {
        let controls = strip_controls(&paths, letter);
        for name in EQ_KNOBS.into_iter().chain(["gain", "filter", "volume"]) {
            assert!(
                controls.contains(&name),
                "missing control `mixer/{letter}/{name}`"
            );
        }
    }
}

struct BandReads {
    bands: Option<ReadValue<'static>>,
    seen: RefCell<BTreeSet<String>>,
}

impl BandReads {
    fn banked(bands: Option<ReadValue<'static>>) -> BTreeSet<String> {
        let ui = dual_ui();
        let reads = Self {
            bands,
            seen: RefCell::default(),
        };

        drop(tree::render(
            &ui.root,
            Ctx::new(
                &ui,
                &reads,
                &view::EMPTY,
                builtin::skin().document(),
                Clock::default(),
            )
            .with_viewport(Some(::kithara::ui::geom::Rect {
                x: 0.0,
                y: 0.0,
                w: 1280.0,
                h: 760.0,
            })),
            builtin::skin(),
        ));

        reads.seen.take()
    }
}

impl Reads for BandReads {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        self.seen.borrow_mut().insert(endpoint.to_owned());
        if endpoint == "deck.eq.bands@deck=a" {
            return self.bands;
        }
        None
    }
}

#[kithara::test(timeout(Long))]
fn one_band_count_decides_which_eq_bank_a_deck_draws() {
    for (bands, drawn, spare) in [
        (3.0, "deck.eq.mid", "deck.eq.low_mid"),
        (4.0, "deck.eq.low_mid", "deck.eq.mid"),
    ] {
        let seen = BandReads::banked(Some(ReadValue::Scalar(bands)));

        assert!(
            seen.contains(&format!("{drawn}@deck=a")),
            "{bands} bands: `{drawn}` must be drawn, saw {seen:?}",
        );
        assert!(
            !seen.contains(&format!("{spare}@deck=a")),
            "{bands} bands: `{spare}` belongs to the other bank",
        );
    }
}

#[kithara::test(timeout(Long))]
fn a_band_count_that_is_no_number_draws_the_three_band_bank() {
    for unstated in [
        None,
        Some(ReadValue::Scalar(f64::NAN)),
        Some(ReadValue::Scalar(f64::INFINITY)),
        Some(ReadValue::Bool(true)),
    ] {
        let seen = BandReads::banked(unstated);

        assert!(
            seen.contains("deck.eq.mid@deck=a"),
            "{unstated:?}: the three-band bank draws, saw {seen:?}",
        );
        assert!(
            !seen.contains("deck.eq.low_mid@deck=a"),
            "{unstated:?}: the four-band bank needs a count of four",
        );
    }
}

#[kithara::test]
fn hosted_studio_controls_claimed_by_the_engine_keep_descriptor_shapes() {
    const SINGLE_HOSTED_CLAIMS: [(&str, &str); 11] = [
        ("band/front/master/body/fx/ceiling", "knob"),
        ("band/front/master/body/rec/gain", "knob"),
        ("band/front/ov/a/wave", "wave"),
        ("deck-a/next", "activation"),
        ("deck-a/play", "activation"),
        ("deck-a/prev", "activation"),
        ("deck-a/sync", "activation"),
        ("deck-a/wave", "hero-wave"),
        ("deck-a/zoom-in", "activation"),
        ("deck-a/zoom-out", "activation"),
        ("overview/a/wave", "wave"),
    ];

    const DUAL_HOSTED_CLAIMS: [(&str, &str); 39] = [
        ("band/front/master/body/fx/ceiling", "knob"),
        ("band/front/master/body/rec/gain", "knob"),
        ("band/front/ov/a/wave", "wave"),
        ("band/front/ov/b/wave", "wave"),
        ("deck-a/next", "activation"),
        ("deck-a/play", "activation"),
        ("deck-a/prev", "activation"),
        ("deck-a/sync", "activation"),
        ("deck-a/wave", "hero-wave"),
        ("deck-a/zoom-in", "activation"),
        ("deck-a/zoom-out", "activation"),
        ("deck-b/next", "activation"),
        ("deck-b/play", "activation"),
        ("deck-b/prev", "activation"),
        ("deck-b/sync", "activation"),
        ("deck-b/wave", "hero-wave"),
        ("deck-b/zoom-in", "activation"),
        ("deck-b/zoom-out", "activation"),
        ("mixer/a/four-band/high-4", "knob"),
        ("mixer/a/four-band/high-mid-4", "knob"),
        ("mixer/a/four-band/low-4", "knob"),
        ("mixer/a/four-band/low-mid-4", "knob"),
        ("mixer/a/gain", "knob"),
        ("mixer/a/three-band/high-3", "knob"),
        ("mixer/a/three-band/low-3", "knob"),
        ("mixer/a/three-band/mid-3", "knob"),
        ("mixer/a/volume", "vertical-vu"),
        ("mixer/b/four-band/high-4", "knob"),
        ("mixer/b/four-band/high-mid-4", "knob"),
        ("mixer/b/four-band/low-4", "knob"),
        ("mixer/b/four-band/low-mid-4", "knob"),
        ("mixer/b/gain", "knob"),
        ("mixer/b/three-band/high-3", "knob"),
        ("mixer/b/three-band/low-3", "knob"),
        ("mixer/b/three-band/mid-3", "knob"),
        ("mixer/b/volume", "vertical-vu"),
        ("mixer/xfade", "crossfader"),
        ("overview/a/wave", "wave"),
        ("overview/b/wave", "wave"),
    ];

    const DIALS: [&str; 7] = [
        "sub/dial",
        "low/dial",
        "mid/dial",
        "high/dial",
        "glue/dial",
        "drive/dial",
        "rest-dial",
    ];

    let slots: Vec<String> = (1..=4)
        .flat_map(|slot| DIALS.map(|dial| format!("band/front/master/body/fx/slot-{slot}/{dial}")))
        .collect();
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let expected = match layout {
            DeckLayout::Single => SINGLE_HOSTED_CLAIMS.as_slice(),
            DeckLayout::Dual => DUAL_HOSTED_CLAIMS.as_slice(),
        };
        let mut expected = expected.to_vec();
        let mut rack = Vec::new();
        if layout == DeckLayout::Dual {
            for deck in layout.letters() {
                rack.push((format!("mixer/{deck}/filter"), "bipolar"));
                for slot in 0..4 {
                    rack.push((format!("mixer/fx{slot}/{deck}"), "bipolar"));
                }
            }
            for (slot, count) in [3, 3, 4, 4].into_iter().enumerate() {
                for index in 0..count {
                    rack.push((format!("mixer/dock{slot}/p{index}/knob"), "knob"));
                }
            }
            expected.extend(rack.iter().map(|(path, kind)| (path.as_str(), *kind)));
        }
        expected.extend(slots.iter().map(|path| (path.as_str(), "knob")));
        expected.sort_unstable();
        assert_eq!(
            hosted_engine_claims(&ui),
            expected,
            "{layout:?}: the engine-claimed descriptor inventory changed; unported controls, \
             passive controls, and containers are intentionally absent"
        );
    }
}

fn settle(
    ui: &CompiledUi,
    view: &mut ViewState,
    path: &str,
    action: ControlAction,
) -> Option<UiEvent> {
    let reads = BandReads {
        bands: None,
        seen: RefCell::default(),
    };
    let published = Published::Gesture {
        action,
        path: path.to_owned(),
    };
    ui.views().settle(published, &reads, view)
}

#[kithara::test]
fn a_secondary_press_opens_the_eq_menu_of_its_own_strip_and_a_mode_row_shuts_it() {
    let ui = dual_ui();
    let mut zones = Vec::new();
    each_node(&ui, &mut |node| {
        let ExpandedNode::Column {
            id: Some(id),
            context: Some(zone),
            ..
        } = node
        else {
            return;
        };
        if ui.resolve(*id) == "eq" {
            zones.push((zone.menu.clone(), zone.with.get("deck").cloned()));
        }
    });
    zones.sort();
    assert_eq!(
        zones,
        [
            ("eq".to_owned(), Some("a".to_owned())),
            ("eq".to_owned(), Some("b".to_owned())),
        ]
    );
    let paths = control_paths(&ui);
    for letter in ["a", "b"] {
        for name in ["eq-menu-anchor", "eq-3", "eq-4"] {
            let gone = format!("mixer/{letter}/{name}");
            assert!(!paths.contains(&gone.as_str()), "obsolete control `{gone}`");
        }
    }
}

#[kithara::test(timeout(Long))]
fn eq_banks_stack_their_knobs_from_high_to_low() {
    let ui = dual_ui();
    let paths = control_paths(&ui);
    for letter in ["a", "b"] {
        let order: Vec<&str> = strip_controls(&paths, letter)
            .into_iter()
            .filter(|name| EQ_KNOBS.contains(name))
            .collect();
        assert_eq!(order, EQ_KNOBS);
    }
}

#[kithara::test]
fn every_eq_bank_centers_its_knobs() {
    let ui = dual_ui();
    let mut centered = 0;
    each_node(&ui, &mut |node| {
        let ExpandedNode::Column {
            id: Some(id),
            align,
            ..
        } = node
        else {
            return;
        };
        if matches!(
            ui.resolve(*id).rsplit('/').next(),
            Some("eq-3-knobs" | "eq-4-knobs")
        ) {
            assert_eq!(*align, TextAlign::Center);
            centered += 1;
        }
    });
    assert_eq!(centered, 4, "two banks on each of two decks");
}

#[kithara::test]
fn the_app_hides_controls_outside_the_supported_playback_contract() {
    let ui = dual_ui();
    let paths = control_paths(&ui);
    for path in [
        "deck-a/time",
        "deck-b/time",
        "mixer/a/mute",
        "mixer/b/mute",
        "mixer/master",
    ] {
        assert!(!paths.contains(&path), "unexpected control `{path}`");
    }
}

#[kithara::test]
fn every_keylock_chip_binds_to_its_deck() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        for letter in layout.letters() {
            let keylock = format!("deck-{letter}/keylock");
            let path = format!("{keylock}/chip/toggle");
            for (at, id) in [
                (path.clone(), "toggle_lock"),
                (format!("{keylock}/up"), "transpose_up"),
                (format!("{keylock}/down"), "transpose_down"),
            ] {
                let key = format!("deck.key.{id}@deck={letter}");
                assert!(
                    pressables(&ui).contains(&(at.as_str(), key.as_str())),
                    "{layout:?}: `{at}` writes {key}"
                );
            }
            let reset = settle(
                &ui,
                &mut ViewState::default(),
                &path,
                ControlAction::DoubleActivate,
            );
            assert_eq!(
                reset,
                Some(UiEvent::Write {
                    key: format!("deck.key.transpose_reset@deck={letter}"),
                    value: WriteValue::Trigger,
                }),
                "{layout:?}: a double click on `{path}` resets its deck's transpose"
            );
            let mut lights = Vec::new();
            each_node(&ui, &mut |node| {
                if let ExpandedNode::Pressable {
                    path: at, child, ..
                } = node
                    && ui.resolve(*at) == path
                {
                    each_expanded(child, &mut |inner| {
                        if let ExpandedNode::Row {
                            active: Some(active),
                            ..
                        } = inner
                        {
                            lights.push(ui.resolve(active.key));
                        }
                    });
                }
            });
            let locked = format!("deck.key.locked@deck={letter}");
            assert_eq!(
                lights,
                [locked.as_str()],
                "{layout:?}: `{path}` lights from its deck"
            );
            let hidden = format!("deck.key.lock_hidden@deck={letter}");
            let guarded = [
                "down",
                "down-icon",
                "chip/toggle",
                "chip/icon",
                "chip/key",
                "chip/readout",
                "up",
                "up-icon",
            ]
            .map(|at| format!("{keylock}/{at}"));
            assert_eq!(
                guarded_by(&ui, &hidden),
                guarded,
                "{layout:?}: `{hidden}` hides the key lock alone"
            );
        }
    }
}

#[kithara::test]
fn tempo_and_volume_controls_bind_to_the_deck_they_address() {
    let ui = dual_ui();
    let controls = controls(&ui);
    for letter in ["a", "b"] {
        for (want, endpoint) in [
            (format!("deck-{letter}/tempo"), "deck.tempo.rate"),
            (format!("mixer/{letter}/volume"), "mixer.fader"),
        ] {
            let (_, keys) = controls
                .iter()
                .find(|(path, _)| **path == want)
                .unwrap_or_else(|| panic!("missing control `{want}`"));
            let binding = format!("{endpoint}@deck={letter}");
            assert!(
                keys.contains(&binding.as_str()),
                "`{want}` must bind `{binding}`, got {keys:?}"
            );
        }
    }
}

#[kithara::test]
fn the_hosted_deck_tempo_surface_remains_on_iced() {
    let ui = dual_ui();
    let mut writers: Vec<&str> = controls(&ui)
        .into_iter()
        .filter(|(_, keys)| keys.iter().any(|key| key.starts_with("deck.tempo.rate@")))
        .map(|(path, _)| path)
        .collect();
    writers.sort_unstable();

    assert_eq!(writers, ["deck-a/tempo", "deck-b/tempo"]);

    let surfaces = surfaces(&ui);
    for letter in ["a", "b"] {
        let path = format!("deck-{letter}/tempo");
        let key = format!("deck.tempo.rate@deck={letter}");
        assert!(
            surfaces.contains(&(path.as_str(), key.as_str())),
            "hosted deck {letter} must keep its still-iced tempo wheel surface, got {surfaces:?}"
        );
    }
}

#[kithara::test]
fn the_deck_transport_carries_the_zoom_pair() {
    let ui = dual_ui();
    let controls = controls(&ui);
    for letter in ["a", "b"] {
        for (name, endpoint) in [
            ("zoom-out", "deck.view.zoom_out"),
            ("zoom-in", "deck.view.zoom_in"),
        ] {
            let want = format!("deck-{letter}/{name}");
            let (_, keys) = controls
                .iter()
                .find(|(path, _)| **path == want)
                .unwrap_or_else(|| panic!("missing control `{want}`"));
            let binding = format!("{endpoint}@deck={letter}");
            assert!(
                keys.contains(&binding.as_str()),
                "`{want}` must bind `{binding}`, got {keys:?}"
            );
        }
    }
}

#[kithara::test]
fn a_layout_addresses_only_the_decks_it_lays_out() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let paths = control_paths(&ui);
        let shown = ["a", "b"].into_iter().take(layout.letters().len());

        for letter in shown {
            for path in [
                format!("deck-{letter}/wave"),
                format!("overview/{letter}/wave"),
                format!("band/front/ov/{letter}/wave"),
            ] {
                assert!(paths.contains(&path.as_str()), "{layout:?}: missing {path}");
            }
        }

        if layout == DeckLayout::Dual {
            for letter in layout.letters() {
                let path = format!("mixer/{letter}/volume");
                assert!(paths.contains(&path.as_str()), "{layout:?}: missing {path}");
            }
        }

        for letter in ["a", "b"].into_iter().skip(layout.letters().len()) {
            let hidden = [
                format!("deck-{letter}/"),
                format!("overview/{letter}/"),
                format!("band/front/ov/{letter}/"),
                format!("mixer/{letter}/"),
            ];
            assert!(
                !paths
                    .iter()
                    .any(|path| hidden.iter().any(|prefix| path.starts_with(prefix))),
                "{layout:?}: still addresses deck {letter}: {paths:?}",
            );
        }
    }
}

#[kithara::test]
fn every_laid_out_deck_takes_dropped_tracks() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let targets = drop_targets(&ui);

        assert_eq!(
            targets.len(),
            layout.letters().len(),
            "{layout:?}: {targets:?}"
        );

        for letter in ["a", "b"].into_iter().take(layout.letters().len()) {
            let want = (
                format!("deck-{letter}"),
                vec![format!("deck.queue.load@deck={letter}")],
            );
            assert!(
                targets
                    .iter()
                    .any(|(instance, keys)| *instance == want.0 && *keys == want.1),
                "{layout:?}: deck {letter} must take drops, got {targets:?}",
            );
        }
    }
}

struct DeckLetter {
    path: InternId,
    crossfader_side: Option<&'static str>,
    deck: &'static str,
    active: Option<InternId>,
    active_is_telemetry: bool,
    master: Option<InternId>,
}

fn deck_id(deck: Deck) -> &'static str {
    match deck {
        Deck::A => "a",
        Deck::B => "b",
        Deck::C => "c",
        Deck::D => "d",
        _ => panic!("a deck tag names A, B, C, or D"),
    }
}

fn binding_ends(binding: &Option<Binding>) -> (bool, Option<InternId>) {
    binding.as_ref().map_or((false, None), |binding| {
        (
            matches!(binding.kind, BindingKind::Telemetry),
            Some(binding.key),
        )
    })
}

fn deck_letters(ui: &CompiledUi) -> Vec<DeckLetter> {
    let mut letters = Vec::new();
    each_node(ui, &mut |node| match node {
        ExpandedNode::Control {
            path,
            spec:
                ControlSpec::DeckTag {
                    deck,
                    master,
                    active,
                },
            ..
        } => {
            let (active_is_telemetry, active) = binding_ends(active);
            letters.push(DeckLetter {
                path: *path,
                crossfader_side: None,
                deck: deck_id(*deck),
                active,
                active_is_telemetry,
                master: binding_ends(master).1,
            });
        }
        ExpandedNode::Control {
            path,
            spec: ControlSpec::Crossfader { left, right, .. },
            ..
        } => {
            for (side, spec) in [("left", left.as_ref()), ("right", right.as_ref())] {
                let Some(spec) = spec else {
                    continue;
                };
                let (active_is_telemetry, active) = binding_ends(&spec.active);
                letters.push(DeckLetter {
                    path: *path,
                    crossfader_side: Some(side),
                    deck: deck_id(spec.deck),
                    active,
                    active_is_telemetry,
                    master: binding_ends(&spec.master).1,
                });
            }
        }
        _ => {}
    });
    letters
}

fn letter_place(ui: &CompiledUi, letter: &DeckLetter) -> String {
    let path = ui.resolve(letter.path);
    letter
        .crossfader_side
        .map_or_else(|| path.to_owned(), |side| format!("{path}/{side}"))
}

fn deck_named_by(path: &str) -> Option<&str> {
    path.split('/').find_map(|segment| {
        if matches!(segment, "a" | "b" | "c" | "d") {
            return Some(segment);
        }
        segment
            .strip_prefix("deck-")
            .filter(|rest| matches!(*rest, "a" | "b" | "c" | "d"))
    })
}

fn strip_deck(path: &str) -> Option<&str> {
    let mut parts = path.split('/');
    if parts.next() != Some("mixer") {
        return None;
    }
    parts.next().filter(|segment| matches!(*segment, "a" | "b"))
}

fn note_deck(slot: &mut Option<&'static str>, deck: &'static str, place: &str) {
    if let Some(previous) = *slot {
        assert_eq!(previous, deck, "`{place}` names deck {deck}");
    } else {
        *slot = Some(deck);
    }
}

fn assert_deck_letters(ui: &CompiledUi, layout: DeckLayout) {
    let running = match layout {
        DeckLayout::Single => ["a"].as_slice(),
        DeckLayout::Dual => ["a", "b"].as_slice(),
    };
    let mut tags = 0_usize;
    let mut left = None;
    let mut right = None;
    let mut strips = [None, None];
    for letter in deck_letters(ui) {
        let place = letter_place(ui, &letter);
        assert!(
            running.contains(&letter.deck),
            "{layout:?}: `{place}` names deck {} which this layout does not run",
            letter.deck
        );
        let want = format!("deck.playback.playing@deck={}", letter.deck);
        assert!(
            letter.active_is_telemetry,
            "{layout:?}: `{place}` reads `{want}` as telemetry"
        );
        assert_eq!(
            letter.active.map(|key| ui.resolve(key)),
            Some(want.as_str()),
            "{layout:?}: `{place}`"
        );
        assert_eq!(
            letter.master.map(|key| ui.resolve(key)),
            None,
            "{layout:?}: `{place}` binds no tempo master"
        );
        match letter.crossfader_side {
            None => {
                tags += 1;
                if let Some(named) = deck_named_by(&place) {
                    assert_eq!(
                        letter.deck, named,
                        "{layout:?}: deck {} tag at `{place}` does not name that deck",
                        letter.deck
                    );
                }
                if let Some(strip) = strip_deck(&place) {
                    let slot = if strip == "a" {
                        &mut strips[0]
                    } else {
                        &mut strips[1]
                    };
                    note_deck(slot, letter.deck, &place);
                }
            }
            Some(side) => {
                let slot = match side {
                    "left" => &mut left,
                    "right" => &mut right,
                    _ => panic!("`{place}` is a crossfader side"),
                };
                note_deck(slot, letter.deck, &place);
            }
        }
    }
    assert!(tags > 0, "{layout:?}: no deck tag");
    if layout == DeckLayout::Dual {
        assert_eq!(
            (left, right),
            (Some("a"), Some("b")),
            "{layout:?}: the crossfader's left side names deck a and its right side names deck b"
        );
        assert_eq!(
            (left, right),
            (strips[0], strips[1]),
            "{layout:?}: the crossfader sides name the decks the strips under mixer/a and mixer/b name"
        );
    }
}

struct PublishedDecks {
    state: Kithara,
    inbox: mpsc::UnboundedReceiver<Envelope>,
    _runtime: Runtime,
}

fn deck_snapshot(letter: &'static str, index: usize, playing: bool) -> DeckSnapshot {
    let mut shown = UiState::empty();
    shown.playing = playing;
    DeckSnapshot::builder()
        .id(BeatGridId::allocate().expect("a fixture deck id fits in the identity space"))
        .letter(letter)
        .strip(MixStrip::new(index, 2))
        .eq_bands(vec![GainDb::default(); EqMode::default().bands().len()])
        .tempo(TempoPercent::DEFAULT)
        .settings(TrackSettings::default())
        .state(&shown)
        .build()
}

fn published_decks(deck_a_playing: bool, deck_b_playing: bool) -> PublishedDecks {
    let runtime = test_fixture::runtime();
    let config = test_fixture::config(runtime.handle());
    let mut snapshot = EngineSnapshot::unpublished();
    snapshot.decks = [("a", deck_a_playing), ("b", deck_b_playing)]
        .into_iter()
        .enumerate()
        .map(|(index, (letter, playing))| deck_snapshot(letter, index, playing))
        .collect();
    let snapshots = Arc::new(ArcSwap::from_pointee(snapshot));
    let (commands, inbox) = mpsc::unbounded_channel();
    let boot = test_fixture::boot(
        runtime.handle(),
        &config,
        snapshots,
        commands,
        Vec::new(),
        test_fixture::bare_settings(),
    );
    PublishedDecks {
        state: Kithara::mounted(boot, Id::unique()),
        inbox,
        _runtime: runtime,
    }
}

fn flag(state: &Kithara, key: &str) -> bool {
    match Walk::new(&ReadRoot::new(state)).get(key) {
        Some(ReadValue::Bool(value)) => value,
        other => panic!("{key} reads {other:?}, not a flag"),
    }
}

#[kithara::test]
fn every_deck_letter_names_its_deck_lights_when_that_deck_plays_and_binds_no_master() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).expect("the shipped layout compiles");
        assert_deck_letters(&ui, layout);
    }
}

#[kithara::test]
fn loading_a_track_on_another_deck_moves_focus_and_no_tag_follows_it() {
    let mut decks = published_decks(false, false);
    assert_eq!(decks.state.ui.cache.layout(), DeckLayout::Dual);
    assert!(flag(&decks.state, "deck.focused@deck=a"));
    assert!(!flag(&decks.state, "deck.focused@deck=b"));
    let deck_b = decks
        .state
        .snapshot
        .lettered("b")
        .map(|deck| deck.id)
        .expect("the published snapshot holds deck b");

    let answer = translate(
        &mut decks.state,
        UiEvent::Write {
            key: "deck.queue.load@deck=b".to_owned(),
            value: WriteValue::Record(test_fixture::dragged("https://example.com/dropped.mp3")),
        },
    );

    assert!(
        answer.is_none(),
        "the load is carried out on the write path: {answer:?}"
    );
    assert!(!flag(&decks.state, "deck.focused@deck=a"));
    assert!(flag(&decks.state, "deck.focused@deck=b"));
    let loaded = decks.inbox.try_recv();
    assert!(
        matches!(
            &loaded,
            Ok(Envelope {
                command: Command::LoadOntoDeck { deck, .. },
                ..
            }) if *deck == deck_b
        ),
        "the load write reaches the engine for deck b: {loaded:?}"
    );

    let ui = compile_ui(DeckLayout::Dual).expect("the dual layout compiles");
    let letters = deck_letters(&ui);
    assert!(
        letters
            .iter()
            .any(|letter| letter.crossfader_side.is_none()),
        "the dual layout has a deck tag"
    );
    assert!(
        letters
            .iter()
            .any(|letter| letter.crossfader_side.is_some()),
        "the dual layout has a crossfader side"
    );
    for letter in &letters {
        let place = letter_place(&ui, letter);
        assert_eq!(
            letter.master.map(|key| ui.resolve(key)),
            None,
            "`{place}` binds no tempo master, so the focus change leaves it"
        );
    }
}

#[kithara::test]
fn a_deck_that_sounds_lights_every_tag_and_side_that_names_it() {
    let decks = published_decks(true, false);
    assert!(flag(&decks.state, "deck.playback.playing@deck=a"));
    assert!(!flag(&decks.state, "deck.playback.playing@deck=b"));

    let ui = compile_ui(DeckLayout::Dual).expect("the dual layout compiles");
    let mut tags = [0_usize, 0];
    let mut sides = [0_usize, 0];
    for letter in deck_letters(&ui) {
        let place = letter_place(&ui, &letter);
        let want = format!("deck.playback.playing@deck={}", letter.deck);
        assert_eq!(
            letter.active.map(|key| ui.resolve(key)),
            Some(want.as_str()),
            "`{place}` binds the playing flag of the deck it names"
        );
        let index = match letter.deck {
            "a" => 0,
            "b" => 1,
            other => panic!("`{place}` names deck {other}"),
        };
        match letter.crossfader_side {
            None => tags[index] += 1,
            Some(_) => sides[index] += 1,
        }
    }
    assert!(tags[0] > 0 && tags[1] > 0, "each deck has a tag: {tags:?}");
    assert!(
        sides[0] > 0 && sides[1] > 0,
        "each deck has a crossfader side: {sides:?}"
    );
}

fn pressables(ui: &CompiledUi) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    each_node(ui, &mut |node| {
        if let ExpandedNode::Pressable { path, press, .. } = node {
            out.push((ui.resolve(*path), ui.resolve(press.key)));
        }
    });
    out
}

fn guarded_by<'a>(ui: &'a CompiledUi, key: &str) -> Vec<&'a str> {
    fn walk<'a>(
        node: &'a ExpandedNode,
        ui: &'a CompiledUi,
        key: &str,
        guarded: bool,
        out: &mut Vec<&'a str>,
    ) {
        match node {
            ExpandedNode::Optional { block, child } => {
                let guarded = guarded || ui.resolve(block.hidden.key).starts_with(key);
                walk(child, ui, key, guarded, out);
            }
            ExpandedNode::Pressable { path, child, .. } => {
                if guarded {
                    out.push(ui.resolve(*path));
                }
                walk(child, ui, key, guarded, out);
            }
            ExpandedNode::Control { path, .. } => {
                if guarded {
                    out.push(ui.resolve(*path));
                }
            }
            ExpandedNode::Row { children, .. }
            | ExpandedNode::Column { children, .. }
            | ExpandedNode::Slot { children, .. }
            | ExpandedNode::Stage { children, .. } => {
                for child in children {
                    walk(child, ui, key, guarded, out);
                }
            }
            ExpandedNode::Reveal { child, .. } | ExpandedNode::Scroll { child, .. } => {
                walk(child, ui, key, guarded, out);
            }
            ExpandedNode::Adaptive { base, steps, .. } => {
                walk(base, ui, key, guarded, out);
                for (_, branch) in steps {
                    walk(branch, ui, key, guarded, out);
                }
            }
            ExpandedNode::Popover {
                anchor, content, ..
            } => {
                walk(anchor, ui, key, guarded, out);
                walk(content, ui, key, guarded, out);
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    for_each_compiled(&ui.root, |node| {
        if let CompiledNode::Module { root, .. } = node {
            walk(root, ui, key, false, &mut out);
        }
    });
    out
}

fn optional_modules<'a>(ui: &'a CompiledUi, key: &str) -> Vec<(&'a str, &'a str)> {
    fn walk<'a>(
        node: &'a CompiledNode,
        ui: &'a CompiledUi,
        key: &str,
        guard: Option<&'a str>,
        out: &mut Vec<(&'a str, &'a str)>,
    ) {
        match node {
            CompiledNode::Split { children, .. } => {
                for cell in children {
                    walk(&cell.node, ui, key, guard, out);
                }
            }
            CompiledNode::Adaptive { base, steps, .. } => {
                walk(base, ui, key, guard, out);
                for (_, branch) in steps {
                    walk(branch, ui, key, guard, out);
                }
            }
            CompiledNode::Optional { block, child } => {
                let bound = ui.resolve(block.hidden.key);
                let guard = if bound.starts_with(key) {
                    Some(bound)
                } else {
                    guard
                };
                walk(child, ui, key, guard, out);
            }
            CompiledNode::Module { instance, .. } => {
                if let Some(bound) = guard {
                    out.push((ui.resolve(*instance), bound));
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    walk(&ui.root, ui, key, None, &mut out);
    out
}

#[kithara::test]
fn every_module_cell_switches_the_pane_it_names() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let pressed = pressables(&ui);

        assert!(
            pressed.contains(&("bar/menu/modules-head", "bar/group-mod")),
            "{layout:?}: the modules group must expand from its own head",
        );
        let controls = controls(&ui);
        assert!(
            controls.contains(&("bar/menu/windows-head-count", vec!["ui.window.count"])),
            "{layout:?}: the section over the groups must count the windows",
        );
        for (path, key) in [
            ("bar/menu/window-1/title", "ui.window.title@window=1"),
            ("bar/menu/window-1/caption", "ui.window.caption@window=1"),
        ] {
            assert!(
                controls.contains(&(path, vec![key])),
                "{layout:?}: `{path}` must state the window through `{key}`",
            );
        }
        for module in Modules::ALL {
            let path = format!("bar/menu/module-{module}/cell");
            let key = format!("ui.module.toggle@module={module}");
            assert!(
                pressed.contains(&(path.as_str(), key.as_str())),
                "{layout:?}: `{path}` must toggle `{key}`, got {pressed:?}",
            );
        }

        let guarded = guarded_by(&ui, "ui.module.hidden");
        assert!(
            guarded.contains(&"bar/cpu-bar") && guarded.contains(&"bar/cpu-value"),
            "{layout:?}: the CPU readout must leave the bar with its cell, got {guarded:?}",
        );

        let panes = optional_modules(&ui, "ui.module.hidden");
        for (instance, module) in [
            ("overview", "ov"),
            ("band", "master"),
            ("mixer", "mix"),
            ("library", "lib"),
        ] {
            if layout == DeckLayout::Single && module == "mix" {
                assert!(panes.iter().all(|(instance, _)| *instance != "mixer"));
                continue;
            }
            let key = format!("ui.module.hidden@module={module}");
            assert!(
                panes.contains(&(instance, key.as_str())),
                "{layout:?}: pane `{instance}` must hide on `{key}`, got {panes:?}",
            );
        }
    }
}

#[kithara::test]
fn every_air_control_hides_with_the_packager() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let guarded = guarded_by(&ui, "broadcast.hidden");

        assert!(
            guarded.contains(&"bar/menu/cast"),
            "{layout:?}: `bar/menu/cast` must hide with the packager, guarded: {guarded:?}",
        );
        assert!(
            !guarded.contains(&"bar/rec"),
            "{layout:?}: bar REC must stay when the packager is absent, guarded: {guarded:?}",
        );
    }
}

#[kithara::test]
fn the_add_folder_row_hides_without_a_folder_picker() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let guarded = guarded_by(&ui, "library.add_folder.hidden");

        assert!(
            guarded.contains(&"bar/menu/add-folder"),
            "{layout:?}: Add folder must hide with the folder picker, guarded: {guarded:?}",
        );
    }
}

#[kithara::test]
fn every_window_control_hides_with_the_chrome() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let mut windows = Vec::new();
        each_node(&ui, &mut |node| {
            if let ExpandedNode::Control {
                path,
                spec: ControlSpec::WindowControls { .. },
                ..
            } = node
            {
                windows.push(ui.resolve(*path));
            }
        });
        windows.sort_unstable();
        windows.dedup();
        assert_eq!(windows, ["bar/window", "micro-bar/window"], "{layout:?}");

        let guarded = guarded_by(&ui, "ui.window.chrome_hidden@window=1");
        for path in windows {
            assert!(
                guarded.contains(&path),
                "{layout:?}: `{path}` must hide with the chrome, guarded: {guarded:?}",
            );
        }
    }
}

#[kithara::test]
fn the_bar_carries_the_app_menu() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let pressed = pressables(&ui);

        for (path, open, opened) in [
            ("bar/menu/burger", ViewSet::Off, true),
            ("bar/menu/burger", ViewSet::On, false),
            ("bar/menu/header-close", ViewSet::On, false),
            ("bar/menu/pop", ViewSet::On, false),
        ] {
            let mut view = ViewState::new();
            view.set("bar/menu", open);
            let host = settle(&ui, &mut view, path, ControlAction::Activate);
            assert_eq!(
                (host, view.flag("bar/menu")),
                (None, opened),
                "{layout:?}: `{path}` must turn the menu's own state",
            );
        }

        for (path, key) in [
            ("bar/menu/layouts-head", "bar/group-lay"),
            ("bar/menu/layout-1/apply", "ui.layout.apply@layout=1"),
            ("bar/menu/layout-2/apply", "ui.layout.apply@layout=2"),
            ("bar/menu/full-screen", "ui.window.toggle_full_screen"),
            ("bar/menu/cast", "broadcast.toggle"),
        ] {
            assert!(
                pressed.contains(&(path, key)),
                "{layout:?}: `{path}` must press `{key}`, got {pressed:?}",
            );
        }
    }
}

#[kithara::test]
fn a_write_from_inside_the_app_menu_leaves_it_open() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();

        for (path, key) in [
            ("bar/menu/module-ov/cell", "ui.module.toggle@module=ov"),
            ("bar/menu/module-cpu/cell", "ui.module.toggle@module=cpu"),
            ("bar/menu/layout-2/apply", "ui.layout.apply@layout=2"),
            ("bar/menu/full-screen", "ui.window.toggle_full_screen"),
            ("bar/menu/cast", "broadcast.toggle"),
        ] {
            let mut view = ViewState::new();
            view.set("bar/menu", ViewSet::On);
            let host = settle(&ui, &mut view, path, ControlAction::Activate);
            assert_eq!(
                host,
                Some(UiEvent::Write {
                    key: key.to_owned(),
                    value: WriteValue::Trigger,
                }),
                "{layout:?}: `{path}` must deliver `{key}`",
            );
            assert!(
                view.flag("bar/menu"),
                "{layout:?}: `{path}` must leave the menu open",
            );
        }
    }
}

#[kithara::test]
fn the_layouts_head_opens_and_folds_the_layouts_block() {
    let ui = dual_ui();
    let reads = BandReads {
        bands: None,
        seen: RefCell::default(),
    };
    let hidden = |view: &ViewState| {
        let mut hidden = None;
        each_node(&ui, &mut |node| {
            if let ExpandedNode::Optional { block, .. } = node
                && ui.resolve(block.path) == "bar/menu/layouts-block"
            {
                let ctx = Ctx::new(&ui, &reads, view, builtin::skin_doc(), Clock::default());
                hidden = Some(ctx.flag(Some(&block.hidden)));
            }
        });
        hidden.unwrap_or_else(|| panic!("the app menu lays out its layouts block"))
    };
    let mut view = ViewState::new();
    assert!(hidden(&view), "the layouts group starts folded");

    let opened = settle(
        &ui,
        &mut view,
        "bar/menu/layouts-head",
        ControlAction::Activate,
    );
    assert_eq!(opened, None);
    assert!(!hidden(&view), "a press on its head opens the group");

    let folded = settle(
        &ui,
        &mut view,
        "bar/menu/layouts-head",
        ControlAction::Activate,
    );
    assert_eq!(folded, None);
    assert!(hidden(&view), "a second press folds it again");
}

#[kithara::test]
fn each_deck_toggles_its_own_signal_path_popover() {
    let pkg = test_fixture::package(None).expect("embedded package");
    for layout in LAYOUTS {
        let (ui, mut view) = (compile_package(&pkg, layout).expect("ui"), ViewState::new());
        for &l in layout.letters() {
            let cell = format!("deck-{l}/signal-path/cell");
            let flag = format!("deck-{l}/signal-path");
            assert!(pressables(&ui).contains(&(cell.as_str(), flag.as_str())));
            assert_eq!(settle(&ui, &mut view, &cell, ControlAction::Activate), None);
            assert!(view.flag(&flag));
            for &o in layout.letters() {
                assert!(o == l || !view.flag(&format!("deck-{o}/signal-path")));
            }
            assert_eq!(settle(&ui, &mut view, &cell, ControlAction::Activate), None);
            assert!(!view.flag(&flag));
        }
    }
    let title = pkg.text().get("deck.signal_path.title");
    assert_eq!(title, Some("SIGNAL PATH"));
}

#[kithara::test]
fn each_deck_picks_its_own_stream_quality() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let letters = ["a", "b"].into_iter().take(layout.letters().len());

        for letter in letters {
            let cell = format!("deck-{letter}/stream/cell");
            let auto = format!("deck-{letter}/stream/auto/pick");
            let rung = format!("deck-{letter}/stream/variant-0/pick");
            let pressed = pressables(&ui);

            assert!(
                pressed.contains(&(cell.as_str(), format!("deck-{letter}/quality").as_str())),
                "{layout:?}: the cell of deck {letter} must toggle its own menu",
            );

            for (path, variant) in [(&auto, "auto"), (&rung, "0")] {
                assert!(
                    pressed.contains(&(
                        path.as_str(),
                        format!("deck.stream.select_variant@deck={letter},variant={variant}")
                            .as_str()
                    )),
                    "{layout:?}: `{path}` must pick rung `{variant}` on deck {letter}",
                );
            }
        }
    }
}

#[kithara::test]
fn a_quality_choice_shuts_the_menu_it_was_picked_from() {
    let ui = dual_ui();

    for (row, variant) in [("auto", "auto"), ("variant-0", "0")] {
        let mut view = ViewState::new();
        view.set("deck-a/quality", ViewSet::On);
        view.set("deck-b/quality", ViewSet::On);
        let host = settle(
            &ui,
            &mut view,
            &format!("deck-a/stream/{row}/pick"),
            ControlAction::Activate,
        );
        assert_eq!(
            host,
            Some(UiEvent::Write {
                key: format!("deck.stream.select_variant@deck=a,variant={variant}"),
                value: WriteValue::Trigger,
            }),
        );
        assert!(!view.flag("deck-a/quality"), "`{row}` shuts its own menu");
        assert!(view.flag("deck-b/quality"), "`{row}` leaves deck B's open");
    }
}

#[kithara::test]
fn the_shipped_package_compiles_from_disk() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/ui");
    let package =
        test_fixture::package(Some(&root)).expect("the shipped package must load from disk");
    let runtime = test_fixture::runtime();
    drop(
        AppUi::new(
            package,
            &crate::gui::menu::prepared(&UiConfig::default()),
            runtime.handle().clone(),
        )
        .expect("the shipped package must compile from disk"),
    );
}

#[kithara::test]
fn the_shipped_ui_compiles_with_a_quarter_of_the_arena_in_reserve() {
    let runtime = test_fixture::runtime();
    let mut config = test_fixture::config(runtime.handle());
    config.ui.max_arena_bytes -= config.ui.max_arena_bytes / 4;
    let snapshots = Arc::new(ArcSwap::from_pointee(EngineSnapshot::unpublished()));
    let (commands, inbox) = mpsc::unbounded_channel();
    drop(test_fixture::boot(
        runtime.handle(),
        &config,
        snapshots,
        commands,
        Vec::new(),
        test_fixture::bare_settings(),
    ));
    drop(inbox);
}

#[kithara::test]
fn settings_size_window_minimum_holds_the_modal_in_every_layout() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/ui");
    let package =
        test_fixture::package(Some(&root)).expect("the shipped package must load from disk");
    let runtime = test_fixture::runtime();
    let ui = AppUi::new(
        package,
        &crate::gui::menu::prepared(&UiConfig::default()),
        runtime.handle().clone(),
    )
    .expect("the shipped package must compile from disk");
    let min = ui.window_min();

    assert!(
        min.width >= 408.0,
        "window min width must be at least 408 px, got {}",
        min.width
    );
    assert!(
        min.height >= 368.0,
        "window min height must be at least 368 px, got {}",
        min.height
    );
}

#[kithara::test]
fn the_source_additions_list_exactly_the_registered_sources() {
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/ui");
    for root in [None, Some(shipped.as_path())] {
        for with_probe in [true, false] {
            let mut registered = vec![StartupSource::registered(Vec::new())];
            if with_probe {
                registered.push(Probe::registered("menu.module.library").0);
            }
            let (package, _) = test_fixture::mount(root, registered).expect("the sources mount");
            for layout in LAYOUTS {
                let ui = compile_package(&package, layout).expect("the mounted pages compile");
                let controls = controls(&ui);
                for (source, registered) in [("startup", true), (Probe::ID, with_probe)] {
                    let scoped = format!("@source={source}");
                    let bound: Vec<&str> = controls
                        .iter()
                        .filter(|(_, keys)| keys.iter().any(|key| key.ends_with(&scoped)))
                        .map(|(path, _)| *path)
                        .collect();
                    if registered {
                        assert!(
                            !bound.is_empty(),
                            "{root:?} {layout:?}: `{source}` must draw its page",
                        );
                    } else {
                        assert!(
                            bound.is_empty(),
                            "{root:?} {layout:?}: unregistered `{source}` is bound at {bound:?}",
                        );
                    }
                }
            }
        }
    }
}

#[kithara::test]
fn a_fill_of_a_collection_no_slot_shows_fails_loading_the_package() {
    let page = SourcePage {
        id: "probe",
        endpoints: Vec::new(),
        texts: Vec::new(),
    };
    let registration = Registration::new(page, |_| {
        Err(UiDocError::NotFound {
            origin: SourceUri("probe".to_owned()),
            rel: String::new(),
        })
    })
    .fill(
        "app-library/missing",
        FillDocument::Path("modules/library/source-page.kmodule.ron".to_owned()),
    );

    let Err(error) = test_fixture::mount(
        None,
        vec![StartupSource::registered(Vec::new()), registration],
    ) else {
        panic!("a fill of a collection no slot shows must fail loading");
    };

    let message = error.to_string();
    assert!(
        message.contains("app-library/missing") && message.contains("probe"),
        "the error names the address and the plugin: {message}"
    );
}

#[kithara::test]
fn a_write_the_screen_does_not_declare_is_named() {
    let ui = compile_ui(DeckLayout::Dual).expect("the shipped screen must compile");
    let origin = SourceUri("app.klayout.ron".to_owned());

    let error = ui
        .require_writes(
            &[
                "deck.transport.toggle_play@deck=a",
                "deck.transport.eject@deck=a",
            ],
            &origin,
        )
        .expect_err("a screen declaring no eject write must be refused");

    assert!(
        matches!(
            &error,
            UiDocError::MissingWrites { writes, .. } if writes == &["deck.transport.eject@deck=a"]
        ),
        "the refusal must name the write the screen does not declare, not {error}"
    );
}

#[kithara::test]
fn a_package_path_that_was_never_laid_out_leaves_the_built_in_documents_drawing() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/ui-that-was-never-laid-out");
    let package = test_fixture::package(Some(&root)).expect("a package nobody laid out must load");
    let runtime = test_fixture::runtime();
    drop(
        AppUi::new(
            package,
            &crate::gui::menu::prepared(&UiConfig::default()),
            runtime.handle().clone(),
        )
        .expect("a package nobody laid out must leave the build drawing"),
    );
}

#[kithara::test]
fn the_skin_the_manifest_names_is_the_one_the_pages_wear() {
    let root = temp_package(
        r#"(
    schema: "kithara.package",
    version: 1,
    id: "kithara-app",
    contract: 1,
    skin: "kithara-neon.kskin.ron",
    text: "app-en.ktext.ron",
    screens: {
        "deck-dual": "app.klayout.ron",
        "deck-single": "app-single.klayout.ron",
    },
)"#,
    );
    let package =
        test_fixture::package(Some(root.path())).expect("a package naming a skin must load");
    assert_eq!(
        package.skin().document().id.0,
        "kithara-neon",
        "the manifest names the neon skin"
    );
}

#[kithara::test]
fn a_package_naming_no_skin_wears_the_built_in_one() {
    let root = temp_package(
        r#"(
    schema: "kithara.package",
    version: 1,
    id: "kithara-app",
    contract: 1,
    screens: {
        "deck-dual": "app.klayout.ron",
        "deck-single": "app-single.klayout.ron",
    },
)"#,
    );
    let package =
        test_fixture::package(Some(root.path())).expect("a package naming no skin must load");
    assert_eq!(
        package.skin().document().id,
        builtin::skin().document().id,
        "a package naming no skin wears the built-in one"
    );
}

#[kithara::test]
fn a_manifest_on_disk_answers_before_the_one_this_build_embeds() {
    let root = temp_package(
        r#"(
    schema: "kithara.package",
    version: 1,
    id: "kithara-app",
    contract: 1,
    screens: {
        "deck-dual": "app.klayout.ron",
        "deck-solo": "app-single.klayout.ron",
    },
)"#,
    );
    let Err(error) = test_fixture::package(Some(root.path())) else {
        panic!("the disk manifest names no single deck, so this must not compile");
    };
    assert!(
        matches!(&error, UiDocError::MissingRole { role, .. } if role == "deck-single"),
        "the disk manifest must be the one asked for the missing role, got {error}"
    );
}

fn write_manifest(root: &Path, body: &str) {
    std::fs::write(root.join("package.kpackage.ron"), body).expect("the manifest must be written");
}

fn temp_package(body: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("a temporary package root");
    write_manifest(root.path(), body);
    root
}

fn edited_package(edits: &[(&str, Edit)]) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("a temporary package root");
    for (path, edit) in edits {
        let shipped = super::package::embedded()
            .load(None, path)
            .unwrap_or_else(|error| panic!("`{path}` must ship: {error}"))
            .text;
        let edited = edit(&shipped);
        assert_ne!(edited, shipped, "the edit must change `{path}`");
        let file = root.path().join(path);
        std::fs::create_dir_all(file.parent().expect("a document sits in a folder"))
            .expect("the folder must be made");
        std::fs::write(file, edited).expect("the document must be written");
    }
    root
}

fn without_write(text: &str, id: &str) -> String {
    let declared = format!("write: Command(id: \"{id}\"");
    text.lines()
        .filter(|line| !line.contains(&declared))
        .map(|line| format!("{line}\n"))
        .collect()
}

fn compiled_from(root: &Path) -> Result<AppUi, UiDocError> {
    let package = test_fixture::package(Some(root)).expect("the edited package must load");
    AppUi::new(
        package,
        &crate::gui::menu::prepared(&UiConfig::default()),
        test_fixture::runtime().handle().clone(),
    )
}

#[kithara::test]
fn cpu_state_follows_the_packages_reveal_instead_of_a_host_threshold() {
    use super::modules::Visibility;

    let root = edited_package(&[("modules/app-bar.kmodule.ron", |text| {
        text.replace("Reveal(from: 1120.0", "Reveal(from: 1000.0")
    })]);
    let mut app = compiled_from(root.path()).unwrap();
    for layout in LAYOUTS {
        app.cache.set_layout(layout);
        for (width, height, expected) in [
            (999.0, 760.0, Visibility::NoRoom),
            (1000.0, 760.0, Visibility::Shown),
            (1001.0, 760.0, Visibility::Shown),
            (1280.0, 42.0, Visibility::NoRoom),
        ] {
            app.cache.window.set_size(iced::Size::new(width, height));
            assert_eq!(
                app.module_states()[3],
                expected,
                "{layout:?} {width}x{height}"
            );
        }
        app.cache.modules.toggle("cpu");
        app.cache.window.set_size(iced::Size::new(1280.0, 760.0));
        assert_eq!(app.module_states()[3], Visibility::Off);
        app.cache.modules.toggle("cpu");
    }
}

#[kithara::test]
fn a_package_renaming_the_play_control_still_compiles() {
    let root = edited_package(&[("modules/app-deck.kmodule.ron", |text| {
        text.replace("id: \"play\"", "id: \"start\"")
    })]);

    if let Err(error) = compiled_from(root.path()) {
        panic!("a renamed play control keeps the write the app requires: {error}");
    }
}

#[kithara::test]
fn a_package_that_cannot_play_deck_a_is_refused_by_the_write_it_lacks() {
    let root = edited_package(&[
        ("modules/app-deck.kmodule.ron", |text| {
            without_write(text, "deck.transport.toggle_play")
        }),
        ("modules/app-bar-micro.kmodule.ron", |text| {
            without_write(text, "deck.transport.toggle_play")
        }),
    ]);

    let Err(error) = compiled_from(root.path()) else {
        panic!("a screen that cannot start deck A must be refused");
    };
    assert!(
        matches!(
            &error,
            UiDocError::MissingWrites { writes, .. } if writes == &["deck.transport.toggle_play@deck=a"]
        ),
        "the refusal must name the write the screen lacks, not {error}"
    );
}

#[kithara::test]
fn a_package_that_cannot_seek_deck_a_is_refused_by_the_write_it_lacks() {
    let root = edited_package(&[
        ("modules/app-deck.kmodule.ron", |text| {
            without_write(text, "deck.transport.seek_normalized")
        }),
        ("modules/app-bar-micro.kmodule.ron", |text| {
            without_write(text, "deck.transport.seek_normalized")
        }),
        ("modules/deck/overview-row.kmodule.ron", |text| {
            without_write(text, "deck.transport.seek_normalized")
        }),
    ]);

    let Err(error) = compiled_from(root.path()) else {
        panic!("a screen that cannot move deck A's position must be refused");
    };
    assert!(
        matches!(
            &error,
            UiDocError::MissingWrites { writes, .. } if writes == &["deck.transport.seek_normalized@deck=a"]
        ),
        "the refusal must name the write the screen lacks, not {error}"
    );
}

const fn publishes(spec: &ControlSpec) -> bool {
    matches!(
        spec,
        ControlSpec::Button { .. }
            | ControlSpec::NavItem { .. }
            | ControlSpec::TabLarge { .. }
            | ControlSpec::Toggle
            | ControlSpec::Checkbox
            | ControlSpec::Chip { .. }
            | ControlSpec::SettingsButton
            | ControlSpec::Crossfader { .. }
            | ControlSpec::Fader { .. }
            | ControlSpec::Knob { disabled: None, .. }
            | ControlSpec::Vis
            | ControlSpec::VuStereo {
                style: ::kithara::ui::module::VuStereoStyle::Main
            }
            | ControlSpec::VuVertical { .. }
            | ControlSpec::Wave { .. }
            | ControlSpec::Range
            | ControlSpec::Segmented { .. }
            | ControlSpec::ContextBar { .. }
            | ControlSpec::Tree { .. }
            | ControlSpec::Select { .. }
            | ControlSpec::PresetSelector
    )
}

#[kithara::test]
fn every_control_the_studio_draws_declares_the_write_it_makes() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let mut unbound = Vec::new();
        each_node(&ui, &mut |node| {
            if let ExpandedNode::Control {
                path,
                spec,
                write: None,
                ..
            } = node
                && publishes(spec)
            {
                unbound.push(ui.resolve(*path));
            }
        });
        assert!(
            unbound.is_empty(),
            "{layout:?}: these controls publish a gesture no write answers: {unbound:?}"
        );
    }
}

mod answered {
    use std::{
        collections::{BTreeMap, BTreeSet},
        convert::Infallible,
    };

    use ::kithara::{
        host::{
            FxSlotAddress, FxSlotChange, FxSlotEdit, HostSettingsChange, HostSettingsControl,
            OutputDeviceSelection, api::Tempo,
        },
        play::{DeckMixSettings, PitchStep},
        ui::{
            expand::{Binding, BindingKind},
            geom::Pt,
            render::{Scope, WindowCommand},
        },
    };
    use kithara_test_utils::{kithara, off_thread::OffThread};

    use super::*;
    use crate::{
        deck::EqMode,
        engine::{AppCmd, MixCmd, mock},
        gui::{app::Kithara, deck::DeckMsg, message::Message, rig::Rig, ui::events::translate},
        pools::AppQueueControl,
        state::AbrVariant,
    };

    fn host_writes(ui: &CompiledUi) -> BTreeMap<String, WriteValue> {
        let reads = BandReads {
            bands: None,
            seen: RefCell::default(),
        };
        let mut paths: Vec<String> = control_paths(ui).into_iter().map(str::to_owned).collect();
        paths.extend(
            drop_targets(ui)
                .into_iter()
                .map(|(instance, _)| format!("{instance}/drop")),
        );
        each_node(ui, &mut |node| match node {
            ExpandedNode::Control {
                path,
                spec: ControlSpec::Wave { .. },
                ..
            } => paths.push(format!("{}/zoom", ui.resolve(*path))),
            ExpandedNode::Control {
                path,
                spec: ControlSpec::Tree { .. },
                ..
            } => paths.push(format!("{}/toggle", ui.resolve(*path))),
            _ => {}
        });
        let actions = [
            ControlAction::Activate,
            ControlAction::SecondaryActivate,
            ControlAction::DoubleActivate,
            ControlAction::SetScalar(0.5),
            ControlAction::StepScalar(1.0),
            ControlAction::SelectIndex(0),
            ControlAction::Text(String::new()),
            ControlAction::Record(test_fixture::dragged("https://example.com/a.mp3")),
            ControlAction::Place(Pt { x: 0.0, y: 0.0 }),
        ];
        let mut out = BTreeMap::new();
        for path in paths {
            for action in &actions {
                let published = Published::Gesture {
                    action: action.clone(),
                    path: path.clone(),
                };
                if let Some(UiEvent::Write { key, value }) =
                    ui.views().settle(published, &reads, &mut ViewState::new())
                {
                    out.insert(key, value);
                }
            }
        }
        out
    }

    fn tree_writes(ui: &CompiledUi) -> BTreeSet<&str> {
        let mut out = BTreeSet::new();
        let mut note = |binding: &Binding| {
            if !matches!(
                binding.kind,
                BindingKind::View { .. } | BindingKind::Page { .. }
            ) {
                out.insert(ui.resolve(binding.key));
            }
        };
        each_node(ui, &mut |node| match node {
            ExpandedNode::Control {
                write: Some(write), ..
            } => note(write),
            ExpandedNode::Pressable { press, .. } => note(press),
            ExpandedNode::Row {
                surface: Some(surface),
                ..
            }
            | ExpandedNode::Column {
                surface: Some(surface),
                ..
            } => note(&surface.write),
            _ => {}
        });
        out
    }

    fn drawn_tree(state: &Kithara) -> Vec<(u8, String, Option<bool>, bool)> {
        state
            .library
            .tree()
            .into_iter()
            .map(|row| (row.depth, row.label.to_owned(), row.expanded, row.selected))
            .collect()
    }

    fn zoom(state: &mut Kithara, deck: Option<&str>) -> Option<f64> {
        state.ui.cache.deck_mut(deck?)?.view.zoom
    }

    fn slot_answers(key: &str, value: WriteValue) -> bool {
        let (id, scope) = Scope::split(key);
        let mut rig = Rig::mastering();
        if let (Some(choice), Some(number)) = (scope.get("choice"), scope.get("slot")) {
            let key = format!("master.slot.select@choice={choice},slot={number}");
            let value = WriteValue::Trigger;
            let select = translate(&mut rig.ui, UiEvent::Write { key, value });
            rig.message(select.unwrap_or_else(|| panic!("no list offers {choice}")));
        }
        let number = |name| scope.get(name)?.parse::<usize>().ok();
        if matches!(id, "mixer.route" | "rack.control") {
            crate::mock::render_rig(&mut rig, 4 * u64::from(Rig::DEVICE_BLOCK_FRAMES.get()));
            rig.engine.tick();
            rig.engine.publish();
            rig.frame();
            rig.ui.ui.cache.rack_slot = number("slot").expect("a scoped rack control");
        }
        let write = UiEvent::Write {
            value,
            key: key.to_owned(),
        };
        let answer = translate(&mut rig.ui, write);
        if id == "rack.select" {
            return answer.is_none() && Some(rig.ui.ui.cache.rack_slot) == number("slot");
        }
        let deck_id = scope.get("deck").map(|letter| rig.deck(letter));
        let changes = match (id, answer) {
            ("mixer.route", Some(Message::Mix(MixCmd::Route { deck, unit, .. }))) => {
                return Some(deck) == deck_id && Some(unit) == number("slot");
            }
            ("mixer.filter", Some(Message::Mix(MixCmd::Filter(deck, _)))) => {
                return Some(deck) == deck_id;
            }
            (_, Some(Message::AudioOutput(AppCmd::Fx(changes)))) => changes,
            _ => return false,
        };
        let [FxSlotChange { slot, edit }] = changes[..] else {
            return false;
        };
        if id == "rack.control" {
            return Some(slot) == number("slot").map(FxSlotAddress::Rack)
                && matches!(edit, FxSlotEdit::Param(change) if Some(change.index) == number("param"));
        }
        let at = number("slot").and_then(|n| n.checked_sub(1));
        Some(slot) == at.map(FxSlotAddress::Master)
            && match (id, edit) {
                ("master.slot.toggle", FxSlotEdit::Switch(true))
                | ("master.slot.select", FxSlotEdit::Select(_)) => true,
                (
                    "master.slot.control" | "master.slot.control_reset",
                    FxSlotEdit::Control(_, change),
                ) => Some(change.index) == number("param"),
                _ => false,
            }
    }

    fn rig_for_write(id: &str, scope: Scope<'_>) -> Rig {
        let deck = scope.get("deck");
        let mut rig = Rig::offline();

        if matches!(id, "deck.eq.low_mid" | "deck.eq.high_mid") {
            rig.message(Message::SetEqMode(EqMode::FourBand));
            rig.pump();
            rig.ui.refresh();
        }

        if let (Some(letter), "deck.stream.select_variant", Some(variant)) =
            (deck, id, scope.get("variant"))
        {
            let slot = variant.parse::<usize>().unwrap_or(0);
            rig.shows(letter, |shown| {
                shown.abr_variants = (0..=slot)
                    .map(|index| AbrVariant {
                        index,
                        label: String::new(),
                        detail: String::new(),
                    })
                    .collect();
            });
        }

        if let (Some(letter), "deck.queue.load") = (deck, id) {
            rig.ui.ui.cache.focus(if letter == "a" { "b" } else { "a" });
        }

        rig
    }

    fn answers(key: &str, value: WriteValue) -> bool {
        let (id, scope) = Scope::split(key);
        if id.starts_with("master.slot.")
            || matches!(
                id,
                "rack.select" | "rack.control" | "mixer.route" | "mixer.filter"
            )
        {
            return slot_answers(key, value);
        }
        let deck = scope.get("deck");

        let mut rig = rig_for_write(id, scope);
        let deck_id = deck.map(|letter| rig.deck(letter));
        let state = &mut rig.ui;
        let zoomed = zoom(state, deck);
        let module = scope.get("module");
        let shown = module.map(|module| state.ui.cache.modules.is_on(module));

        let value = match id {
            "library.select" | "library.toggle" => WriteValue::Index(2),
            _ => value,
        };

        let tree = drawn_tree(state);
        let row = match value {
            WriteValue::Index(row) => Some(row),
            _ => None,
        };

        let answer = translate(
            state,
            UiEvent::Write {
                value,
                key: key.to_owned(),
            },
        );

        match id {
            "deck.view.zoom" | "deck.view.zoom_in" | "deck.view.zoom_out" => {
                answer.is_none() && zoom(state, deck) != zoomed
            }
            "deck.queue.load" => answer.is_none() && Some(state.ui.cache.focus_deck()) == deck,
            "ui.module.toggle" => {
                answer.is_none()
                    && module.map(|module| state.ui.cache.modules.is_on(module)) != shown
            }
            "ui.band.select" => answer.is_none() && Some(state.ui.cache.modules.front()) == module,
            "ui.layout.apply" => matches!(answer, Some(Message::PauseHiddenDecks)),
            "ui.window.toggle_full_screen" => matches!(
                answer,
                Some(Message::Window(WindowCommand::ToggleFullScreen))
            ),
            "broadcast.toggle" => matches!(answer, Some(Message::BroadcastToggle)),
            "broadcast.toggle_lan" => matches!(answer, Some(Message::BroadcastToggleLan)),
            "broadcast.copy_url" => matches!(answer, Some(Message::BroadcastCopyUrl)),
            "recording.toggle" => matches!(answer, Some(Message::RecordingToggle)),
            "recording.clear_clip" => matches!(answer, Some(Message::RecordingClearClip)),
            "recording.gain.set" | "recording.gain_reset" | "recording.gain_travel" => {
                matches!(answer, Some(Message::RecordingSetGain(_)))
            }
            "audio.refresh" => matches!(
                answer,
                Some(Message::AudioOutput(AppCmd::RefreshOutputDevices))
            ),
            "audio.select" => matches!(
                answer,
                Some(Message::AudioOutput(AppCmd::SetOutputDevice(
                    OutputDeviceSelection::Default
                ))) if row == Some(0)
            ),
            "master.limiter.ceiling" | "master.limiter.ceiling_reset" => matches!(
                answer,
                Some(Message::AudioOutput(AppCmd::Configure(
                    HostSettingsChange::LimiterCeiling(_)
                )))
            ),
            "master.limiter.toggle" => matches!(
                answer,
                Some(Message::AudioOutput(AppCmd::Configure(
                    HostSettingsChange::LimiterEnabled(false)
                )))
            ),
            "clock.tempo" => {
                matches!(answer, Some(Message::SetTempo(_) | Message::StepTempo(_)))
            }
            "ui.library.add_folder" => matches!(answer, Some(Message::AddMusicFolder)),
            "player.output.volume" => matches!(answer, Some(Message::Mix(MixCmd::MasterVolume(_)))),
            "mix.crossfader" => matches!(answer, Some(Message::Mix(MixCmd::Crossfader(_)))),
            "mix.crossfade_duration_unit" | "mix.crossfade_duration_value" => {
                matches!(answer, Some(Message::Mix(MixCmd::CrossfadeDuration(_))))
            }
            "mixer.fader" => {
                matches!(answer, Some(Message::Mix(MixCmd::Fader(id, _))) if Some(id) == deck_id)
            }
            "mixer.gain" => {
                matches!(answer, Some(Message::Mix(MixCmd::Gain(id, _))) if Some(id) == deck_id)
            }
            "library.select" => {
                answer.is_none()
                    && state.library.tree().get(2).is_some_and(|row| row.selected)
                    && drawn_tree(state) != tree
            }
            "library.toggle" => answer.is_none() && drawn_tree(state) != tree,
            "source.select" => {
                let Some(row) = row else {
                    return false;
                };
                answer.is_none()
                    && state
                        .library
                        .sources()
                        .enumerate()
                        .find(|(_, source)| Some(source.id()) == scope.get("source"))
                        .is_some_and(|(at, source)| {
                            state.library.selected_row(at) == source.row_key(row)
                        })
            }
            "deck.eq.mode" => matches!(answer, Some(Message::SetEqMode(_))),
            "deck.transport.seek_normalized"
            | "recording.cut"
            | "ui.notice.dismiss"
            | "ui.open_url.show"
            | "ui.open_url.close"
            | "ui.open_url.set_input"
            | "ui.open_url.select_deck"
            | "ui.open_url.select_recent"
            | "ui.open_url.submit" => answer.is_none(),
            _ if id.starts_with("settings.") => matches!(answer, Some(Message::Settings(_))),
            _ => {
                let Some(Message::Deck(target, msg)) = answer else {
                    return false;
                };
                Some(target) == deck_id && deck_answer(key, &msg)
            }
        }
    }

    fn deck_answer(key: &str, msg: &DeckMsg) -> bool {
        match Scope::split(key).0 {
            "deck.transport.toggle_play" => matches!(msg, DeckMsg::TogglePlayPause),
            "deck.transport.toggle_sync" => matches!(msg, DeckMsg::ToggleSync),
            "deck.key.toggle_lock" => {
                matches!(msg, DeckMsg::Pitch(PitchStep::ToggleKeylock))
            }
            "deck.key.transpose_up" | "deck.key.transpose_down" | "deck.key.transpose_reset" => {
                matches!(msg, DeckMsg::Pitch(_))
            }
            "deck.transport.prev" => matches!(msg, DeckMsg::Prev),
            "deck.transport.next" => matches!(msg, DeckMsg::Next),
            "deck.tempo.rate" | "deck.tempo.reset" => {
                matches!(msg, DeckMsg::SetTempo(_))
            }
            "deck.eq.low" | "deck.eq.low_mid" | "deck.eq.mid" | "deck.eq.high_mid"
            | "deck.eq.high" => matches!(msg, DeckMsg::EqBandChanged(..)),
            "deck.stream.select_variant" => matches!(msg, DeckMsg::SetQuality(_)),
            _ => panic!("`{key}` is declared and names no answer this test knows"),
        }
    }

    #[kithara::test(native)]
    #[kithara::hang_watchdog]
    fn a_number_written_to_the_tempo_sets_that_tempo() {
        let mut rig = Rig::offline();

        let answer = translate(
            &mut rig.ui,
            UiEvent::Write {
                key: "clock.tempo".to_owned(),
                value: WriteValue::Scalar(128.5),
            },
        );

        assert!(
            matches!(answer, Some(Message::SetTempo(tempo)) if Tempo::new(128.5).ok() == Some(tempo)),
            "a number typed for the tempo must ask for that tempo: {answer:?}"
        );
    }

    fn limiter(rig: &mut Rig, key: &str, value: WriteValue) -> Option<HostSettingsChange> {
        let event = UiEvent::Write {
            value,
            key: format!("master.limiter.{key}"),
        };
        match translate(&mut rig.ui, event)? {
            Message::AudioOutput(AppCmd::Configure(change)) => Some(change),
            other => panic!("{key} asks for {other:?}"),
        }
    }

    #[kithara::test(native)]
    fn a_ceiling_travel_asks_for_its_linear_amplitude() {
        let mut rig = Rig::offline();
        for (key, value, db) in [
            ("ceiling", WriteValue::Scalar(1.0), 0.0),
            ("ceiling", WriteValue::Scalar(0.5), -6.0),
            ("ceiling", WriteValue::Scalar(0.0), -12.0),
            ("ceiling", WriteValue::Scalar(1.5), 0.0),
            ("ceiling_reset", WriteValue::Trigger, -0.3),
        ] {
            let asked = limiter(&mut rig, key, value.clone());
            let Some(HostSettingsChange::LimiterCeiling(ceiling)) = asked else {
                panic!("{key} {value:?} asks for {asked:?}");
            };
            let wanted = 10_f32.powf(db / 20.0);
            assert!(
                (f32::from(ceiling) - wanted).abs() < 1e-6,
                "{key} {value:?} asks for {ceiling:?}, not {wanted}"
            );
        }
        for travel in [f64::NAN, f64::INFINITY] {
            assert!(limiter(&mut rig, "ceiling", WriteValue::Scalar(travel)).is_none());
        }
    }

    #[kithara::test(native, tokio)]
    async fn the_limiter_controls_draw_an_edit_at_once_and_drop_a_refused_one() {
        let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
            .await
            .expect("rig fixture is infallible");
        rig.call(|rig| {
            let ask = |rig: &mut Rig, key: &str, value: WriteValue| {
                let change = limiter(rig, key, value).expect("the write asks for a setting");
                rig.message(Message::AudioOutput(AppCmd::Configure(change)));
            };
            let drawn = |rig: &Rig| {
                (
                    rig.flag("master.limiter.enabled"),
                    rig.text("master.limiter.caption").expect("a caption"),
                )
            };
            let factory = (true, "\u{2212}0.2 dB".to_owned());
            assert_eq!(drawn(rig), factory);

            while mock::host(rig).set_limiter_enabled(true).is_ok() {}
            ask(rig, "ceiling_reset", WriteValue::Trigger);
            assert_eq!(drawn(rig), (true, "\u{2212}0.3 dB".to_owned()));
            assert!((rig.scalar("master.limiter.ceiling") - 0.975).abs() < 1e-6);
            ask(rig, "toggle", WriteValue::Trigger);
            assert_eq!(drawn(rig), (false, "\u{2212}0.3 dB".to_owned()));
            ask(rig, "toggle", WriteValue::Trigger);
            assert_eq!(drawn(rig), (true, "\u{2212}0.3 dB".to_owned()));

            assert_eq!(rig.apply().len(), 3, "one command per edit");
            rig.engine.publish();
            rig.frame();
            assert_eq!(drawn(rig), factory, "the full session refused each edit");
        })
        .await;
        rig.close().await;
    }

    #[kithara::test(native, timeout(Long))]
    fn the_master_volume_draws_at_once_and_reaches_the_host_alone() {
        fn edit(rig: &mut Rig, volume: f64) {
            let key = "player.output.volume".to_owned();
            let value = WriteValue::Scalar(volume);
            let message = translate(&mut rig.ui, UiEvent::Write { key, value });
            rig.message(message.expect("the write asks for a volume"));
        }

        fn answer(rig: &mut Rig) {
            rig.engine.publish();
            rig.frame();
        }

        fn volumes(rig: &mut Rig) -> [f32; 2] {
            let applied = mock::host(rig).master_volume();
            let root = ReadRoot::new(&rig.ui);
            let walk = Walk::new(&root);
            let Some(ReadValue::Stereo(levels)) = walk.get("player.output.levels") else {
                panic!("the bar draws its levels");
            };
            let volume = ReadValue::Scalar(levels.volume.into());
            assert_eq!(walk.get("player.output.volume"), Some(volume));
            [levels.volume, applied]
        }

        fn sent(rig: &Rig) -> Vec<DeckMixSettings> {
            let queues = rig.queues.iter();
            queues.map(AppQueueControl::mix_settings).collect()
        }

        let mut rig = Rig::offline();
        let decks = sent(&rig);
        assert_eq!(volumes(&mut rig), [1.0; 2]);

        edit(&mut rig, 0.35);
        assert_eq!(volumes(&mut rig), [0.35, 1.0]);
        assert_eq!(rig.apply().len(), 1);
        answer(&mut rig);
        assert_eq!(volumes(&mut rig), [0.35, 1.0], "no block has answered");
        mock::render(&mut rig, 4 * u64::from(Rig::DEVICE_BLOCK_FRAMES.get()));
        answer(&mut rig);
        assert_eq!(volumes(&mut rig), [0.35; 2]);
        assert_eq!(sent(&rig), decks, "no deck takes the volume");

        while mock::host(&mut rig).set_limiter_enabled(true).is_ok() {}
        edit(&mut rig, 0.5);
        assert_eq!(volumes(&mut rig), [0.5, 0.35]);
        assert_eq!(rig.apply().len(), 1);
        answer(&mut rig);
        assert_eq!(volumes(&mut rig), [0.35; 2], "the full session refused it");
    }

    #[kithara::test(native, timeout(Long))]
    #[kithara::hang_watchdog]
    fn every_write_the_studio_declares_is_answered() {
        let mut declared = BTreeMap::new();
        for layout in LAYOUTS {
            hang_tick!();
            let ui = compile_ui(layout).unwrap();
            let writes = host_writes(&ui);
            let unreached: Vec<&str> = tree_writes(&ui)
                .into_iter()
                .filter(|key| !writes.contains_key(*key))
                .collect();
            assert!(
                unreached.is_empty(),
                "{layout:?}: no gesture reaches {unreached:?}"
            );
            declared.extend(writes);
            hang_reset!();
        }
        for key in [
            "audio.refresh",
            "audio.select",
            "deck.tempo.reset@deck=a",
            "deck.view.zoom@deck=a",
            "deck.queue.load@deck=b",
            "library.select",
            "library.toggle",
        ] {
            assert!(declared.contains_key(key), "the studio declares `{key}`");
        }

        let unanswered: Vec<String> = declared
            .into_iter()
            .filter(|(key, value)| {
                hang_tick!();
                let answered = answers(key, value.clone());
                hang_reset!();
                !answered
            })
            .map(|(key, _)| key)
            .collect();
        assert!(
            unanswered.is_empty(),
            "the app leaves these declared writes unanswered: {unanswered:?}"
        );
    }
}

fn custom_search_source() -> Registration {
    let origin = SourceUri("modules/custom-search.kmodule.ron".to_owned());
    let page = FillDocument::parse(
        r#"(
    schema: "kithara.module", version: 1, id: "custom-search", chrome: Plain, parameters: ["source"],
    root: Column(id: "body", children: [
        Text(id: "caption", label: "@probe.caption"),
        Search(
            id: "query",
            read: Model(id: "source.query", with: { "source": "$source" }),
            write: Command(id: "source.query", with: { "source": "$source" }),
        ),
    ]),
)"#, origin)
    .expect("the probe page parses");
    Registration::new(
        SourcePage {
            id: Probe::ID,
            texts: vec![Document {
                path: "texts/probe.ktext.ron",
                text: r#"(schema: "kithara.text", version: 1, id: "probe", entries: { "probe.caption": "Catalogue" })"#,
            }],
            endpoints: [EndpointCategory::Model, EndpointCategory::Command]
                .into_iter()
                .map(|category| Endpoint {
                    category,
                    name: "query",
                    value: ValueKind::Text,
                })
                .collect(),
        },
        |text| Probe::registered("menu.module.library").0.build(text),
    )
    .fill(PAGES, page)
}

#[kithara::test]
fn a_source_page_gesture_reaches_its_source_through_the_app_dispatch() {
    let runtime = test_fixture::runtime();
    let (package, library) = test_fixture::mount(None, vec![custom_search_source()])
        .expect("the probe source mounts with its page");
    let mut state = test_fixture::mounted(package, library, runtime.handle());

    drop(update(
        &mut state,
        Message::Ui(Published::Gesture {
            path: "library/pages/probe/query".to_owned(),
            action: ControlAction::Text("needle".to_owned()),
        }),
    ));

    assert_eq!(
        Walk::new(&ReadRoot::new(&state)).get("source.query@source=probe"),
        Some(ReadValue::Text("needle"))
    );
}

#[kithara::test(native, cfg(feature = "zvuk"))]
fn zvuk_documents_bind_search_and_streaming_to_their_source() {
    let runtime = test_fixture::runtime();
    let config = test_fixture::config(runtime.handle());
    let environment = Environment::new(
        runtime.handle().clone(),
        config.net.clone(),
        Secrets::new(Store::new()),
    );
    let entry = serde_yaml_ng::from_str("{user_agent: synthetic-agent}").unwrap();
    let context = Context::new(config.shutdown.child(), entry);
    let registration = (Source::FACTORY.register)(&environment, context).unwrap();
    let (package, _library) = test_fixture::mount(None, vec![registration]).unwrap();
    for layout in LAYOUTS {
        let ui = compile_package(&package, layout).unwrap();
        let controls = controls(&ui);
        let toggles: Vec<_> = controls
            .iter()
            .filter(|(path, _)| path.ends_with("streaming-toggle"))
            .collect();
        assert!(!toggles.is_empty());
        for (_, bindings) in toggles {
            assert_eq!(
                bindings,
                &[
                    "source.adaptive_streaming@source=zvuk",
                    "source.adaptive_streaming@source=zvuk"
                ]
            );
        }
        for (suffix, binding) in [
            ("scope-tracks", "source.scope_tracks@source=zvuk"),
            ("scope-artists", "source.scope_artists@source=zvuk"),
            ("scope-albums", "source.scope_albums@source=zvuk"),
            ("suggestion-0-press", "source.suggestion_0@source=zvuk"),
            ("back", "source.back@source=zvuk"),
            ("load-more", "source.load_more@source=zvuk"),
        ] {
            let found: Vec<_> = controls
                .iter()
                .filter(|(path, _)| path.contains("library/pages/zvuk/") && path.ends_with(suffix))
                .collect();
            assert_eq!(
                found.len(),
                1,
                "missing or ambiguous Zvuk control `{suffix}`"
            );
            assert_eq!(found[0].1, [binding], "wrong binding for `{suffix}`");
        }
    }
}

#[kithara::test(timeout(Long))]
fn strip_knobs_inherit_the_28px_skin_size_without_document_overrides() {
    let expected = SizeSpec::new(Dim::Fixed(28.0), Dim::Fixed(39.0));
    assert_eq!(builtin::skin_doc().knob.size, expected);

    let layout = DeckLayout::Dual;
    let ui = compile_ui(layout).unwrap();
    let mut seen = 0_usize;
    each_node(&ui, &mut |node| {
        let ExpandedNode::Control {
            path,
            spec: spec @ ControlSpec::Knob { .. },
            size,
            ..
        } = node
        else {
            return;
        };
        let path = ui.resolve(*path);
        if path.starts_with("mixer/a/") || path.starts_with("mixer/b/") {
            assert_eq!(
                *size, None,
                "{layout:?}: `{path}` must inherit its size from the skin"
            );
            assert_eq!(
                control_size(spec, builtin::skin_doc()),
                expected,
                "{layout:?}: `{path}` must measure 28x39 from the skin"
            );
            seen += 1;
        }
    });
    assert_eq!(
        seen,
        layout.letters().len() * (EQ_KNOBS.len() + 1),
        "{layout:?}: EQ knobs plus the gain knob"
    );
}

#[kithara::test(timeout(Long))]
fn strip_seats_a_gain_knob_and_binds_the_fader_once_per_deck() {
    let layout = DeckLayout::Dual;
    let ui = compile_ui(layout).unwrap();
    let paths = control_paths(&ui);
    let controls = controls(&ui);
    for letter in layout.letters() {
        let filter = format!("mixer/{letter}/filter");
        let key = format!("mixer.filter@deck={letter}");
        assert!(
            controls
                .iter()
                .any(|(path, keys)| **path == filter && keys.contains(&key.as_str()))
        );
        for absent in ["fltr", "cue"] {
            let candidate = format!("mixer/{letter}/{absent}");
            assert!(
                !paths.contains(&candidate.as_str()),
                "{layout:?}: unbacked control `{candidate}` must not be seated"
            );
        }
        let gain = format!("mixer/{letter}/gain");
        let gain_key = format!("mixer.gain@deck={letter}");
        assert!(
            paths.contains(&gain.as_str()),
            "{layout:?}: `{gain}` must be seated"
        );
        let (_, keys) = controls
            .iter()
            .find(|(path, _)| **path == gain)
            .unwrap_or_else(|| panic!("{layout:?}: missing control `{gain}`"));
        assert!(
            keys.contains(&gain_key.as_str()),
            "{layout:?}: `{gain}` must bind `{gain_key}`, got {keys:?}"
        );
        let fader_key = format!("mixer.fader@deck={letter}");
        let strip = format!("mixer/{letter}/");
        let mut fader_writers = Vec::new();
        each_node(&ui, &mut |node| {
            if let ExpandedNode::Control {
                path,
                write: Some(write),
                ..
            } = node
                && ui.resolve(write.key) == fader_key
            {
                let path = ui.resolve(*path);
                if path.starts_with(&strip) {
                    fader_writers.push(path);
                }
            }
        });
        assert_eq!(
            fader_writers,
            [format!("mixer/{letter}/volume").as_str()],
            "{layout:?}: `{fader_key}` on the strip is its fader"
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod strip_geometry {
    use std::collections::BTreeMap;

    use ::kithara::ui::{
        draw::Rect,
        module::ChromeStyle,
        render::{
            StereoLevels,
            fonts::{SANS, load_once},
        },
    };
    use iced::{
        Event, Point, Renderer, Size,
        advanced::{
            clipboard,
            layout::{Layout, Limits},
            renderer::Headless,
            widget::Tree,
        },
        mouse::{self, Button, Cursor},
    };
    use iced_runtime::{UserInterface, user_interface::Cache};

    use super::*;

    const OVERVIEW_HIDDEN: &str = "ui.module.hidden@module=ov";

    struct StripReads {
        bands: u8,
    }

    impl Reads for StripReads {
        fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
            if endpoint == OVERVIEW_HIDDEN {
                return Some(ReadValue::Bool(true));
            }
            if endpoint.starts_with("deck.eq.bands@") {
                return Some(ReadValue::Scalar(f64::from(self.bands)));
            }
            if endpoint.starts_with("mixer.volume@") {
                return Some(ReadValue::Stereo(StereoLevels {
                    l: 0.62,
                    r: 0.58,
                    volume: 0.75,
                }));
            }
            if endpoint.starts_with("mixer.gain@") {
                return Some(ReadValue::Scalar(0.5));
            }
            if endpoint == "mix.crossfader"
                || endpoint.starts_with("deck.eq.high")
                || endpoint.starts_with("deck.eq.mid")
                || endpoint.starts_with("deck.eq.low")
                || endpoint.starts_with("deck.tempo.rate@")
            {
                return Some(ReadValue::Scalar(0.5));
            }
            None
        }
    }

    fn first_child(layout: Layout<'_>) -> Layout<'_> {
        layout.children().next().expect("expected child layout")
    }

    fn bounds_rect(layout: Layout<'_>) -> Rect {
        let bounds = layout.bounds();
        Rect {
            x: bounds.x,
            y: bounds.y,
            w: bounds.width,
            h: bounds.height,
        }
    }

    fn selected_branch<'a>(
        base: &'a ExpandedNode,
        steps: &'a [(f32, ExpandedNode)],
        bands: u8,
    ) -> &'a ExpandedNode {
        let value = f32::from(bands);
        steps
            .iter()
            .rfind(|(from, _)| value >= *from)
            .map_or(base, |(_, branch)| branch)
    }

    fn has_declared_size(node: &ExpandedNode, bands: u8) -> bool {
        match node {
            ExpandedNode::Row { size, .. }
            | ExpandedNode::Column { size, .. }
            | ExpandedNode::Scroll { size, .. }
            | ExpandedNode::Stage { size, .. }
            | ExpandedNode::Slot { size, .. } => size.is_some(),
            ExpandedNode::Control { .. } | ExpandedNode::Modal { .. } => true,
            ExpandedNode::Popover { anchor, .. } => has_declared_size(anchor, bands),
            ExpandedNode::Pressable { child, .. }
            | ExpandedNode::Optional { child, .. }
            | ExpandedNode::Object { child, .. }
            | ExpandedNode::Placed { child, .. }
            | ExpandedNode::Reveal { child, .. } => has_declared_size(child, bands),
            ExpandedNode::Adaptive {
                size, base, steps, ..
            } => size.is_some() || has_declared_size(selected_branch(base, steps, bands), bands),
            other => panic!("unexpected expanded node in strip geometry: {other:?}"),
        }
    }

    fn subtree_strip_prefix(node: &ExpandedNode, ui: &CompiledUi) -> Option<String> {
        let mut prefix = None;
        each_expanded(node, &mut |inner| {
            if prefix.is_some() {
                return;
            }
            let path = match inner {
                ExpandedNode::Control { path, .. }
                | ExpandedNode::Pressable { path, .. }
                | ExpandedNode::Popover { path, .. } => ui.resolve(*path),
                _ => return,
            };
            let mut segments = path.split('/');
            if let (Some(first), Some(second), Some(_)) =
                (segments.next(), segments.next(), segments.next())
            {
                prefix = Some(format!("{first}/{second}"));
            }
        });
        prefix
    }

    fn walk_boxes(
        node: &ExpandedNode,
        scope: &str,
        ui: &CompiledUi,
        bands: u8,
        layout: Layout<'_>,
        out: &mut BTreeMap<String, Rect>,
    ) {
        match node {
            ExpandedNode::Row {
                id,
                size,
                surface,
                frame,
                children,
                ..
            }
            | ExpandedNode::Column {
                id,
                size,
                surface,
                frame,
                children,
                ..
            } => {
                let label = id.map(|id| ui.resolve(id));
                if let Some(name) = label {
                    out.insert(format!("{scope}/{name}"), bounds_rect(layout));
                }
                let mut cursor = layout;
                if size.is_some() {
                    cursor = first_child(cursor);
                }
                if surface.is_some() {
                    cursor = first_child(cursor);
                }
                if frame.is_some() {
                    cursor = first_child(first_child(cursor));
                }
                let flex = first_child(cursor);
                for (child, child_layout) in children.iter().zip(flex.children()) {
                    let child_scope = if label == Some("strips") {
                        subtree_strip_prefix(child, ui).unwrap_or_else(|| scope.to_owned())
                    } else {
                        scope.to_owned()
                    };
                    walk_boxes(child, &child_scope, ui, bands, child_layout, out);
                }
            }
            ExpandedNode::Slot {
                id, size, children, ..
            } => {
                out.insert(format!("{scope}/{}", ui.resolve(*id)), bounds_rect(layout));
                if !children.is_empty() {
                    let mut cursor = layout;
                    if size.is_some() {
                        cursor = first_child(cursor);
                    }
                    let flex = first_child(cursor);
                    for (child, child_layout) in children.iter().zip(flex.children()) {
                        walk_boxes(child, scope, ui, bands, child_layout, out);
                    }
                }
            }
            ExpandedNode::Popover { path, anchor, .. } => {
                out.insert(ui.resolve(*path).to_owned(), bounds_rect(layout));
                let inner = if has_declared_size(node, bands) {
                    first_child(layout)
                } else {
                    layout
                };
                walk_boxes(anchor, scope, ui, bands, inner, out);
            }
            ExpandedNode::Pressable { path, child, .. } => {
                out.insert(ui.resolve(*path).to_owned(), bounds_rect(layout));
                let inner = if has_declared_size(node, bands) {
                    first_child(layout)
                } else {
                    layout
                };
                walk_boxes(child, scope, ui, bands, inner, out);
            }
            ExpandedNode::Adaptive {
                base,
                steps,
                measure,
                ..
            } => {
                let value = match measure {
                    ::kithara::ui::expand::MeasureSpec::Read(read)
                        if ui.resolve(read.key) == "rack.slot" =>
                    {
                        0
                    }
                    _ => bands,
                };
                walk_boxes(
                    selected_branch(base, steps, value),
                    scope,
                    ui,
                    bands,
                    layout,
                    out,
                );
            }
            ExpandedNode::Optional { child, .. }
            | ExpandedNode::Object { child, .. }
            | ExpandedNode::Reveal { child, .. } => {
                walk_boxes(child, scope, ui, bands, layout, out);
            }
            ExpandedNode::Scroll {
                child,
                pinned: true,
                ..
            } => {
                let ExpandedNode::Column { children, .. } = child.as_ref() else {
                    panic!("section parts")
                };
                for (part, area) in children.iter().zip(layout.children()) {
                    walk_boxes(part, scope, ui, bands, area, out);
                }
            }
            ExpandedNode::Placed { child, .. } | ExpandedNode::Scroll { child, .. } => {
                walk_boxes(child, scope, ui, bands, first_child(layout), out);
            }
            ExpandedNode::Control { path, .. } => {
                out.insert(ui.resolve(*path).to_owned(), bounds_rect(layout));
            }
            ExpandedNode::Modal { .. } => {}
            other => panic!("unexpected expanded node in strip geometry: {other:?}"),
        }
    }

    fn module_content_layout(chrome: ChromeStyle, layout: Layout<'_>) -> Layout<'_> {
        match chrome {
            ChromeStyle::Plain => layout,
            ChromeStyle::Frame => first_child(first_child(layout)),
            ChromeStyle::Full => {
                let shell = first_child(first_child(layout));
                let content_container = shell.children().nth(2).expect("full chrome content slot");
                first_child(content_container)
            }
            other => panic!("unexpected chrome style {other:?}"),
        }
    }

    fn find_module_layout<'a, 'b>(
        node: &'a CompiledNode,
        ui: &'a CompiledUi,
        target: &str,
        layout: Layout<'b>,
    ) -> Option<(&'a ExpandedNode, Layout<'b>)> {
        match node {
            CompiledNode::Module {
                instance,
                chrome,
                root,
                ..
            } if ui.resolve(*instance) == target => {
                Some((root, module_content_layout(*chrome, layout)))
            }
            CompiledNode::Optional { child, .. } => find_module_layout(child, ui, target, layout),
            CompiledNode::Split { children, .. } => {
                let flex = first_child(layout);
                let hidden = |node: &CompiledNode| {
                    matches!(node, CompiledNode::Optional { block, .. }
                        if ui.resolve(block.hidden.key) == OVERVIEW_HIDDEN)
                };
                children
                    .iter()
                    .filter(|cell| !hidden(&cell.node))
                    .zip(flex.children())
                    .find_map(|(cell, child_layout)| {
                        find_module_layout(&cell.node, ui, target, child_layout)
                    })
            }
            _ => None,
        }
    }

    fn lay_out_mixer(
        ui: &CompiledUi,
        renderer: &Renderer,
        bounds: Size,
        bands: u8,
    ) -> BTreeMap<String, Rect> {
        let mixer = module(ui, "mixer");
        let CompiledNode::Module {
            instance,
            chrome,
            root,
            ..
        } = mixer
        else {
            panic!("expected compiled mixer module");
        };
        let reads = StripReads { bands };
        let ctx = Ctx::new(
            ui,
            &reads,
            &view::EMPTY,
            builtin::skin_doc(),
            Clock::default(),
        );
        let mut element = tree::render(mixer, ctx, builtin::skin());
        let mut state = Tree::new(element.as_widget());
        let node =
            element
                .as_widget_mut()
                .layout(&mut state, renderer, &Limits::new(Size::ZERO, bounds));
        let window_layout = if ui.resize_edges {
            first_child(Layout::new(&node))
        } else {
            Layout::new(&node)
        };
        let root_layout = module_content_layout(*chrome, window_layout);
        let mut boxes = BTreeMap::new();
        walk_boxes(
            root,
            ui.resolve(*instance),
            ui,
            bands,
            root_layout,
            &mut boxes,
        );
        boxes
    }

    fn lay_out_root_mixer(
        ui: &CompiledUi,
        renderer: &Renderer,
        window: Size,
        bands: u8,
    ) -> BTreeMap<String, Rect> {
        let reads = StripReads { bands };
        let ctx = Ctx::new(
            ui,
            &reads,
            &view::EMPTY,
            builtin::skin_doc(),
            Clock::default(),
        );
        let mut element = tree::render(&ui.root, ctx, builtin::skin());
        let mut state = Tree::new(element.as_widget());
        let node =
            element
                .as_widget_mut()
                .layout(&mut state, renderer, &Limits::new(Size::ZERO, window));
        let root_layout = if ui.resize_edges {
            first_child(Layout::new(&node))
        } else {
            Layout::new(&node)
        };
        let (mixer_root, mixer_layout) = find_module_layout(&ui.root, ui, "mixer", root_layout)
            .expect("mixer module must stand in root layout");
        let mut boxes = BTreeMap::new();
        walk_boxes(mixer_root, "mixer", ui, bands, mixer_layout, &mut boxes);
        boxes
    }

    async fn renderer() -> Renderer {
        load_once().expect("toolkit fonts load");
        Renderer::new(SANS, 14.0.into(), Some("tiny-skia"))
            .await
            .expect("the immediate host has its software renderer")
    }

    fn center(rect: Rect) -> Point {
        Point::new(rect.x + rect.w * 0.5, rect.y + rect.h * 0.5)
    }

    fn assert_same_rect(left: Rect, right: Rect, label: &str) {
        assert!(
            (left.x - right.x).abs() < 1e-3
                && (left.y - right.y).abs() < 1e-3
                && (left.w - right.w).abs() < 1e-3
                && (left.h - right.h).abs() < 1e-3,
            "`{label}` moved from {left:?} to {right:?}"
        );
    }

    fn assert_columns(boxes: &BTreeMap<String, Rect>, decks: &[&str], width: f32) {
        let axis = boxes["mixer/between-strips"];
        let mut x = 7.0;
        for (index, deck) in decks.iter().enumerate() {
            if index == decks.len() / 2 {
                assert!((x - axis.x).abs() < 1e-3);
                x += axis.w;
            }
            let strip = boxes[&format!("mixer/{deck}/strips-{deck}")];
            let header = boxes[&format!("mixer/header-{deck}")];
            assert_eq!((strip.x, strip.w), (header.x, header.w));
            assert!((x - strip.x).abs() < 1e-3);
            for unit in 0..4 {
                let route = boxes[&format!("mixer/fx{unit}/{deck}")];
                assert_eq!((route.w, route.h), (42.0, 42.0));
                assert!((center(route).x - center(header).x).abs() < 1e-3);
            }
            x += strip.w;
        }
        assert!((width - x - 7.0).abs() < 1e-3);
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn one_column_document_has_its_own_channel_without_a_crossfader() {
        let root = edited_package(&[("app.klayout.ron", |layout| {
            layout.replace("app-mixer.kmodule.ron", "app-mixer-single.kmodule.ron")
        })]);
        let package = test_fixture::package(Some(root.path())).unwrap();
        let ui = compile_package(&package, DeckLayout::Dual).unwrap();
        let renderer = renderer().await;
        let boxes = lay_out_mixer(&ui, &renderer, Size::new(224.0, 392.0), 3);
        assert!(boxes.contains_key("mixer/a/filter"));
        assert!(boxes.contains_key("mixer/a/volume"));
        assert!(!boxes.contains_key("mixer/b/volume"));
        assert!(!boxes.contains_key("mixer/xfade"));
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn two_deck_strips_mirror_outer_and_inner_columns_around_the_centre() {
        let renderer = renderer().await;
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let boxes = lay_out_mixer(&ui, &renderer, Size::new(224.0, 392.0), 3);

        assert_columns(&boxes, &["a", "b"], 224.0);
        let a_outer = boxes["mixer/a/outer"];
        let a_inner = boxes["mixer/a/inner"];
        let b_inner = boxes["mixer/b/inner"];
        let b_outer = boxes["mixer/b/outer"];
        let divider = boxes["mixer/between-strips"];

        assert!(a_outer.x < a_inner.x, "deck A outer column sits left");
        assert!(b_inner.x < b_outer.x, "deck B inner column sits left");
        assert!(a_inner.x + a_inner.w <= divider.x + 1e-3);
        assert!(divider.x + divider.w <= b_inner.x + 1e-3);

        let a_letter = boxes["mixer/a/channel"];
        let a_fader = boxes["mixer/a/volume"];
        let b_fader = boxes["mixer/b/volume"];
        let b_letter = boxes["mixer/b/channel"];
        assert!(
            a_letter.x < a_fader.x && a_fader.x < b_fader.x && b_fader.x < b_letter.x,
            "faders meet at the centre while letters stand at the outer edges: \
             A letter={a_letter:?}, A fader={a_fader:?}, B fader={b_fader:?}, B letter={b_letter:?}"
        );

        for deck in ["a", "b"] {
            let high = boxes[&format!("mixer/{deck}/three-band/high-3")];
            let mid = boxes[&format!("mixer/{deck}/three-band/mid-3")];
            let low = boxes[&format!("mixer/{deck}/three-band/low-3")];
            let fader = boxes[&format!("mixer/{deck}/volume")];
            assert!(high.y < mid.y && mid.y < low.y && low.y + low.h <= fader.y);
            for knob in [high, mid, low] {
                assert_eq!((knob.w, knob.h), (28.0, 39.0));
            }
        }
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn four_channel_mixer_mirrors_a_and_c_left_and_b_and_d_right() {
        fn widen_mixer(layout: &str) -> String {
            let widened = layout
                .replace("w: Fixed(224.0)", "w: Fixed(400.0)")
                .replace("from: 1156.0", "from: 1332.0");
            assert!(
                widened.contains("w: Fixed(400.0)")
                    && widened.contains("from: 1332.0")
                    && !widened.contains("w: Fixed(224.0)")
                    && !widened.contains("from: 1156.0"),
                "the dual layout must widen the mixer and the reveal that fits it"
            );
            widened
        }

        fn four_channels(document: &str) -> String {
            let mut document = document.to_owned();
            for section in ["strips", "header", "cells"] {
                for (from, to) in [("a", "c"), ("b", "d")] {
                    let Some(id) = document.find(&format!(r#"id: "{section}-{from}""#)) else {
                        continue;
                    };
                    let start = document[..id].trim_end().rfind('\n').unwrap();
                    let line = document[start..].lines().nth(1).unwrap();
                    let indent = &line[..line.len() - line.trim_start().len()];
                    let close = format!("\n{indent}),");
                    let end = id + document[id..].find(&close).unwrap() + close.len();
                    let column = document[start..end]
                        .replace(&format!(r#""{from}""#), &format!(r#""{to}""#))
                        .replace(&format!(r#"-{from}""#), &format!(r#"-{to}""#))
                        .replace(&format!("deck: {from},"), &format!("deck: {to},"))
                        .replace("background: BgPanel,", "background: BgPanel2,");
                    if from == "b" {
                        let original = document[start..end].replace("BgPanel2", "BgPanel");
                        document.replace_range(start..end, &format!("{original}{column}"));
                    } else {
                        document.insert_str(end, &column);
                    }
                }
            }
            document
        }

        let root = edited_package(&[
            ("app.klayout.ron", widen_mixer),
            ("modules/app-mixer.kmodule.ron", four_channels),
            ("modules/app-mixer/row.kmodule.ron", four_channels),
        ]);
        let package = test_fixture::package(Some(root.path())).unwrap();
        let ui = compile_package(&package, DeckLayout::Dual).unwrap();
        let renderer = renderer().await;
        let boxes = lay_out_mixer(&ui, &renderer, Size::new(400.0, 392.0), 3);

        for left_deck in ["a", "c"] {
            assert!(
                boxes[&format!("mixer/{left_deck}/outer")].x
                    < boxes[&format!("mixer/{left_deck}/inner")].x,
                "channel {left_deck} must place outer on the left"
            );
        }
        for right_deck in ["b", "d"] {
            assert!(
                boxes[&format!("mixer/{right_deck}/inner")].x
                    < boxes[&format!("mixer/{right_deck}/outer")].x,
                "channel {right_deck} must place outer on the right"
            );
        }
        assert_columns(&boxes, &["a", "c", "b", "d"], 400.0);
        let axis = boxes["mixer/between-strips"];
        let c_fader = boxes["mixer/c/volume"];
        let b_fader = boxes["mixer/b/volume"];
        let c_letter = boxes["mixer/c/channel"];
        let b_letter = boxes["mixer/b/channel"];
        assert!(c_letter.x < c_fader.x && c_fader.x < axis.x);
        assert!(axis.x < b_fader.x && b_fader.x < b_letter.x);
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn switching_eq_between_three_and_four_bands_moves_nothing_outside_the_eq() {
        let renderer = renderer().await;
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let three = lay_out_mixer(&ui, &renderer, Size::new(224.0, 392.0), 3);
        let four = lay_out_mixer(&ui, &renderer, Size::new(224.0, 392.0), 4);

        for deck in ["a", "b"] {
            assert!(three.contains_key(&format!("mixer/{deck}/three-band/mid-3")));
            assert!(!three.contains_key(&format!("mixer/{deck}/four-band/high-mid-4")));
            for name in ["high-4", "high-mid-4", "low-mid-4", "low-4"] {
                let knob = four[&format!("mixer/{deck}/four-band/{name}")];
                assert_eq!((knob.w, knob.h), (28.0, 39.0));
            }
            let filter = three[&format!("mixer/{deck}/filter")];
            let gain = three[&format!("mixer/{deck}/gain")];
            assert_eq!((filter.w, filter.h), (28.0, 39.0));
            assert_eq!(filter.y - gain.y - gain.h, 6.0);
            assert_eq!(filter.x, gain.x);
            for invariant in [
                "outer", "inner", "eq", "channel", "volume", "filter", "gain",
            ] {
                let key = format!("mixer/{deck}/{invariant}");
                assert_same_rect(three[&key], four[&key], &key);
            }
        }
        assert_same_rect(three["mixer/xfade"], four["mixer/xfade"], "mixer/xfade");
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn eq_menu_opens_only_from_secondary_press_on_the_eq_zone() {
        let mut renderer = renderer().await;
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let size = Size::new(1280.0, 900.0);
        let boxes = lay_out_root_mixer(&ui, &renderer, size, 3);
        let reads = StripReads { bands: 3 };
        let request = |at: Point, button: Button, renderer: &mut Renderer| {
            let mut view = ViewState::default();
            let ctx = Ctx::new(&ui, &reads, &view, builtin::skin_doc(), Clock::default())
                .with_viewport(Some(iced::Rectangle::with_size(size).into()));
            let element = tree::render(&ui.root, ctx, builtin::skin());
            let mut interface = UserInterface::build(element, size, Cache::default(), renderer);
            let mut messages = Vec::new();
            let _ = interface.update(
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: at }),
                    Event::Mouse(mouse::Event::ButtonPressed(button)),
                ],
                Cursor::Available(at),
                renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            messages
                .into_iter()
                .filter_map(|published| ui.views().settle(published, &reads, &mut view))
                .find_map(|event| match event {
                    UiEvent::Context(request) => Some(request),
                    _ => None,
                })
        };
        for path in ["mixer/a/channel", "mixer/a/volume"] {
            let hit = request(center(boxes[path]), Button::Right, &mut renderer);
            assert!(hit.is_none_or(|hit| hit.menu != "eq"), "{path}");
        }
        let outer = boxes["mixer/a/outer"];
        assert!(
            request(
                Point::new(outer.x + outer.w / 2.0, outer.y + 20.0),
                Button::Right,
                &mut renderer
            )
            .is_none_or(|hit| hit.menu != "eq")
        );
        for deck in ["a", "b"] {
            let eq = boxes[&format!("mixer/{deck}/eq")];
            let at = Point::new(eq.x + eq.w / 2.0, eq.y + 2.0);
            assert!(request(at, Button::Left, &mut renderer).is_none());
            let hit = request(at, Button::Right, &mut renderer).expect("the EQ padding answers");
            assert_eq!(hit.menu, "eq");
            assert_eq!(hit.scope.get("deck").map(String::as_str), Some(deck));
            assert!(hit.key.ends_with("/eq"));
            assert_eq!((hit.at.x, hit.at.y), (at.x, at.y));
        }
        let knob = request(
            center(boxes["mixer/a/three-band/high-3"]),
            Button::Right,
            &mut renderer,
        )
        .expect("the EQ knob answers");
        assert_eq!(knob.menu, "reset");
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn compact_root_layout_at_493px_preserves_fader_height_without_eq_overlap() {
        let renderer = renderer().await;
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let window = Size::new(1280.0, 493.0);
        let thumb_height = builtin::skin().vu_vertical.thumb_height;

        for bands in [3_u8, 4_u8] {
            let boxes = lay_out_root_mixer(&ui, &renderer, window, bands);
            let xfade = boxes["mixer/xfade"];
            assert!(
                xfade.h > 0.0,
                "{bands}-band: crossfader must remain visible"
            );

            for deck in ["a", "b"] {
                let eq = boxes[&format!("mixer/{deck}/eq")];
                let fader = boxes[&format!("mixer/{deck}/volume")];
                assert!(
                    eq.h > 0.0,
                    "{bands}-band deck {deck}: EQ zone must retain non-zero height, got {eq:?}"
                );
                assert!(
                    fader.h > thumb_height,
                    "{bands}-band deck {deck}: fader height ({}) must exceed thumb height \
                     ({thumb_height}) for positive travel at 493px window height, got {fader:?}",
                    fader.h,
                );
                assert!(
                    eq.y + eq.h <= fader.y + 1e-3,
                    "{bands}-band deck {deck}: EQ zone {eq:?} must not overlap fader {fader:?}"
                );
                assert!(
                    fader.y + fader.h <= xfade.y + 1e-3,
                    "{bands}-band deck {deck}: fader {fader:?} must not overlap crossfader {xfade:?}"
                );
            }
        }
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn normal_height_strip_caps_eq_at_184px_without_stealing_fader_height() {
        let renderer = renderer().await;
        let ui = compile_ui(DeckLayout::Dual).unwrap();

        for bands in [3_u8, 4_u8] {
            for (label, boxes) in [
                (
                    "468px mixer",
                    lay_out_mixer(&ui, &renderer, Size::new(224.0, 468.0), bands),
                ),
                (
                    "1280x900 root",
                    lay_out_root_mixer(&ui, &renderer, Size::new(1280.0, 900.0), bands),
                ),
            ] {
                for deck in ["a", "b"] {
                    let inner = boxes[&format!("mixer/{deck}/inner")];
                    let eq = boxes[&format!("mixer/{deck}/eq")];
                    let volume_section = boxes[&format!("mixer/{deck}/volume-section")];
                    let fader = boxes[&format!("mixer/{deck}/volume")];
                    assert!(
                        (fader.h - 88.0).abs() < 1e-3,
                        "{label} {bands}-band deck {deck}: expected the 88px fader, got {fader:?}"
                    );
                    assert!(
                        (eq.h - 184.0).abs() < 1e-3,
                        "{label} {bands}-band deck {deck}: EQ height must stay capped at 184px, got {eq:?}"
                    );
                    assert!(
                        (volume_section.h - (inner.h - 184.0)).abs() < 1e-3,
                        "{label} {bands}-band deck {deck}: volume section must receive all height \
                         above 184px EQ cap (inner={inner:?}, eq={eq:?}, volume_section={volume_section:?})"
                    );
                    assert!(
                        (fader.h - (volume_section.h - 16.0)).abs() < 1e-3,
                        "{label} {bands}-band deck {deck}: fader must fill volume section minus \
                         vertical padding (volume_section={volume_section:?}, fader={fader:?})"
                    );
                }
            }
        }
    }
}

mod stage_visibility {
    use std::{collections::BTreeMap, fmt::Write};

    use ::kithara::ui::{
        compile::{CompiledNode, CompiledUi},
        draw::Rect,
        expand::{Binding, ControlSpec, ExpandedNode},
        module::{MeasureAxis, WaveStyle},
        render::{Clock, Ctx, ReadValue, Reads, UiEvent, Walk, WriteValue},
        view,
    };
    use kithara_test_utils::kithara;

    use super::{LAYOUTS, compile_ui, module_root};
    use crate::gui::{
        app::Kithara,
        message::Message,
        reads::ReadRoot,
        rig::Rig,
        ui::{
            cache::DeckLayout,
            events::translate,
            modules::{Modules, Visibility},
        },
    };

    fn viewport(width: f32, height: f32) -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            w: width,
            h: height,
        }
    }

    fn frame<'a: 'r, 'r>(ui: &'a CompiledUi, reads: &'r dyn Reads, rect: Rect) -> Ctx<'a, 'r> {
        Ctx::new(
            ui,
            reads,
            &view::EMPTY,
            ::kithara::ui::builtin::skin_doc(),
            Clock::default(),
        )
        .with_viewport(Some(rect))
    }

    fn window(state: &Kithara) -> Rect {
        let size = state.ui.cache.window.size();
        viewport(size.width, size.height)
    }

    fn switches(mask: u8) -> Modules {
        let mut modules = Modules::default();
        for (index, key) in Modules::ALL.into_iter().enumerate() {
            if mask & (1 << index) != 0 {
                modules.toggle(key);
            }
        }
        modules
    }

    fn layout_edges(node: &CompiledNode, widths: &mut Vec<f32>, heights: &mut Vec<f32>) {
        match node {
            CompiledNode::Split {
                measure, children, ..
            } => {
                for cell in children {
                    let edges = match measure {
                        Some(MeasureAxis::Height) => &mut *heights,
                        _ => &mut *widths,
                    };
                    edges.push(cell.from);
                    edges.extend(cell.until);
                    layout_edges(&cell.node, widths, heights);
                }
            }
            CompiledNode::Optional { child, .. } => layout_edges(child, widths, heights),
            CompiledNode::Adaptive {
                axis, base, steps, ..
            } => {
                for (from, node) in steps {
                    match axis {
                        MeasureAxis::Width => widths.push(*from),
                        _ => heights.push(*from),
                    }
                    layout_edges(node, widths, heights);
                }
                layout_edges(base, widths, heights);
            }
            _ => {}
        }
    }

    fn boundaries(edges: Vec<f32>, minimum: f32) -> Vec<f32> {
        let mut sizes: Vec<_> = edges
            .into_iter()
            .flat_map(|edge| [edge - 1.0, edge, edge + 1.0])
            .filter(|size| *size >= minimum)
            .collect();
        sizes.push(minimum);
        sizes.sort_by(f32::total_cmp);
        sizes.dedup();
        sizes
    }

    fn controls<'a>(
        node: &'a ExpandedNode,
        ctx: Ctx<'a, '_>,
        width: f32,
        out: &mut Vec<&'a ExpandedNode>,
    ) {
        match node {
            ExpandedNode::Optional { block, child } if !ctx.flag(Some(&block.hidden)) => {
                controls(child, ctx, width, out);
            }
            ExpandedNode::Reveal { from, until, child }
                if *from <= width && until.is_none_or(|until| width < until) =>
            {
                controls(child, ctx, width, out);
            }
            ExpandedNode::Row { children, .. }
            | ExpandedNode::Column { children, .. }
            | ExpandedNode::Slot { children, .. }
            | ExpandedNode::Stage { children, .. } => {
                for child in children {
                    controls(child, ctx, width, out);
                }
            }
            ExpandedNode::Pressable { child, .. }
            | ExpandedNode::Scroll { child, .. }
            | ExpandedNode::Object { child, .. }
            | ExpandedNode::Placed { child, .. } => controls(child, ctx, width, out),
            ExpandedNode::Popover { anchor, .. } => controls(anchor, ctx, width, out),
            ExpandedNode::Control { .. } => out.push(node),
            _ => {}
        }
    }

    fn rail<'a>(ui: &'a CompiledUi, drawn: &[&'a ExpandedNode]) -> Vec<&'a str> {
        drawn
            .iter()
            .filter_map(|node| match node {
                ExpandedNode::Control {
                    path,
                    spec: ControlSpec::TabLarge { .. },
                    ..
                } => Some(ui.resolve(*path)),
                _ => None,
            })
            .collect()
    }

    fn check_menu(reads: &dyn Reads, module: &str, on_with_room: (bool, bool), diagnostic: &str) {
        let expected = match on_with_room {
            (false, _) => "off",
            (true, true) => "shown",
            (true, false) => "no room",
        };
        let state = reads.get(&format!("ui.module.state@module={module}"));
        let wanted = Some(ReadValue::Text(expected));
        assert_eq!(state, wanted, "{diagnostic}: {module}");
    }

    fn check_stage(ui: &CompiledUi, state: &Kithara) {
        let (layout, modules) = (state.ui.cache.layout(), &state.ui.cache.modules);
        let rect = window(state);
        let root = ReadRoot::new(state);
        let reads = Walk::new(&root);
        let ctx = frame(ui, &reads, rect);
        let placed = ctx.modules_at(rect);
        let names: Vec<_> = placed.iter().map(|(name, _)| *name).collect();
        let diagnostic = format!("{layout:?} {}x{} {names:?}", rect.w, rect.h);
        let decks = names
            .iter()
            .filter(|name| name.starts_with("deck-"))
            .count();
        let (full, plain) = match layout {
            DeckLayout::Single => (451.0, 40.0),
            DeckLayout::Dual => (493.0, 82.0),
        };
        let console = rect.h >= full;
        let club = console && layout == DeckLayout::Dual && rect.w >= 1156.0;
        let library = rect.h >= 252.0;
        let master = rect.h >= 493.0 && rect.w >= 520.0;
        for (module, room) in [
            ("ov", console),
            ("mix", club),
            ("lib", library),
            ("master", master),
        ] {
            check_menu(&reads, module, (modules.is_on(module), room), &diagnostic);
        }
        let overview = console && modules.is_on("ov");
        let band = master && modules.is_on("master");
        for (name, expected) in [
            ("deck-a", console),
            ("bar", console),
            ("overview", overview && !band),
            ("band", band),
            ("library", library && modules.is_on("lib")),
            ("deck-b", club),
            ("mixer", club && modules.is_on("mix")),
        ] {
            assert_eq!(
                names.contains(&name),
                expected,
                "{diagnostic}: stage membership of {name}"
            );
        }
        if let Some((_, deck)) = placed.iter().find(|(name, _)| *name == "deck-a") {
            let above = match (band, overview) {
                (true, _) => 82.0,
                (false, true) => plain,
                (false, false) => 0.0,
            };
            assert_eq!(deck.y, 42.0 + above, "{diagnostic}: top of the console");
        }

        assert!(
            !names.contains(&"mixer") || decks == 2,
            "{diagnostic}: mixer without two decks"
        );
        assert_ne!(
            names.contains(&"micro-bar"),
            names.contains(&"bar"),
            "{diagnostic}: bar handoff"
        );
        let mut drawn = Vec::new();
        for (name, bounds) in &placed {
            controls(module_root(ui, name), ctx, bounds.w, &mut drawn);
        }
        assert_eq!(
            rail(ui, &drawn),
            if band && overview {
                vec!["band/rail/waves", "band/rail/master"]
            } else {
                Vec::new()
            },
            "{diagnostic}: tabs of the band"
        );
        let mut views = BTreeMap::new();
        let mut play = false;
        let mut track = false;
        let mut menu = false;
        let mut window = false;
        for node in drawn {
            let ExpandedNode::Control {
                path,
                spec,
                read,
                write,
                ..
            } = node
            else {
                unreachable!("controls returns leaves")
            };
            let path = ui.resolve(*path);
            menu |= path.ends_with("burger-icon");
            window |= matches!(spec, ControlSpec::WindowControls { .. });
            track |= read
                .as_ref()
                .is_some_and(|read| ui.resolve(read.id) == "deck.track.title");
            if let ControlSpec::Wave { style, .. } = spec {
                track = true;
                let kind = if *style == WaveStyle::Hero {
                    "detail"
                } else {
                    "overview"
                };
                let key = (
                    kind,
                    ui.resolve(read.as_ref().expect("wave has a data binding").key),
                );
                if let Some(previous) = views.insert(key, path) {
                    panic!("{diagnostic}: duplicate {key:?}: {previous} and {path}");
                }
            }
            if let Some(write) = write {
                let id = ui.resolve(write.id);
                if id == "deck.transport.toggle_play" {
                    play = true;
                    let key = ("transport", ui.resolve(write.key));
                    if let Some(previous) = views.insert(key, path) {
                        panic!("{diagnostic}: duplicate transport: {previous} and {path}");
                    }
                }
            }
            if matches!(
                spec,
                ControlSpec::Fader { .. } | ControlSpec::VuVertical { .. }
            ) {
                assert!(
                    decks >= 2,
                    "{diagnostic}: channel fader {path} without two decks"
                );
            }
        }
        if console {
            let behind =
                band && ctx.get("ui.band.selected@module=ov") != Some(ReadValue::Bool(true));
            for letter in layout.letters() {
                let wave = format!("deck.playback.waveform@deck={letter}");
                assert_eq!(
                    views.contains_key(&("overview", wave.as_str())),
                    overview && !behind,
                    "{diagnostic}: overview of deck {letter}"
                );
            }
        }
        assert!(
            play && track && menu && window,
            "{diagnostic}: missing floor play={play} track={track} menu={menu} window={window}"
        );
    }

    #[kithara::test(timeout(Long))]
    fn every_layout_boundary_and_switch_combination_preserves_the_contract() {
        let mut rig = Rig::offline();
        for layout in LAYOUTS {
            let ui = compile_ui(layout).unwrap();
            let mut widths = vec![
                320.0, 390.0, 420.0, 520.0, 540.0, 640.0, 740.0, 860.0, 1120.0, 1250.0,
            ];
            let mut heights = vec![451.0, 493.0];
            layout_edges(&ui.root, &mut widths, &mut heights);
            let widths = boundaries(widths, ui.min.w.min());
            let heights = boundaries(heights, ui.min.h.min());
            rig.ui.ui.cache.set_layout(layout);
            for mask in 0..1 << Modules::ALL.len() {
                rig.ui.ui.cache.modules = switches(mask);
                for width in &widths {
                    for height in &heights {
                        let size = iced::Size::new(*width, *height);
                        rig.ui.ui.cache.window.set_size(size);
                        check_stage(&ui, &rig.ui);
                    }
                }
            }
        }
    }

    #[derive(Debug, PartialEq)]
    struct Picture<'ui> {
        modules: Vec<(&'ui str, Rect)>,
        controls: Vec<[&'ui str; 3]>,
    }

    impl Picture<'_> {
        fn draws(&self, prefix: &str) -> bool {
            self.controls.iter().any(|row| row[0].starts_with(prefix))
        }
    }

    fn picture<'a>(ui: &'a CompiledUi, state: &Kithara) -> Picture<'a> {
        let rect = window(state);
        let root = ReadRoot::new(state);
        let reads = Walk::new(&root);
        let ctx = frame(ui, &reads, rect);
        let modules = ctx.modules_at(rect);
        let mut drawn = Vec::new();
        for (name, bounds) in &modules {
            controls(module_root(ui, name), ctx, bounds.w, &mut drawn);
        }
        let key = |binding: &Option<Binding>| {
            binding
                .as_ref()
                .map_or("", |binding| ui.resolve(binding.key))
        };
        let controls = drawn
            .into_iter()
            .filter_map(|node| match node {
                ExpandedNode::Control {
                    path, read, write, ..
                } => Some([ui.resolve(*path), key(read), key(write)]),
                _ => None,
            })
            .collect();
        Picture { modules, controls }
    }

    #[kithara::test(native, timeout(Long))]
    fn a_band_tab_changes_the_front_and_nothing_else() {
        fn press(rig: &mut Rig, key: &str) {
            let event = UiEvent::Write {
                key: key.to_owned(),
                value: WriteValue::Trigger,
            };
            assert!(translate(&mut rig.ui, event).is_none(), "{key} stays local");
        }

        fn resize(rig: &mut Rig, width: f32) {
            let size = iced::Size::new(width, 760.0);
            rig.ui.ui.cache.window.set_size(size);
        }

        let mut rig = Rig::offline();
        for layout in LAYOUTS {
            let ui = compile_ui(layout)
                .unwrap_or_else(|error| panic!("{layout:?} layout must compile: {error}"));
            rig.ui.ui.cache.set_layout(layout);
            resize(&mut rig, 1280.0);
            let waves = picture(&ui, &rig.ui);
            let tab = |path: &str| {
                let bound = waves.controls.iter().find(|bound| bound[0] == path);
                let [_, read, write] = *bound.unwrap_or_else(|| panic!("{path} is drawn"));
                (read, write)
            };
            let (waves_read, waves_press) = tab("band/rail/waves");
            let (master_read, master_press) = tab("band/rail/master");
            assert!(rig.flag(waves_read) && !rig.flag(master_read));

            press(&mut rig, master_press);
            assert!(!rig.flag(waves_read) && rig.flag(master_read));
            let master = picture(&ui, &rig.ui);
            assert_eq!(master.modules, waves.modules, "{layout:?} tab");
            assert!(!master.draws("band/front/ov/"), "{layout:?}: {master:?}");
            check_stage(&ui, &rig.ui);
            press(&mut rig, master_press);
            assert_eq!(picture(&ui, &rig.ui), master, "{layout:?}: a second press");

            resize(&mut rig, 519.0);
            let narrow = picture(&ui, &rig.ui);
            assert!(narrow.modules.iter().any(|(name, _)| *name == "overview"));
            resize(&mut rig, 1280.0);
            assert_eq!(picture(&ui, &rig.ui), master, "{layout:?}: room returns");

            for module in ["ov", "master"] {
                let toggle = format!("ui.module.toggle@module={module}");
                press(&mut rig, &toggle);
                let sole = picture(&ui, &rig.ui);
                assert!(!sole.draws("band/rail/"), "{layout:?}: {sole:?}");
                press(&mut rig, &toggle);
                let restored = picture(&ui, &rig.ui);
                assert_eq!(restored, master, "{layout:?}: {module} returns");
            }

            press(&mut rig, waves_press);
            press(&mut rig, waves_press);
            assert_eq!(picture(&ui, &rig.ui), waves, "{layout:?}: the round trip");
        }
    }

    #[kithara::test]
    #[should_panic(expected = "duplicate")]
    fn the_stage_check_names_a_duplicate_view_even_when_the_control_paths_differ() {
        fn duplicate_read(node: &mut ExpandedNode, source: &::kithara::ui::expand::Binding) {
            match node {
                ExpandedNode::Row { children, .. } | ExpandedNode::Column { children, .. } => {
                    for child in children {
                        duplicate_read(child, source);
                    }
                }
                ExpandedNode::Control {
                    spec: ControlSpec::Wave { .. },
                    read,
                    ..
                } => *read = Some(source.clone()),
                _ => {}
            }
        }
        let mut ui = compile_ui(DeckLayout::Dual).unwrap();
        let mut source = None;
        super::each_expanded(module_root(&ui, "overview"), &mut |node| {
            if let ExpandedNode::Control {
                spec: ControlSpec::Wave { .. },
                read,
                ..
            } = node
                && source.is_none()
            {
                source = read.clone();
            }
        });
        let source = source.expect("overview declares its data source");
        let mut stack = vec![&mut ui.root];
        while let Some(node) = stack.pop() {
            match node {
                CompiledNode::Split { children, .. } => {
                    stack.extend(children.iter_mut().map(|cell| &mut cell.node));
                }
                CompiledNode::Optional { child, .. } => stack.push(child),
                CompiledNode::Module { root, .. } => duplicate_read(root, &source),
                _ => {}
            }
        }
        let mut rig = Rig::offline();
        rig.ui.ui.cache.modules.toggle("master");
        check_stage(&ui, &rig.ui);
    }

    #[kithara::test]
    fn module_state_distinguishes_user_off_and_no_room_and_restores_on_grow() {
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let mut modules = Modules::default();
        for (width, height, expected) in [
            (1155.0, 760.0, Visibility::NoRoom),
            (1156.0, 760.0, Visibility::Shown),
            (1280.0, 492.0, Visibility::NoRoom),
            (1280.0, 493.0, Visibility::Shown),
        ] {
            let rect = viewport(width, height);
            let placed = frame(&ui, &modules, rect)
                .modules_at(rect)
                .iter()
                .any(|(name, _)| *name == "mixer");
            assert_eq!(modules.state("mix", placed), expected);
            assert!(modules.is_on("mix"));
        }
        modules.toggle("mix");
        let rect = viewport(1600.0, 900.0);
        assert_eq!(modules.state("mix", false), Visibility::Off);
        assert!(
            frame(&ui, &modules, rect)
                .modules_at(rect)
                .iter()
                .all(|(name, _)| *name != "mixer")
        );
    }

    #[kithara::test]
    fn hiding_the_library_gives_its_space_to_the_decks_without_a_gap() {
        for layout in LAYOUTS {
            let ui = compile_ui(layout).unwrap();
            let rect = viewport(1280.0, 760.0);
            let mut modules = Modules::default();
            let before = frame(&ui, &modules, rect).modules_at(rect);
            let before_deck = before.iter().find(|(name, _)| *name == "deck-a").unwrap().1;
            modules.toggle("lib");
            let after = frame(&ui, &modules, rect).modules_at(rect);
            let deck = after.iter().find(|(name, _)| *name == "deck-a").unwrap().1;
            assert!(deck.h > before_deck.h);
            assert!((deck.y + deck.h - rect.h).abs() < 0.01);
            assert!(after.iter().all(|(name, _)| *name != "library"));
        }
    }

    #[kithara::test]
    fn compact_controls_reveal_in_priority_order_and_progress_yields_to_wave() {
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let modules = Modules::default();
        for width in [
            280.0, 319.0, 320.0, 419.0, 420.0, 539.0, 540.0, 639.0, 640.0, 739.0, 740.0, 859.0,
            860.0, 920.0,
        ] {
            let ctx = frame(&ui, &modules, viewport(width, 42.0));
            let mut drawn = Vec::new();
            controls(module_root(&ui, "micro-bar"), ctx, width, &mut drawn);
            let names: Vec<_> = drawn
                .iter()
                .filter_map(|node| match node {
                    ExpandedNode::Control { path, .. } => Some(ui.resolve(*path)),
                    _ => None,
                })
                .collect();
            for (threshold, path) in [
                (0.0, "micro-bar/tag"),
                (320.0, "micro-bar/prev"),
                (320.0, "micro-bar/next"),
                (420.0, "micro-bar/volume"),
                (540.0, "micro-bar/wave"),
                (640.0, "micro-bar/remain"),
                (740.0, "micro-bar/quality/value"),
                (860.0, "micro-bar/bpm"),
                (860.0, "micro-bar/sync"),
            ] {
                assert_eq!(
                    names.contains(&path),
                    width >= threshold,
                    "{width}: {path}, {names:?}"
                );
            }
            assert_eq!(names.contains(&"micro-bar/progress"), width < 540.0);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod drag_layout {
        use iced::{Rectangle, advanced::layout::Layout};
        use kithara::ui::{
            compile::{CompiledNode, CompiledUi},
            expand::{ControlSpec, ExpandedNode},
            module::ChromeStyle,
            render::Ctx,
        };

        fn compiled_hidden(node: &CompiledNode, ctx: Ctx<'_, '_>) -> bool {
            matches!(
                node,
                CompiledNode::Optional { block, .. } if ctx.flag(Some(&block.hidden))
            )
        }

        fn expanded_hidden(node: &ExpandedNode, ctx: Ctx<'_, '_>) -> bool {
            matches!(
                node,
                ExpandedNode::Optional { block, .. } if ctx.flag(Some(&block.hidden))
            )
        }

        fn expanded_drag_bounds(
            node: &ExpandedNode,
            layout: Layout<'_>,
            ctx: Ctx<'_, '_>,
        ) -> Option<Rectangle> {
            match node {
                ExpandedNode::Control {
                    spec: ControlSpec::WindowDrag,
                    ..
                } => Some(layout.bounds()),
                ExpandedNode::Row {
                    size,
                    frame,
                    surface,
                    children,
                    ..
                }
                | ExpandedNode::Column {
                    size,
                    frame,
                    surface,
                    children,
                    ..
                } => {
                    let mut content = layout;
                    if size.is_some() {
                        content = content.children().next()?;
                    }
                    if surface.is_some() {
                        content = content.children().next()?;
                    }
                    if frame.is_some() {
                        content = content.children().next()?.children().next()?;
                    }
                    let flex = content.children().next()?;
                    children
                        .iter()
                        .filter(|child| !expanded_hidden(child, ctx))
                        .zip(flex.children())
                        .find_map(|(child, child_layout)| {
                            expanded_drag_bounds(child, child_layout, ctx)
                        })
                }
                ExpandedNode::Optional { child, .. } => expanded_drag_bounds(child, layout, ctx),
                ExpandedNode::Reveal { child, .. } => {
                    let bounds = layout.bounds();
                    (bounds.width > 0.0 && bounds.height > 0.0)
                        .then(|| expanded_drag_bounds(child, layout, ctx))
                        .flatten()
                }
                _ => None,
            }
        }

        pub(super) fn module_drag_bounds(
            ui: &CompiledUi,
            node: &CompiledNode,
            layout: Layout<'_>,
            ctx: Ctx<'_, '_>,
        ) -> Option<Rectangle> {
            match node {
                CompiledNode::Split { children, .. } => {
                    let flex = layout.children().next()?;
                    children
                        .iter()
                        .filter(|cell| !compiled_hidden(&cell.node, ctx))
                        .zip(flex.children())
                        .find_map(|(cell, child_layout)| {
                            module_drag_bounds(ui, &cell.node, child_layout, ctx)
                        })
                }
                CompiledNode::Optional { child, .. } => module_drag_bounds(ui, child, layout, ctx),
                CompiledNode::Module {
                    instance,
                    chrome,
                    drop,
                    root,
                    ..
                } if ui.resolve(*instance) == "micro-bar" => {
                    let shell = if *drop {
                        layout.children().next()?
                    } else {
                        layout
                    };
                    let root_layout = match chrome {
                        ChromeStyle::Plain => shell,
                        ChromeStyle::Frame => shell.children().next()?.children().next()?,
                        ChromeStyle::Full => shell
                            .children()
                            .next()?
                            .children()
                            .next()?
                            .children()
                            .nth(2)?
                            .children()
                            .next()?,
                        _ => return None,
                    };
                    expanded_drag_bounds(root, root_layout, ctx)
                }
                _ => None,
            }
        }
    }

    #[kithara::test(native)]
    fn the_micro_bar_keeps_a_nonzero_drag_region_at_minimum_size() {
        use ::kithara::ui::{
            builtin,
            render::{
                fonts::{SANS, load_once},
                tree,
            },
        };
        use iced::{
            Renderer, Size,
            advanced::{
                layout::{Layout, Limits},
                renderer::Headless,
                widget::Tree,
            },
        };

        load_once().expect("toolkit fonts load");
        let renderer =
            futures::executor::block_on(Renderer::new(SANS, 14.0.into(), Some("tiny-skia")))
                .expect("software renderer");
        let skin = builtin::skin();

        for layout in LAYOUTS {
            let ui = compile_ui(layout).unwrap();
            let modules = Modules::default();
            let rect = viewport(ui.min.w.min(), ui.min.h.min());
            let ctx = Ctx::new(
                &ui,
                &modules,
                &view::EMPTY,
                skin.document(),
                Clock::default(),
            )
            .with_viewport(Some(rect));
            let placed = ctx.modules_at(rect);
            let (_, bounds) = placed
                .iter()
                .find(|(name, _)| *name == "micro-bar")
                .unwrap();

            let mut element = tree::render(&ui.root, ctx, skin);
            let mut widget_tree = Tree::new(element.as_widget());
            let root_node = element.as_widget_mut().layout(
                &mut widget_tree,
                &renderer,
                &Limits::new(Size::ZERO, Size::new(rect.w, rect.h)),
            );
            let root_layout = Layout::new(&root_node);
            let content = if ui.resize_edges {
                root_layout.children().next().expect("window host layer")
            } else {
                root_layout
            };
            let drag = drag_layout::module_drag_bounds(&ui, &ui.root, content, ctx)
                .expect("compact window must resolve a WindowDrag layout");
            assert!(
                drag.width > 0.0 && drag.width <= bounds.w,
                "{layout:?}: drag width must be strictly positive within micro-bar: {drag:?} in {bounds:?}"
            );
            assert!(
                drag.height > 0.0 && drag.height <= bounds.h,
                "{layout:?}: drag height must be strictly positive within micro-bar: {drag:?} in {bounds:?}"
            );
        }
    }

    #[kithara::test]
    fn listen_mode_never_shows_compact_bpm_or_sync() {
        struct Listen(Modules);

        impl ::kithara::ui::render::Reads for Listen {
            fn get(&self, key: &str) -> Option<::kithara::ui::render::ReadValue<'_>> {
                if key == "ui.layout.selected@layout=1" {
                    return Some(::kithara::ui::render::ReadValue::Bool(true));
                }
                ::kithara::ui::render::Reads::get(&self.0, key)
            }
        }
        let ui = compile_ui(DeckLayout::Single).unwrap();
        let reads = Listen(Modules::default());
        for width in [859.0, 860.0, 861.0, 1280.0] {
            let ctx = Ctx::new(
                &ui,
                &reads,
                &view::EMPTY,
                ::kithara::ui::builtin::skin_doc(),
                Clock::default(),
            )
            .with_viewport(Some(viewport(width, 42.0)));
            let mut drawn = Vec::new();
            controls(module_root(&ui, "micro-bar"), ctx, width, &mut drawn);
            for node in drawn {
                if let ExpandedNode::Control { path, .. } = node {
                    assert!(!["micro-bar/bpm", "micro-bar/sync"].contains(&ui.resolve(*path)));
                }
            }
        }
    }

    fn stage_table() -> String {
        let mut table = String::from(
            "<!-- Generated by stage_visibility::stage_table from the shipped documents. -->\n\n| Layout | Width | Height | Placed modules |\n| --- | ---: | ---: | --- |\n",
        );
        let mut rig = Rig::offline();
        for layout in LAYOUTS {
            let ui = compile_ui(layout).unwrap();
            rig.ui.ui.cache.set_layout(layout);
            let heights: &[f32] = match layout {
                DeckLayout::Single => &[42.0, 252.0, 451.0, 493.0],
                DeckLayout::Dual => &[42.0, 252.0, 493.0],
            };
            for height in heights {
                for width in [280.0, 540.0, 1108.0] {
                    let size = iced::Size::new(width, *height);
                    rig.ui.ui.cache.window.set_size(size);
                    let names: Vec<_> = picture(&ui, &rig.ui)
                        .modules
                        .into_iter()
                        .map(|(name, _)| name)
                        .collect();
                    writeln!(
                        table,
                        "| {layout:?} | {width} | {height} | {} |",
                        names.join(", ")
                    )
                    .unwrap();
                }
            }
        }
        table
    }

    #[kithara::test]
    fn the_design_system_table_matches_the_checked_stage_walk() {
        assert_eq!(
            stage_table(),
            include_str!("../../../assets/ui/stage-table.md")
        );
    }

    #[kithara::test(native, timeout(Long))]
    fn the_module_menu_reads_live_placement_without_changing_user_switches() {
        use ::kithara::ui::render::{ReadValue, Reads, Walk};

        use crate::gui::reads::ReadRoot;

        let mut rig = Rig::offline();
        for (width, expected) in [
            (1155.0, "no room"),
            (1156.0, "shown"),
            (1155.0, "no room"),
            (1280.0, "shown"),
        ] {
            rig.ui
                .ui
                .cache
                .window
                .set_size(iced::Size::new(width, 760.0));
            let root = ReadRoot::new(&rig.ui);
            let reads = Walk::new(&root);
            assert_eq!(
                reads.get("ui.module.state@module=mix"),
                Some(ReadValue::Text(expected))
            );
            assert_eq!(
                reads.get("ui.module.on@module=mix"),
                Some(ReadValue::Bool(true))
            );
        }
        rig.ui.ui.cache.modules.toggle("mix");
        let root = ReadRoot::new(&rig.ui);
        let reads = Walk::new(&root);
        assert_eq!(
            reads.get("ui.module.state@module=mix"),
            Some(ReadValue::Text("off"))
        );
    }

    #[kithara::test(native)]
    fn recording_gain_writes_accept_scalar_and_step() {
        let mut rig = Rig::offline();
        let key = "recording.gain.set";
        let scalar = translate(
            &mut rig.ui,
            UiEvent::Write {
                value: WriteValue::Scalar(0.5),
                key: key.into(),
            },
        );
        let step = translate(
            &mut rig.ui,
            UiEvent::Write {
                value: WriteValue::Step(1.0),
                key: key.into(),
            },
        );
        assert!(
            matches!(scalar, Some(Message::RecordingSetGain(g)) if (g - 0.5).abs() < f32::EPSILON)
        );
        assert!(matches!(step, Some(Message::RecordingSetGain(g)) if (g - 1.05).abs() < 1e-5));
    }
}

#[kithara::test]
fn app_menu_recording_lan_and_library_registration_work() {
    for layout in LAYOUTS {
        let ui = compile_ui(layout).unwrap();
        let pressed = pressables(&ui);
        for p in [
            ("bar/menu/record", "recording.toggle"),
            ("bar/menu/record-cut", "recording.cut"),
            ("bar/menu/record-clip", "recording.clear_clip"),
            ("bar/menu/cast-lan", "broadcast.toggle_lan"),
            ("bar/menu/cast-copy", "broadcast.copy_url"),
            ("bar/menu/cast", "broadcast.toggle"),
        ] {
            assert!(pressed.contains(&p), "{layout:?}: missing {p:?}");
        }
        let guarded = guarded_by(&ui, "broadcast.hidden");
        assert!(!guarded.contains(&"bar/menu/record"));
        assert!(guarded.contains(&"bar/menu/cast-lan") && guarded.contains(&"bar/menu/cast-copy"));
    }
    let (_, mut lib) =
        test_fixture::mount(None, vec![StartupSource::registered(Vec::new())]).expect("mount");
    let path = Path::new("/tmp/kithara-take.wav");
    assert!(lib.register_recording(path) && !lib.register_recording(path));
    let at = lib.index_of("startup").expect("startup");
    assert_eq!(lib.source(at).expect("page").rows(None).len(), 1);
}

mod open_url_and_notice {
    use std::collections::BTreeSet;

    use ::kithara::{
        play::{SourceFailure, SourceFailureKind},
        queue::TrackStatus,
        ui::render::{ReadValue, Reads, TableValue, UiEvent, Walk, WriteValue},
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{engine::Envelope, gui::rig::Rig};

    fn bindings(ui: &CompiledUi) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        each_node(ui, &mut |node| match node {
            ExpandedNode::Control { read, write, .. } => {
                for binding in [read.as_ref(), write.as_ref()].into_iter().flatten() {
                    keys.insert(ui.resolve(binding.key).to_owned());
                }
            }
            ExpandedNode::Pressable { press, .. } => {
                keys.insert(ui.resolve(press.key).to_owned());
            }
            ExpandedNode::Modal { open, .. } => {
                keys.insert(ui.resolve(open.key).to_owned());
            }
            ExpandedNode::Optional { block, .. } => {
                keys.insert(ui.resolve(block.hidden.key).to_owned());
            }
            ExpandedNode::Row {
                active: Some(active),
                ..
            } => {
                keys.insert(ui.resolve(active.key).to_owned());
            }
            _ => {}
        });
        keys
    }

    fn write(rig: &mut Rig, key: &str, value: WriteValue) {
        let message = translate(
            &mut rig.ui,
            UiEvent::Write {
                key: key.to_owned(),
                value,
            },
        );
        assert!(
            message.is_none(),
            "{key} is answered on the UI write path: {message:?}"
        );
    }

    fn drain(rig: &mut Rig) -> Vec<Envelope> {
        let mut envelopes = Vec::new();
        while let Ok(envelope) = rig.commands.try_recv() {
            envelopes.push(envelope);
        }
        envelopes
    }

    fn recent_urls(rig: &Rig) -> Vec<String> {
        let root = ReadRoot::new(&rig.ui);
        match Walk::new(&root).get("ui.open_url.recent") {
            Some(ReadValue::Table(rows)) => rows
                .iter()
                .filter_map(|row| {
                    row.cells().iter().find_map(|cell| match cell.value() {
                        TableValue::Text(url) if cell.id() == "url" => Some(url.to_string()),
                        _ => None,
                    })
                })
                .collect(),
            other => panic!("ui.open_url.recent reads {other:?}, not a table"),
        }
    }

    fn open_invalid(rig: &mut Rig, input: &str) {
        write(rig, "ui.open_url.show", WriteValue::Trigger);
        assert!(flag(&rig.ui, "ui.open_url.open"));
        write(
            rig,
            "ui.open_url.set_input",
            WriteValue::Text(input.to_owned()),
        );
        write(rig, "ui.open_url.submit", WriteValue::Trigger);
        assert!(flag(&rig.ui, "ui.open_url.open"));
        assert!(!flag(&rig.ui, "ui.open_url.error_hidden"));
        assert!(
            rig.text("ui.open_url.error")
                .is_some_and(|error| !error.is_empty()),
            "an invalid submit leaves a non-empty error"
        );
    }

    fn submit_stream_to_deck_b(rig: &mut Rig) -> String {
        write(rig, "ui.open_url.show", WriteValue::Trigger);
        write(rig, "ui.open_url.select_deck@deck=b", WriteValue::Trigger);
        write(
            rig,
            "ui.open_url.set_input",
            WriteValue::Text("https://example.com/live.m3u8".to_owned()),
        );
        write(rig, "ui.open_url.submit", WriteValue::Trigger);
        recent_urls(rig)
            .into_iter()
            .next()
            .expect("a successful submit records the recent URL")
    }

    #[kithara::test(native, timeout(Long))]
    fn both_layouts_compile_open_url_and_notice_bindings() {
        for layout in LAYOUTS {
            let ui = compile_ui(layout).unwrap_or_else(|error| {
                panic!("{layout:?} compiles with app-open-url.kmodule.ron: {error}")
            });
            let keys = bindings(&ui);
            for key in [
                "ui.notice.hidden",
                "ui.notice.text",
                "ui.notice.dismiss",
                "ui.open_url.open",
                "ui.open_url.show",
                "ui.open_url.close",
                "ui.open_url.input",
                "ui.open_url.set_input",
                "ui.open_url.error_hidden",
                "ui.open_url.error",
                "ui.open_url.deck_a",
                "ui.open_url.deck_b",
                "ui.open_url.select_deck@deck=a",
                "ui.open_url.select_deck@deck=b",
                "ui.open_url.recent",
                "ui.open_url.select_recent",
                "ui.open_url.submit",
            ] {
                assert!(
                    keys.contains(key),
                    "{layout:?}: missing binding {key} in {keys:?}"
                );
            }
            let mut modal = false;
            each_node(&ui, &mut |node| {
                if let ExpandedNode::Modal { open, .. } = node
                    && ui.resolve(open.key) == "ui.open_url.open"
                {
                    modal = true;
                }
            });
            assert!(
                modal,
                "{layout:?}: compiled UI includes the open-url modal from app-open-url.kmodule.ron"
            );
        }
    }

    #[kithara::test(native, timeout(Long))]
    fn invalid_or_empty_open_url_submit_keeps_the_modal_open() {
        let mut rig = Rig::offline();
        open_invalid(&mut rig, "not a url");
        write(&mut rig, "ui.open_url.close", WriteValue::Trigger);
        open_invalid(&mut rig, "");
        write(
            &mut rig,
            "ui.open_url.set_input",
            WriteValue::Text("   ".to_owned()),
        );
        write(&mut rig, "ui.open_url.submit", WriteValue::Trigger);
        assert!(flag(&rig.ui, "ui.open_url.open"));
        assert!(!flag(&rig.ui, "ui.open_url.error_hidden"));
        assert!(
            rig.text("ui.open_url.error")
                .is_some_and(|error| !error.is_empty()),
            "a blank submit leaves a non-empty error"
        );
        assert!(drain(&mut rig).is_empty());
    }

    #[kithara::test(native, timeout(Long))]
    fn valid_open_url_submit_loads_deck_b_and_records_recent() {
        let mut rig = Rig::offline();
        rig.pump();
        let deck_b = rig.deck("b");
        let recorded = submit_stream_to_deck_b(&mut rig);

        assert!(!flag(&rig.ui, "ui.open_url.open"));
        assert!(
            recent_urls(&rig)
                .iter()
                .any(|url| url == "https://example.com/live.m3u8" || url == &recorded),
            "ui.open_url.recent contains the submitted URL"
        );
        let loaded = drain(&mut rig);
        assert!(
            loaded.iter().any(|envelope| matches!(
                &envelope.command,
                Command::LoadOntoDeck { deck, track, .. }
                    if *deck == deck_b && track.source == recorded
            )),
            "submit dispatches LoadOntoDeck for deck B: {loaded:?}"
        );
        for envelope in loaded {
            rig.engine.apply(envelope);
        }
        rig.until(
            "deck B receives the submitted URL",
            Rig::DEADLINE,
            |rig| {
                rig.pump();
            },
            |rig| rig.queues[1].tracks().len() == 1,
        );
        assert!(rig.queues[0].tracks().is_empty());
    }

    #[kithara::test(native, timeout(Long))]
    fn deck_b_source_failure_surfaces_a_typed_notice_without_interrupting_deck_a() {
        let mut rig = Rig::offline();
        rig.pump();
        let recorded = submit_stream_to_deck_b(&mut rig);
        for envelope in drain(&mut rig) {
            rig.engine.apply(envelope);
        }
        rig.until(
            "deck B receives the submitted URL",
            Rig::DEADLINE,
            |rig| {
                rig.pump();
            },
            |rig| !rig.queues[1].tracks().is_empty(),
        );

        let mut entry = rig.queues[1]
            .tracks()
            .into_iter()
            .next()
            .expect("deck B holds the submitted stream");
        entry.url = Some(recorded);
        entry.status = TrackStatus::Failed(SourceFailure::new(
            SourceFailureKind::TransientNetwork,
            "timed out",
        ));
        rig.shows("b", |deck| {
            deck.tracks = vec![entry];
            deck.current_track_index = Some(0);
        });
        rig.shows("a", |deck| {
            deck.playing = true;
        });
        rig.ui.refresh();

        assert!(!flag(&rig.ui, "ui.notice.hidden"));
        assert_eq!(
            rig.text("ui.notice.text").as_deref(),
            Some("Network error: timed out")
        );
        assert!(
            flag(&rig.ui, "deck.playback.playing@deck=a"),
            "deck A playback stays up while deck B reports the typed failure"
        );
        assert!(
            rig.queues[0]
                .tracks()
                .iter()
                .all(|track| track.url.as_deref() != Some("https://example.com/live.m3u8")),
            "the failed URL must not land on deck A"
        );

        write(&mut rig, "ui.notice.dismiss", WriteValue::Trigger);
        assert!(flag(&rig.ui, "ui.notice.hidden"));
    }

    #[kithara::test(native, timeout(Long))]
    fn dismissing_the_notice_hides_it() {
        let mut rig = Rig::offline();
        rig.ui
            .ui
            .cache
            .set_notice(Some("Network error: timed out".to_owned()));
        assert!(!flag(&rig.ui, "ui.notice.hidden"));

        write(&mut rig, "ui.notice.dismiss", WriteValue::Trigger);
        assert!(flag(&rig.ui, "ui.notice.hidden"));
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod size_stability {
    use std::collections::BTreeMap;

    use ::kithara::ui::{
        compile::compile,
        draw::Rect,
        expand::MeasureSpec,
        ids::EndpointId,
        module::{ChromeStyle, ViewSet},
        registry::EndpointDesc,
        render::{
            StereoLevels, TableCell, TableRow,
            fonts::{SANS, load_once},
        },
    };
    use iced::{
        Event, Point, Rectangle, Renderer, Size, Vector,
        advanced::{
            Shell, clipboard,
            layout::{Layout, Limits},
            overlay::Nested,
            renderer::Headless,
            widget::Tree,
        },
        mouse,
    };

    use super::*;

    #[derive(Clone)]
    struct LiveReads {
        layout: DeckLayout,
        load: f64,
        clock_bpm: String,
        tempo: String,
        bpm: String,
        remain: String,
        hint: String,
        version: String,
        window_count: String,
        modules_count: String,
        layouts_active: String,
        module_state: String,
        quality: String,
        signal_path: String,
        on_air: bool,
        playing: bool,
        devices: [TableRow<'static>; 1],
        setting: &'static str,
        refusal: &'static str,
        pending: bool,
        key: &'static str,
        transpose: &'static str,
        gain: f64,
        front: &'static str,
        choice: &'static str,
        limiter: Limiter,
    }

    #[derive(Clone)]
    struct Limiter {
        ceiling: f64,
        caption: &'static str,
        protection: &'static str,
        enabled: bool,
        reducing: bool,
    }

    impl LiveReads {
        fn compact() -> Self {
            Self {
                layout: DeckLayout::Dual,
                load: 0.05,
                clock_bpm: "60.00".to_owned(),
                tempo: "+0.0%".to_owned(),
                bpm: "70.00".to_owned(),
                remain: "-00:05".to_owned(),
                hint: "OFF".to_owned(),
                version: "0.1.0".to_owned(),
                window_count: "1 WINDOW".to_owned(),
                modules_count: "2 OF 11".to_owned(),
                layouts_active: "CLUB".to_owned(),
                module_state: "OFF".to_owned(),
                quality: "AUTO".to_owned(),
                signal_path: "SHARED".to_owned(),
                on_air: false,
                playing: false,
                devices: [TableRow::new(
                    vec![TableCell::text("name", "System Default")],
                    true,
                )],
                setting: "A",
                refusal: "",
                pending: false,
                key: "",
                transpose: "",
                gain: 0.0,
                front: "ov",
                choice: "eq",
                limiter: Limiter {
                    ceiling: 1.0,
                    caption: "0.0 dB",
                    protection: "ON",
                    enabled: true,
                    reducing: false,
                },
            }
        }

        fn effects(&self, id: &str, named: bool) -> Option<ReadValue<'_>> {
            match id {
                "rack.slot" => Some(ReadValue::Scalar(0.0)),
                "rack.control" | "mixer.route" | "mixer.filter" => {
                    Some(ReadValue::Scalar(self.gain))
                }
                "rack.caption" => Some(ReadValue::Text(if self.playing { "100%" } else { "1%" })),
                "master.limiter.ceiling" => Some(ReadValue::Scalar(self.limiter.ceiling)),
                "master.limiter.caption" => Some(ReadValue::Text(self.limiter.caption)),
                "master.limiter.protection" => Some(ReadValue::Text(self.limiter.protection)),
                "master.limiter.enabled" => Some(ReadValue::Bool(self.limiter.enabled)),
                "master.limiter.reducing" => Some(ReadValue::Bool(self.limiter.reducing)),
                "master.slot.selected" => Some(ReadValue::Bool(named)),
                "master.slot.absent" => Some(ReadValue::Bool(!named)),
                _ => None,
            }
        }

        fn wide() -> Self {
            Self {
                layout: DeckLayout::Dual,
                load: 1.00,
                clock_bpm: "180.00".to_owned(),
                tempo: "-100.0%".to_owned(),
                bpm: "180.00".to_owned(),
                remain: "-12:34".to_owned(),
                hint: "AUDIO LIVE".to_owned(),
                version: "10.12.3".to_owned(),
                window_count: "3 WINDOWS".to_owned(),
                modules_count: "11 OF 11".to_owned(),
                layouts_active: "STUDIO - 4 DECKS + VST".to_owned(),
                module_state: "OPEN".to_owned(),
                quality: "AUTO\u{b7}320k".to_owned(),
                signal_path: "BIT-PERFECT".to_owned(),
                on_air: true,
                playing: true,
                devices: [TableRow::new(
                    vec![TableCell::text("name", "Scarlett 4i4 USB")],
                    true,
                )],
                setting: "/Music/Live recordings/Long session name that exceeds the available value column/Take 001.wav",
                refusal: "",
                pending: true,
                key: "11m",
                transpose: "+12",
                gain: 1.0,
                front: "ov",
                choice: "eq",
                limiter: Limiter {
                    ceiling: 0.0,
                    caption: "\u{2212}60.0 dB",
                    protection: "OFF",
                    enabled: false,
                    reducing: true,
                },
            }
        }

        fn recording(&self, id: &str) -> Option<ReadValue<'_>> {
            match id {
                "ui.set.record_time" | "recording.bar_timer" => {
                    Some(ReadValue::Text(if self.playing { "11:11:11" } else { "" }))
                }
                "recording.active" | "recording.clipped" => Some(ReadValue::Bool(self.playing)),
                "recording.gain_travel" | "recording.gain" => Some(ReadValue::Scalar(self.gain)),
                "recording.idle" => Some(ReadValue::Bool(!self.playing)),
                "recording.timer" => Some(ReadValue::Text(if self.playing {
                    "11:11:11"
                } else {
                    "—"
                })),
                "recording.action" => Some(ReadValue::Text(if self.playing {
                    "11:11:11"
                } else {
                    "REC"
                })),
                "recording.size" => Some(ReadValue::Text(if self.playing {
                    "234.5 MB"
                } else {
                    "— MB"
                })),
                "recording.gain_caption" => Some(ReadValue::Text(if self.playing {
                    "+12 dB"
                } else {
                    "0 dB"
                })),
                "recording.levels" => Some(ReadValue::Stereo(StereoLevels::default())),
                "recording.elapsed" => Some(ReadValue::Text(if self.playing {
                    "11:11:11"
                } else {
                    "00:00:00"
                })),
                "recording.bytes" => Some(ReadValue::Text(if self.playing {
                    "4294967296"
                } else {
                    "0"
                })),
                _ => None,
            }
        }
    }

    impl Reads for LiveReads {
        fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
            let (id, scope) = ::kithara::ui::render::Scope::split(endpoint);
            let named = scope.get("choice") == Some(self.choice);
            if id.ends_with(".hidden") || id == "ui.module.hidden" {
                return Some(ReadValue::Bool(false));
            }
            match id {
                "ui.layout.selected" => Some(ReadValue::Bool(matches!(
                    (self.layout, endpoint),
                    (DeckLayout::Single, "ui.layout.selected@layout=1")
                        | (DeckLayout::Dual, "ui.layout.selected@layout=2")
                ))),
                "audio.rows" => Some(ReadValue::Table(&self.devices)),
                "audio.diagnostic" => Some(ReadValue::Text(if self.playing {
                    "Output changed"
                } else {
                    ""
                })),
                "settings.value.app.sample_rate" | "settings.value.queue.action_at_item_end" => {
                    Some(ReadValue::Scalar(if self.playing { 2.0 } else { 0.0 }))
                }
                "settings.value.app.output_block_frames" => {
                    Some(ReadValue::Scalar(if self.playing { 5.0 } else { 0.0 }))
                }
                "settings.value.limiter.release_ms"
                | "settings.value.limiter.lookahead_ms"
                | "settings.value.app.recording_split_frames"
                | "settings.value.broadcast.bit_rate"
                | "settings.value.broadcast.window"
                | "settings.value.app.waveform_fold"
                | "settings.value.queue.max_concurrent_loads"
                | "mix.crossfade_duration_value" => {
                    Some(ReadValue::Scalar(if self.playing { 2.0 } else { 1.0 }))
                }
                "settings.value.broadcast.bind"
                | "settings.value.broadcast.segment_target"
                | "settings.text.limiter.release_ms"
                | "settings.text.limiter.lookahead_ms"
                | "settings.text.app.recording_split_frames"
                | "settings.text.broadcast.bit_rate"
                | "settings.text.broadcast.window"
                | "settings.text.app.waveform_fold"
                | "settings.text.queue.max_concurrent_loads"
                | "mix.crossfade_duration_text" => {
                    Some(ReadValue::Text(if self.playing { "2" } else { "1" }))
                }
                "settings.value.queue.max_history_size" => {
                    Some(ReadValue::Scalar(if self.playing { 250.0 } else { 10.0 }))
                }
                "settings.text.queue.max_history_size" => {
                    Some(ReadValue::Text(if self.playing { "250" } else { "10" }))
                }
                "settings.plugin_label_hidden" => Some(ReadValue::Bool(true)),
                "settings.restart_pending_hidden" => Some(ReadValue::Bool(!self.pending)),
                key if key.starts_with("settings.text.") || key == "settings.value.sample.path" => {
                    Some(ReadValue::Text(self.setting))
                }
                "deck.key.sounding_hidden" => Some(ReadValue::Bool(self.key.is_empty())),
                "deck.key.transpose_hidden" => Some(ReadValue::Bool(self.transpose.is_empty())),
                "settings.refusal" => Some(ReadValue::Text(self.refusal)),
                "deck.key.sounding" => Some(ReadValue::Text(self.key)),
                "deck.key.transpose" => Some(ReadValue::Text(self.transpose)),
                "engine.load" => Some(ReadValue::Scalar(self.load)),
                "clock.bpm" => Some(ReadValue::Text(&self.clock_bpm)),
                "deck.playback.tempo" => Some(ReadValue::Text(&self.tempo)),
                "deck.playback.bpm" => Some(ReadValue::Text(&self.bpm)),
                "deck.playback.remain" => Some(ReadValue::Text(&self.remain)),
                "settings.value.queue.settings.gapless"
                | "deck.playback.playing"
                | "deck.playback.synced"
                | "deck.playback.sync_requested"
                | "deck.playback.actual_available"
                | "deck.playback.seek_pending"
                | "deck.playback.transition_superseded"
                | "deck.eq.selected"
                | "deck.key.locked"
                | "deck.stream.variant_active"
                | "ui.open_url.deck_a"
                | "ui.open_url.deck_b"
                | "ui.window.can_open"
                | "ui.set.recording"
                | "broadcast.lan_enabled"
                | "ui.module.on"
                | "ui.window.active"
                | "settings.reset_enabled"
                | "deck.signal_path.clean"
                | "master.slot.on"
                | "deck.signal_path.stage_active" => Some(ReadValue::Bool(self.playing)),
                "ui.layouts.active"
                | "deck.track.title"
                | "deck.playback.sync_status"
                | "deck.signal_path.stage_detail"
                | "deck.signal_path.stage_label"
                | "deck.signal_path.stage_status"
                | "deck.signal_path.summary"
                | "ui.window.title"
                | "ui.window.caption"
                | "ui.app.config_path"
                | "ui.open_url.input"
                | "ui.open_url.error"
                | "recording.last_error"
                | "broadcast.last_error" => Some(ReadValue::Text(&self.layouts_active)),
                "broadcast.active_listeners"
                | "broadcast.segments"
                | "broadcast.dropped_samples" => {
                    Some(ReadValue::Text(if self.on_air { "123456" } else { "0" }))
                }
                "broadcast.url" => Some(ReadValue::Text(if self.on_air {
                    "https://example.test/stream"
                } else {
                    ""
                })),
                "broadcast.on_air" => Some(ReadValue::Bool(self.on_air)),
                "broadcast.hint" => Some(ReadValue::Text(&self.hint)),
                "ui.app.version" => Some(ReadValue::Text(&self.version)),
                "ui.window.count" => Some(ReadValue::Text(&self.window_count)),
                "ui.band.front" => Some(ReadValue::Text(self.front)),
                "ui.band.selected" => {
                    Some(ReadValue::Bool(scope.get("module") == Some(self.front)))
                }
                "ui.modules.count" => Some(ReadValue::Text(&self.modules_count)),
                "ui.module.state" => Some(ReadValue::Text(&self.module_state)),
                "master.slot.name" | "deck.stream.quality" => Some(ReadValue::Text(&self.quality)),
                "deck.signal_path.verdict" => Some(ReadValue::Text(&self.signal_path)),
                "deck.eq.bands" => Some(ReadValue::Scalar(3.0)),
                "settings.value.queue.playback_order"
                | "settings.value.app.eq_bands"
                | "mix.crossfade_duration_unit_index"
                | "mixer.gain"
                | "deck.tempo.rate"
                | "mix.crossfader"
                | "master.slot.control"
                | "player.output.volume" => Some(ReadValue::Scalar(self.gain)),
                "mixer.volume" | "player.output.levels" => Some(ReadValue::Stereo(StereoLevels {
                    l: f32::from(self.playing),
                    r: f32::from(self.playing),
                    volume: f32::from(self.playing),
                })),
                "deck.eq.high" | "deck.eq.mid" | "deck.eq.low" | "deck.eq.high_mid"
                | "deck.eq.low_mid" => Some(ReadValue::Scalar(0.5)),
                _ => self.effects(id, named).or_else(|| self.recording(id)),
            }
        }
    }

    fn first_child(layout: Layout<'_>) -> Layout<'_> {
        layout.children().next().expect("expected child layout")
    }

    fn bounds_rect(layout: Layout<'_>) -> Rect {
        let bounds = layout.bounds();
        Rect {
            x: bounds.x,
            y: bounds.y,
            w: bounds.width,
            h: bounds.height,
        }
    }

    fn stands(from: f32, until: Option<f32>, room: f32) -> bool {
        from <= room && until.is_none_or(|until| room < until)
    }

    fn hidden(node: &ExpandedNode, ctx: Ctx<'_, '_>) -> bool {
        matches!(node, ExpandedNode::Optional { block, .. } if ctx.flag(Some(&block.hidden)))
    }

    fn selected_branch<'a>(
        measure: &MeasureSpec,
        base: &'a ExpandedNode,
        steps: &'a [(f32, ExpandedNode)],
        ctx: Ctx<'_, '_>,
        viewport: Size,
    ) -> &'a ExpandedNode {
        let value = match measure {
            MeasureSpec::Width => Some(f64::from(viewport.width)),
            MeasureSpec::Height => Some(f64::from(viewport.height)),
            MeasureSpec::Read(binding) => match ctx.read(binding) {
                Some(ReadValue::Scalar(value)) => Some(value),
                _ => None,
            },
            _ => None,
        };
        let Some(value) = value else {
            return base;
        };
        steps
            .iter()
            .rfind(|(from, _)| value >= f64::from(*from))
            .map_or(base, |(_, branch)| branch)
    }

    fn flow_children<'a>(children: &'a [ExpandedNode], ctx: Ctx<'_, '_>) -> Vec<&'a ExpandedNode> {
        children
            .iter()
            .filter(|child| !hidden(child, ctx))
            .collect()
    }

    #[derive(Default)]
    struct Mounted {
        rects: BTreeMap<String, Rect>,
        interactive: BTreeSet<String>,
        declared: BTreeSet<String>,
        surface: Option<Box<ExpandedNode>>,
    }

    impl Mounted {
        fn centers(&self) -> BTreeMap<(u32, u32), Vec<&str>> {
            let mut targets = BTreeMap::new();
            for path in &self.interactive {
                let rect = self
                    .rects
                    .get(path)
                    .unwrap_or_else(|| panic!("missing {path}"));
                assert!(rect.w > 0.0 && rect.h > 0.0, "{path}: {rect:?}");
                let point = (
                    (rect.x + rect.w * 0.5).to_bits(),
                    (rect.y + rect.h * 0.5).to_bits(),
                );
                targets
                    .entry(point)
                    .or_insert_with(Vec::new)
                    .push(path.as_str());
            }
            targets
        }

        fn expect_node(&mut self, node: &ExpandedNode, ui: &CompiledUi, ctx: Ctx<'_, '_>) {
            if let ExpandedNode::Popover { open, content, .. }
            | ExpandedNode::Modal { open, content, .. } = node
                && ctx.flag(Some(open))
            {
                assert!(self.surface.replace(content.clone()).is_none());
            }
            let (path, active) = match node {
                ExpandedNode::Pressable { path, .. } => (*path, true),
                ExpandedNode::Control {
                    path, spec, read, ..
                } => (
                    *path,
                    match spec {
                        ControlSpec::Button { .. }
                        | ControlSpec::SettingsButton
                        | ControlSpec::Search
                        | ControlSpec::PresetSelector
                        | ControlSpec::Chip { .. } => true,
                        ControlSpec::Checkbox
                        | ControlSpec::Toggle
                        | ControlSpec::TabLarge { .. }
                        | ControlSpec::NavItem { .. }
                        | ControlSpec::Segmented { .. }
                        | ControlSpec::Knob { .. }
                        | ControlSpec::Fader { .. }
                        | ControlSpec::Crossfader { .. }
                        | ControlSpec::Range
                        | ControlSpec::VuStereo {
                            style: ::kithara::ui::module::VuStereoStyle::Main,
                        }
                        | ControlSpec::VuVertical { .. } => {
                            let binding = read.as_ref().unwrap_or_else(|| {
                                panic!("missing binding for {}", ui.resolve(*path))
                            });
                            assert!(
                                ctx.read(binding).is_some(),
                                "missing fixture for {} at {}",
                                ui.resolve(binding.key),
                                ui.resolve(*path)
                            );
                            true
                        }
                        _ => false,
                    },
                ),
                _ => return,
            };
            if active {
                self.interactive.insert(ui.resolve(path).to_owned());
                if matches!(node, ExpandedNode::Control { size: Some(_), .. }) {
                    self.declared.insert(ui.resolve(path).to_owned());
                }
            }
        }
    }

    fn walk_boxes(
        node: &ExpandedNode,
        ui: &CompiledUi,
        ctx: Ctx<'_, '_>,
        viewport: Size,
        layout: Layout<'_>,
        out: &mut Mounted,
    ) {
        out.expect_node(node, ui, ctx);
        match node {
            ExpandedNode::Optional { .. } if hidden(node, ctx) => {}
            ExpandedNode::Optional { child, .. }
            | ExpandedNode::Object { child, .. }
            | ExpandedNode::Reveal { child, .. } => {
                walk_boxes(child, ui, ctx, viewport, layout, out);
            }
            ExpandedNode::Row {
                id,
                size,
                surface,
                frame,
                measure: axis,
                children,
                ..
            }
            | ExpandedNode::Column {
                id,
                size,
                surface,
                frame,
                measure: axis,
                children,
                ..
            } => {
                if let Some(name) = id {
                    out.rects
                        .insert(ui.resolve(*name).to_owned(), bounds_rect(layout));
                }
                let mut cursor = layout;
                if size.is_some() {
                    cursor = first_child(cursor);
                }
                if surface.is_some() {
                    cursor = first_child(cursor);
                }
                if frame.is_some() {
                    cursor = first_child(first_child(cursor));
                }
                let flex = first_child(cursor);
                let room = match axis {
                    Some(MeasureAxis::Width) => viewport.width,
                    Some(MeasureAxis::Height) => viewport.height,
                    _ => f32::INFINITY,
                };
                let mounted = flow_children(children, ctx);
                let slots: Vec<_> = flex.children().collect();
                assert_eq!(
                    mounted.len(),
                    slots.len(),
                    "flow child count drifted under layout"
                );
                for (child, child_layout) in mounted.into_iter().zip(slots) {
                    if let ExpandedNode::Reveal { from, until, .. } = child
                        && axis.is_some()
                        && !stands(*from, *until, room)
                    {
                        continue;
                    }
                    walk_boxes(child, ui, ctx, viewport, child_layout, out);
                }
            }
            ExpandedNode::Slot {
                id, size, children, ..
            } => {
                out.rects
                    .insert(ui.resolve(*id).to_owned(), bounds_rect(layout));
                if children.is_empty() {
                    return;
                }
                let mut cursor = layout;
                if size.is_some() {
                    cursor = first_child(cursor);
                }
                let flex = first_child(cursor);
                let mounted = flow_children(children, ctx);
                assert_eq!(mounted.len(), flex.children().count());
                for (child, child_layout) in mounted.into_iter().zip(flex.children()) {
                    walk_boxes(child, ui, ctx, viewport, child_layout, out);
                }
            }
            ExpandedNode::Stage { id, children, .. } => {
                out.rects
                    .insert(ui.resolve(*id).to_owned(), bounds_rect(layout));
                let mut layers = layout.children();
                let mounted = flow_children(children, ctx);
                if layout.children().count() == mounted.len() + 1 {
                    layers.next();
                }
                assert_eq!(mounted.len(), layers.len());
                for (child, child_layout) in mounted.into_iter().zip(layers) {
                    walk_boxes(child, ui, ctx, viewport, child_layout, out);
                }
            }
            ExpandedNode::Popover {
                path,
                anchor: child,
                ..
            }
            | ExpandedNode::Pressable { path, child, .. } => {
                out.rects
                    .insert(ui.resolve(*path).to_owned(), bounds_rect(layout));
                let inner = if layout.children().count() == 1
                    && first_child(layout).bounds() == layout.bounds()
                {
                    first_child(layout)
                } else {
                    layout
                };
                walk_boxes(child, ui, ctx, viewport, inner, out);
            }
            ExpandedNode::Adaptive {
                measure: spec,
                base,
                steps,
                ..
            } => {
                walk_boxes(
                    selected_branch(spec, base, steps, ctx, viewport),
                    ui,
                    ctx,
                    viewport,
                    layout,
                    out,
                );
            }
            ExpandedNode::Scroll {
                child,
                pinned: true,
                ..
            } => {
                let ExpandedNode::Column { children, .. } = child.as_ref() else {
                    panic!("section parts")
                };
                for (part, area) in children.iter().zip(layout.children()) {
                    walk_boxes(part, ui, ctx, viewport, area, out);
                }
            }
            ExpandedNode::Placed { child, .. } | ExpandedNode::Scroll { child, .. } => {
                walk_boxes(child, ui, ctx, viewport, first_child(layout), out);
            }
            ExpandedNode::Control { path, .. } | ExpandedNode::Modal { path, .. } => {
                out.rects
                    .insert(ui.resolve(*path).to_owned(), bounds_rect(layout));
            }
            other => panic!("unexpected expanded node in size stability: {other:?}"),
        }
    }

    fn module_content_layout(chrome: ChromeStyle, layout: Layout<'_>) -> Layout<'_> {
        match chrome {
            ChromeStyle::Plain => layout,
            ChromeStyle::Frame => first_child(first_child(layout)),
            ChromeStyle::Full => {
                let shell = first_child(first_child(layout));
                let content_container = shell.children().nth(2).expect("full chrome content slot");
                first_child(content_container)
            }
            other => panic!("unexpected chrome style {other:?}"),
        }
    }

    fn collect_layout(layout: Layout<'_>, path: &str, out: &mut BTreeMap<String, Rect>) {
        out.insert(path.to_owned(), bounds_rect(layout));
        let children: Vec<_> = layout.children().collect();
        for (index, child) in children.into_iter().enumerate() {
            collect_layout(child, &format!("{path}/{index}"), out);
        }
    }

    fn flatten(layout: Layout<'_>, out: &mut Vec<(Rect, usize)>) {
        out.push((bounds_rect(layout), layout.children().count()));
        for child in layout.children() {
            flatten(child, out);
        }
    }

    fn gestures(messages: &[Published]) -> impl Iterator<Item = &str> {
        messages.iter().filter_map(|message| match message {
            Published::Gesture { path, .. } => Some(path.as_str()),
            _ => None,
        })
    }

    fn pointer_steps(
        targets: &BTreeMap<(u32, u32), Vec<&str>>,
        layout: Layout<'_>,
        mut deliver: impl FnMut(Event, mouse::Cursor) -> (iced::advanced::layout::Node, Vec<Published>),
    ) {
        let mut baseline = Vec::new();
        flatten(layout, &mut baseline);
        let mut visited = BTreeSet::new();
        let mut changed = Vec::with_capacity(baseline.len());
        let mut step = |event, position| {
            let (next, messages) = deliver(event, mouse::Cursor::Available(position));
            changed.clear();
            flatten(Layout::new(&next), &mut changed);
            assert_eq!(baseline, changed, "pointer at {position:?}");
            messages
        };
        for (rect, _) in &baseline {
            let position = Point::new(rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
            let center = (position.x.to_bits(), position.y.to_bits());
            if rect.w <= 0.0
                || rect.h <= 0.0
                || !layout.bounds().contains(position)
                || !visited.insert(center)
            {
                continue;
            }
            step(
                Event::Mouse(mouse::Event::CursorMoved { position }),
                position,
            );
            let mut messages = step(
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                position,
            );
            for offset in [-8.0, 8.0] {
                if !targets.contains_key(&center) || gestures(&messages).next().is_some() {
                    break;
                }
                let drag = Point::new(position.x, position.y + offset);
                messages.extend(step(
                    Event::Mouse(mouse::Event::CursorMoved { position: drag }),
                    drag,
                ));
            }
            messages.extend(step(
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                position,
            ));
            if let Some(paths) = targets.get(&center) {
                for path in paths {
                    assert!(
                        gestures(&messages).any(|actual| actual == *path),
                        "missing gesture on {path} at {position:?}: {messages:?}"
                    );
                }
            }
        }
        for (center, paths) in targets {
            assert!(visited.contains(center), "unprobed {paths:?}");
        }
    }

    fn module_rows(
        ui: &CompiledUi,
        renderer: &Renderer,
        compiled: &CompiledNode,
        reads: &LiveReads,
        view: &ViewState,
    ) -> BTreeMap<String, Rect> {
        let bounds = Size::new(1280.0, 760.0);
        let viewport = Rectangle::with_size(bounds);
        let ctx = Ctx::new(ui, reads, view, builtin::skin_doc(), Clock::default())
            .with_viewport(Some(Rect::from(viewport)));
        let mut element = tree::render(compiled, ctx, builtin::skin());
        let mut state = Tree::new(element.as_widget());
        let limits = Limits::new(Size::ZERO, bounds);
        let widget = element.as_widget_mut();
        let node = widget.layout(&mut state, renderer, &limits);
        let layout = Layout::new(&node);
        let mut boxes = BTreeMap::new();
        collect_layout(layout, "root", &mut boxes);
        let CompiledNode::Module { root, chrome, .. } = compiled else {
            panic!("expected module")
        };
        let window = if ui.resize_edges {
            first_child(layout)
        } else {
            layout
        };
        let mut controls = Mounted::default();
        walk_boxes(
            root,
            ui,
            ctx,
            bounds,
            module_content_layout(*chrome, window),
            &mut controls,
        );
        let targets = controls.centers();
        pointer_steps(&targets, layout, |event, cursor| {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            widget.update(
                &mut state,
                &event,
                layout,
                cursor,
                renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            (widget.layout(&mut state, renderer, &limits), messages)
        });
        boxes
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn every_module_keeps_all_rows_across_pointer_and_live_states() {
        let renderer = renderer().await;
        for layout in LAYOUTS {
            let ui = compile_ui(layout).unwrap();
            let view = ViewState::new();
            for_each_compiled(&ui.root, |node| {
                if let CompiledNode::Module { instance, .. } = node {
                    let compact = LiveReads {
                        layout,
                        ..LiveReads::compact()
                    };
                    let wide = LiveReads {
                        layout,
                        ..LiveReads::wide()
                    };
                    let before = module_rows(&ui, &renderer, node, &compact, &view);
                    let after = module_rows(&ui, &renderer, node, &wide, &view);
                    assert_same_boxes(&before, &after, ui.resolve(*instance));
                }
            });
        }
    }

    fn lay_out_module(
        ui: &CompiledUi,
        renderer: &Renderer,
        instance: &str,
        bounds: Size,
        reads: &LiveReads,
        view: &ViewState,
    ) -> BTreeMap<String, Rect> {
        let compiled = module(ui, instance);
        let CompiledNode::Module { chrome, root, .. } = compiled else {
            panic!("expected compiled module `{instance}`");
        };
        let ctx = Ctx::new(ui, reads, view, builtin::skin_doc(), Clock::default()).with_viewport(
            Some(Rect {
                x: 0.0,
                y: 0.0,
                w: bounds.width,
                h: bounds.height,
            }),
        );
        let mut element = tree::render(compiled, ctx, builtin::skin());
        let mut state = Tree::new(element.as_widget());
        let node =
            element
                .as_widget_mut()
                .layout(&mut state, renderer, &Limits::new(Size::ZERO, bounds));
        let window_layout = if ui.resize_edges {
            first_child(Layout::new(&node))
        } else {
            Layout::new(&node)
        };
        let root_layout = module_content_layout(*chrome, window_layout);
        let mut mounted = Mounted::default();
        walk_boxes(root, ui, ctx, bounds, root_layout, &mut mounted);
        mounted.rects
    }

    fn surface_rows(layout: Layout<'_>, count: usize) -> Option<Layout<'_>> {
        if layout.children().count() == count
            && layout
                .children()
                .zip(layout.children().skip(1))
                .all(|(a, b)| a.bounds().y < b.bounds().y)
        {
            return Some(layout);
        }
        layout
            .children()
            .find_map(|child| surface_rows(child, count))
    }

    fn lay_out_overlay(
        ui: &CompiledUi,
        renderer: &mut Renderer,
        instance: &str,
        bounds: Size,
        reads: &LiveReads,
        view: &ViewState,
    ) -> BTreeMap<String, Rect> {
        let compiled = module(ui, instance);
        let ctx = Ctx::new(ui, reads, view, builtin::skin_doc(), Clock::default()).with_viewport(
            Some(Rect {
                x: 0.0,
                y: 0.0,
                w: bounds.width,
                h: bounds.height,
            }),
        );
        let mut element = tree::render(compiled, ctx, builtin::skin());
        let mut state = Tree::new(element.as_widget());
        let node =
            element
                .as_widget_mut()
                .layout(&mut state, renderer, &Limits::new(Size::ZERO, bounds));
        let layout = Layout::new(&node);
        let viewport = Rectangle {
            x: 0.0,
            y: 0.0,
            width: bounds.width,
            height: bounds.height,
        };
        let CompiledNode::Module { chrome, root, .. } = compiled else {
            panic!("expected compiled module `{instance}`");
        };
        let window_layout = if ui.resize_edges {
            first_child(layout)
        } else {
            layout
        };
        let root_layout = module_content_layout(*chrome, window_layout);
        let mut mounted = Mounted::default();
        walk_boxes(root, ui, ctx, bounds, root_layout, &mut mounted);
        let mut boxes = mounted.rects;
        if let Some(overlay) =
            element
                .as_widget_mut()
                .overlay(&mut state, layout, renderer, &viewport, Vector::ZERO)
        {
            let mut surface = Nested::new(overlay);
            let overlay_node = surface.layout(renderer, bounds);
            let overlay_layout = Layout::new(&overlay_node);
            collect_layout(overlay_layout, "overlay", &mut boxes);
            let mut semantics = tree::Semantics::default();
            surface.operate(overlay_layout, renderer, &mut semantics);
            let content = mounted.surface.expect("open surface");
            let ExpandedNode::Column { children, .. } = content.as_ref() else {
                panic!("expected surface column")
            };
            let visible = flow_children(children, ctx);
            let flex = surface_rows(overlay_layout, visible.len()).expect("mounted surface column");
            let mut overlay = Mounted::default();
            for (child, slot) in visible.into_iter().zip(flex.children()) {
                walk_boxes(child, ui, ctx, bounds, slot, &mut overlay);
            }
            for path in &overlay.declared {
                assert_eq!(semantics.bounds(path), Some(overlay.rects[path]), "{path}");
            }
            let targets = overlay.centers();
            let mut deliver = |event, cursor| {
                let mut messages = Vec::new();
                let mut shell = Shell::new(&mut messages);
                surface.update(
                    &event,
                    overlay_layout,
                    cursor,
                    renderer,
                    &mut clipboard::Null,
                    &mut shell,
                );
                (surface.layout(renderer, bounds), messages)
            };
            if view
                .standing()
                .values()
                .any(|page| *page == "settings-transport")
            {
                for slot in ["reason", "notice-text", "control"] {
                    let path = format!("bar/settings/detail/settings-transport/gapless/{slot}");
                    if slot == "notice-text" {
                        assert_eq!(semantics.value(&path).is_some(), reads.pending, "{path}");
                    }
                    if slot == "reason" {
                        assert_eq!(semantics.value(&path), Some(reads.refusal), "{path}");
                    }
                    boxes.insert(
                        path.clone(),
                        semantics
                            .bounds(&path)
                            .unwrap_or_else(|| panic!("missing {path}")),
                    );
                }
                let cursor = mouse::Cursor::Available(first_child(flex).bounds().center());
                for event in [
                    mouse::Event::ButtonPressed(mouse::Button::Left),
                    mouse::Event::ButtonReleased(mouse::Button::Left),
                ] {
                    let (_, messages) = deliver(Event::Mouse(event), cursor);
                    assert!(
                        gestures(&messages).next().is_none(),
                        "inert Settings header counted as a control"
                    );
                }
            }
            pointer_steps(&targets, overlay_layout, deliver);
        }
        boxes
    }

    pub(super) async fn renderer() -> Renderer {
        load_once().expect("toolkit fonts load");
        Renderer::new(SANS, 14.0.into(), Some("tiny-skia"))
            .await
            .expect("the immediate host has its software renderer")
    }

    fn assert_same_rect(left: Rect, right: Rect, label: &str) {
        assert!(
            (left.x - right.x).abs() < 1e-3
                && (left.y - right.y).abs() < 1e-3
                && (left.w - right.w).abs() < 1e-3
                && (left.h - right.h).abs() < 1e-3,
            "`{label}` moved from {left:?} to {right:?}"
        );
    }

    fn assert_same_boxes(
        before: &BTreeMap<String, Rect>,
        after: &BTreeMap<String, Rect>,
        label: &str,
    ) {
        assert_eq!(
            before.keys().collect::<Vec<_>>(),
            after.keys().collect::<Vec<_>>(),
            "{label}: laid-out controls changed"
        );
        for (name, rect) in before {
            assert_same_rect(*rect, after[name], &format!("{label}/{name}"));
        }
    }

    fn open_menu(view: &mut ViewState) {
        view.set("bar/menu", ViewSet::On);
        view.set("bar/menu/group-mod", ViewSet::On);
        view.set("bar/menu/group-lay", ViewSet::On);
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn bar_size_stability_holds_when_cpu_tempo_and_broadcast_change() {
        let renderer = renderer().await;
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let bounds = Size::new(1280.0, 42.0);
        let view = ViewState::new();
        let before = lay_out_module(&ui, &renderer, "bar", bounds, &LiveReads::compact(), &view);
        let after = lay_out_module(&ui, &renderer, "bar", bounds, &LiveReads::wide(), &view);
        assert!(
            before.contains_key("bar/cpu-value") && before.contains_key("bar/tempo-value"),
            "the bar must lay out the CPU and tempo readouts: {:?}",
            before.keys().collect::<Vec<_>>()
        );
        assert_same_boxes(&before, &after, "bar");
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn micro_bar_size_stability_holds_when_bpm_and_remain_change() {
        let renderer = renderer().await;
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let bounds = Size::new(920.0, 42.0);
        let view = ViewState::new();
        let before = lay_out_module(
            &ui,
            &renderer,
            "micro-bar",
            bounds,
            &LiveReads::compact(),
            &view,
        );
        let after = lay_out_module(
            &ui,
            &renderer,
            "micro-bar",
            bounds,
            &LiveReads::wide(),
            &view,
        );
        assert!(
            before.contains_key("micro-bar/bpm") && before.contains_key("micro-bar/remain"),
            "the micro bar must lay out bpm and remain: {:?}",
            before.keys().collect::<Vec<_>>()
        );
        assert_same_boxes(&before, &after, "micro-bar");
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn deck_size_stability_holds_when_tempo_and_bpm_change() {
        const SIGNAL_W: f32 = 780.0;
        let renderer = renderer().await;
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let view = ViewState::new();
        for width in [466.0, 528.0, 660.0, SIGNAL_W] {
            let bounds = Size::new(width, 280.0);
            let before = lay_out_module(
                &ui,
                &renderer,
                "deck-a",
                bounds,
                &LiveReads::compact(),
                &view,
            );
            let after = lay_out_module(&ui, &renderer, "deck-a", bounds, &LiveReads::wide(), &view);
            assert!(
                before.contains_key("deck-a/tempo-value")
                    && before.contains_key("deck-a/bpm-value"),
                "the deck must lay out tempo and bpm at width {width}: {:?}",
                before.keys().collect::<Vec<_>>()
            );
            if width == 528.0 {
                for (key, transpose) in [("", ""), ("11m", ""), ("", "-12"), ("4m", "+1")] {
                    let reads = LiveReads {
                        key,
                        transpose,
                        ..LiveReads::compact()
                    };
                    for (flag, hidden) in [
                        ("sounding_hidden", key.is_empty()),
                        ("transpose_hidden", transpose.is_empty()),
                    ] {
                        assert_eq!(
                            reads.get(&format!("deck.key.{flag}@deck=a")),
                            Some(ReadValue::Bool(hidden))
                        );
                    }
                    let boxes = lay_out_module(&ui, &renderer, "deck-a", bounds, &reads, &view);
                    for slot in ["icon", "key", "readout"] {
                        let path = format!("deck-a/keylock/chip/{slot}");
                        assert!(boxes[&path].w > 0.0, "{path}");
                    }
                    assert_same_boxes(&before, &boxes, "key lock");
                }
            }
            if width >= 630.0 {
                assert!(
                    before.contains_key("deck-a/stream/value"),
                    "the deck must lay out stream quality at width {width}: {:?}",
                    before.keys().collect::<Vec<_>>()
                );
            }
            assert!(width < SIGNAL_W || before.contains_key("deck-a/signal-path/value"));
            assert_same_boxes(&before, &after, &format!("deck-a@{width}"));
        }
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn the_band_keeps_its_rail_and_centres_a_single_overview() {
        let renderer = renderer().await;
        let bounds = Size::new(520.0, 82.0);
        let box_at = |x, y, w, h| Rect { x, y, w, h };
        for (layout, alone, drop) in [
            (DeckLayout::Single, 40.0, 21.0),
            (DeckLayout::Dual, 82.0, 0.0),
        ] {
            let ui = compile_ui(layout).expect("the shipped layout compiles");
            let view = ViewState::new();
            let lay_out = |instance, bounds| {
                let reads = LiveReads::compact();
                lay_out_module(&ui, &renderer, instance, bounds, &reads, &view)
            };
            let band = lay_out("band", bounds);
            let overview = lay_out("overview", Size::new(499.0, alone));
            assert_same_rect(band["tabs"], box_at(0.0, 0.0, 20.0, 82.0), "tabs");
            assert_same_rect(band["front"], box_at(21.0, 0.0, 499.0, 82.0), "front");
            for deck in layout.letters() {
                let wave = overview[&format!("overview/{deck}/wave")];
                let shown = band[&format!("band/front/ov/{deck}/wave")];
                let expected = box_at(wave.x + 21.0, wave.y + drop, wave.w, wave.h);
                assert_same_rect(shown, expected, &format!("{layout:?}: {deck}"));
            }
        }
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn master_size_stability_holds_when_its_reads_change() {
        let renderer = renderer().await;
        let bounds = Size::new(1177.0, 82.0);
        let box_at = |x, y, w, h| Rect { x, y, w, h };
        for layout in LAYOUTS {
            let ui = compile_ui(layout).expect("the shipped layout compiles");
            let view = ViewState::new();
            let [idle, limiting] = [LiveReads::compact(), LiveReads::wide()].map(|reads| {
                let front = "master";
                let reads = LiveReads { front, ..reads };
                lay_out_module(&ui, &renderer, "band", bounds, &reads, &view)
            });
            let ceiling = "band/front/master/body/fx/ceiling";
            let caption = "band/front/master/body/fx/caption";
            for (name, rect) in [
                ("head", box_at(21.0, 0.0, 103.0, 82.0)),
                ("fx-track", box_at(21.0, 0.0, 103.0, 21.0)),
                ("clock-track", box_at(21.0, 62.0, 103.0, 20.0)),
                ("column-1", box_at(125.0, 0.0, 210.0, 82.0)),
                ("limiter-head", box_at(968.0, 0.0, 209.0, 20.0)),
                (ceiling, box_at(1059.5, 25.0, 26.0, 26.0)),
                (caption, box_at(968.0, 52.0, 209.0, 7.0)),
                ("protection-face", box_at(968.0, 64.0, 209.0, 18.0)),
            ] {
                assert_same_rect(idle[name], rect, name);
            }
            assert_same_boxes(&idle, &limiting, "master");
            let mut recorder = ViewState::new();
            recorder.stand("band/block", "rec");
            for width in [520.0, bounds.width] {
                let measure = |view: &ViewState, reads: LiveReads| {
                    let reads = LiveReads {
                        front: "master",
                        ..reads
                    };
                    lay_out_module(&ui, &renderer, "band", Size::new(width, 82.0), &reads, view)
                };
                let fx = measure(&view, LiveReads::compact());
                let rec = measure(&recorder, LiveReads::compact());
                let running = measure(&recorder, LiveReads::wide());
                assert_same_boxes(&rec, &running, "recorder");
                for name in [
                    "head",
                    "fx-track",
                    "rec-track",
                    "live-track",
                    "clock-track",
                    "body",
                ] {
                    assert_same_rect(fx[name], rec[name], name);
                }
                assert_eq!(rec["body"].h, 82.0);
                assert_eq!(rec["band/front/master/body/rec/gain"].w, 26.0);
                assert_eq!(rec["band/front/master/body/rec/levels"].w, 79.0);
            }
        }
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    #[case::sub(1280.0, "sub", &[("sub/dial", 102.0)])]
    #[case::eq(1280.0, "eq", &[("low/dial", 38.0), ("mid/dial", 102.0), ("high/dial", 166.0)])]
    #[case::glue(1280.0, "glue", &[("glue/dial", 102.0)])]
    #[case::drive(1280.0, "drive", &[("drive/dial", 102.0)])]
    #[case::empty(1280.0, "empty", &[("rest-dial", 102.0)])]
    #[case::four_eq_in_the_least_room(520.0, "eq", &[("low/dial", 0.0), ("mid/dial", 26.0), ("high/dial", 52.0)])]
    async fn each_choice_stands_in_the_same_slot(
        #[case] width: f32,
        #[case] choice: &'static str,
        #[case] dials: &[(&str, f32)],
    ) {
        let renderer = renderer().await;
        let ui = dual_ui();
        let bounds = Size::new(width, 82.0);
        let reads = LiveReads {
            choice,
            front: "master",
            ..LiveReads::compact()
        };
        let boxes = lay_out_module(&ui, &renderer, "band", bounds, &reads, &ViewState::new());
        let stands = |name: &str, x, y, w, h| {
            assert_same_rect(boxes[name], Rect { x, y, w, h }, name);
        };
        let column = (width - 125.0) / 5.0;
        let fourth = 125.0 + column * 3.0;
        stands("set", 111.0, 8.0, 5.0, 5.0);
        stands("switch", fourth, 64.0, column - 1.0, 18.0);
        let limiter = fourth + column + 1.0;
        stands("limiter-face", limiter, 0.0, column - 1.0, 82.0);
        for slot in [1.0, 2.0, 3.0, 4.0] {
            let x = 125.0 + column * (slot - 1.0);
            let part = |name| format!("band/front/master/body/fx/slot-{slot}/{name}");
            stands(&part("picker"), x, 0.0, column - 1.0, 20.0);
            stands(&format!("rule-{slot}"), x + column - 1.0, 0.0, 1.0, 82.0);
            for (dial, at) in dials {
                stands(&part(dial), x + at, 25.0, 26.0, 26.0);
            }
        }
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn strip_size_stability_holds_when_live_strip_reads_change() {
        let renderer = renderer().await;
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let bounds = Size::new(224.0, 392.0);
        let view = ViewState::new();
        let before = lay_out_module(
            &ui,
            &renderer,
            "mixer",
            bounds,
            &LiveReads::compact(),
            &view,
        );
        let after = lay_out_module(&ui, &renderer, "mixer", bounds, &LiveReads::wide(), &view);
        assert!(
            before.contains_key("mixer/a/gain") && before.contains_key("mixer/a/volume"),
            "the strip must lay out gain and the fader: {:?}",
            before.keys().collect::<Vec<_>>()
        );
        assert_same_boxes(&before, &after, "mixer");
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn menu_size_stability_holds_when_broadcast_state_changes() {
        let mut renderer = renderer().await;
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let bounds = Size::new(1280.0, 900.0);
        let mut view = ViewState::new();
        open_menu(&mut view);
        let before = lay_out_overlay(
            &ui,
            &mut renderer,
            "bar",
            bounds,
            &LiveReads::compact(),
            &view,
        );
        let after = lay_out_overlay(&ui, &mut renderer, "bar", bounds, &LiveReads::wide(), &view);
        assert!(
            before.keys().any(|key| key.starts_with("overlay")),
            "the open app menu must raise an overlay"
        );
        assert_same_boxes(&before, &after, "menu");
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn settings_size_stability_holds_when_live_text_changes() {
        let mut renderer = renderer().await;
        let package = test_fixture::package(None).unwrap();
        let ui = compile_ui(DeckLayout::Dual).unwrap();
        let bounds = Size::new(1280.0, 760.0);
        let (key, pages) = ui
            .views()
            .pages()
            .iter()
            .find(|(key, _)| key.ends_with("settings-section"))
            .unwrap();
        assert!(!pages.offered.is_empty());
        for page in &pages.offered {
            let mut view = ViewState::new();
            view.set("settings", ViewSet::On);
            view.stand(key, page);
            let screen = compile(
                package.document(DeckLayout::Dual),
                package.resolver(),
                package.registry(),
                package.skin().document(),
                package.text(),
                &crate::gui::menu::prepared(&UiConfig::default()),
                &view,
            )
            .unwrap();
            let before = lay_out_overlay(
                &screen,
                &mut renderer,
                "bar",
                bounds,
                &LiveReads::compact(),
                &view,
            );
            assert!(before.keys().any(|key| key.starts_with("overlay")));
            for reads in settings_updates() {
                let after = lay_out_overlay(&screen, &mut renderer, "bar", bounds, &reads, &view);
                assert_same_boxes(&before, &after, page);
            }
        }
    }

    fn settings_updates() -> [LiveReads; 3] {
        [
            LiveReads::wide(),
            LiveReads::compact(),
            LiveReads {
                pending: false,
                refusal: "VALUE REFUSED",
                ..LiveReads::wide()
            },
        ]
    }

    #[::kithara::test(native, tokio, timeout(Long))]
    async fn settings_list_and_path_render_live_values_without_moving_siblings() {
        let renderer = renderer().await;
        let mut resolver = builtin::resolver();
        resolver.insert("rows.klayout.ron", r#"(schema: "kithara.layout", version: 1, id: "rows",
            root: Module(instance: "rows", source: "modules/rows.kmodule.ron", size: (w: Fill, h: Fill)))"#);
        resolver.insert(
            "modules/rows.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "rows", chrome: Plain,
            root: Column(size: (w: Fill, h: Fill), children: [
                Include(id: "list", source: "settings/list.kmodule.ron", with: {
                    "key": "sample.list", "label": "List", "options": "[\"A\", \"B\"]" }),
                Include(id: "path", source: "settings/path.kmodule.ron", with: {
                    "key": "sample.path", "label": "Path" }),
            ]))"#,
        );
        let registry = super::super::registry::Registry::default().with_endpoints(
            [
                (
                    EndpointCategory::Telemetry,
                    "settings.text.sample.list",
                    ValueKind::Text,
                ),
                (
                    EndpointCategory::Command,
                    "settings.set.sample.list",
                    ValueKind::Index,
                ),
                (
                    EndpointCategory::Telemetry,
                    "settings.text.sample.path",
                    ValueKind::Text,
                ),
                (
                    EndpointCategory::Command,
                    "settings.set.sample.path",
                    ValueKind::Text,
                ),
                (
                    EndpointCategory::Model,
                    "settings.value.sample.path",
                    ValueKind::Text,
                ),
            ]
            .map(|(category, id, kind)| {
                (
                    category,
                    EndpointId(id.to_owned()),
                    EndpointDesc::new(kind).with_scope("key"),
                )
            }),
        );
        let view = ViewState::new();
        let ui = compile(
            "rows.klayout.ron",
            &resolver,
            &registry,
            builtin::skin_doc(),
            builtin::text_doc(),
            &UiConfig::default(),
            &view,
        )
        .unwrap();
        let measure = |reads: &LiveReads| {
            let ctx = Ctx::new(&ui, reads, &view, builtin::skin_doc(), Clock::default());
            let mut element = tree::render(&ui.root, ctx, builtin::skin());
            let mut state = Tree::new(element.as_widget());
            let widget = element.as_widget_mut();
            let node = widget.layout(
                &mut state,
                &renderer,
                &Limits::new(Size::ZERO, Size::new(720.0, 120.0)),
            );
            let layout = Layout::new(&node);
            let mut semantics = tree::Semantics::default();
            widget.operate(&mut state, layout, &renderer, &mut semantics);
            let mut boxes = BTreeMap::new();
            collect_layout(layout, "rows", &mut boxes);
            for row in ["list", "path"] {
                let notice = format!("rows/{row}/notice-text");
                assert_eq!(
                    semantics.value(&notice).is_some(),
                    reads.pending,
                    "{notice}"
                );
                for (slot, expected) in [("value", reads.setting), ("reason", reads.refusal)] {
                    let path = format!("rows/{row}/{slot}");
                    assert_eq!(semantics.value(&path), Some(expected), "{path}");
                }
            }
            boxes
        };
        let before = measure(&LiveReads::compact());
        for reads in settings_updates() {
            assert_same_boxes(&before, &measure(&reads), "settings rows");
        }
    }
}

#[cfg(all(feature = "masonry", not(target_arch = "wasm32")))]
mod master_unit {
    use std::{fmt::Write, mem};

    use ::kithara::{
        effects::MasterFx,
        host::{FxParamChange, FxSlotAddress, FxSlotChange, FxSlotEdit, HostSettingsControl},
        platform::time::Duration,
        ui::{
            app::{App, Ui},
            geom::Pt,
            interact::iced::input_at,
        },
    };
    use iced::{
        Event, Size,
        advanced::clipboard,
        keyboard::{
            self, Location,
            key::{Code, Named, Physical},
        },
        mouse::{self, Button, Cursor},
    };
    use iced_runtime::{UserInterface, user_interface::Cache};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        engine::{AppCmd, mock},
        gui::{
            retained::Studio,
            rig::Rig,
            test_fixture::{
                retained::{centre, laid, press, studio, studio_over},
                studio_rack,
            },
            view::view as window,
        },
    };

    type Snapshots = Arc<ArcSwap<EngineSnapshot>>;

    const WINDOW: (u32, u32) = (1440, 900);
    const FX: &str = "band/front/master/fx-name";
    const REC: &str = "band/front/master/rec-name";
    const WAVES: &str = "band/rail/waves";
    const NAME: &str = "band/front/master/body/fx/limiter-name";
    const CEILING: &str = "band/front/master/body/fx/ceiling";
    const STATE: &str = "band/front/master/body/fx/protection-state";
    const AMOUNT: &str = "band/front/master/body/fx/slot-3/glue/dial";
    const DRIVE_ROW: &str = "band/front/master/body/fx/choices-1/drive/name";
    const REST: &str = "band/front/master/body/fx/slot-4/rest-dial";

    #[derive(Clone, Copy, PartialEq)]
    enum Act {
        Click(&'static str),
        Hover(&'static str),
        Sweep(&'static str, bool),
        Across(Pt),
        Down(&'static str, f32, f32),
        Rise(f32),
        Up,
        Key(Named, Code),
        Hide,
        Show,
        Replace,
    }

    const ENTER: Act = Act::Key(Named::Enter, Code::Enter);
    const ESCAPE: Act = Act::Key(Named::Escape, Code::Escape);
    const NEXT: Act = Act::Key(Named::ArrowDown, Code::ArrowDown);
    const PREV: Act = Act::Key(Named::ArrowUp, Code::ArrowUp);
    const SPACE: Act = Act::Key(Named::Space, Code::Space);

    fn session() -> Snapshots {
        let mut shown = EngineSnapshot::unpublished();
        shown.fx = studio_rack();
        Arc::new(ArcSwap::from_pointee(shown))
    }

    fn mastering(check: impl FnOnce(&mut Ui<'_, Studio>, &Snapshots)) -> usize {
        let snapshots = session();
        let shared = Arc::clone(&snapshots);
        studio_over(Vec::new(), WINDOW, shared, ("", true), |ui| {
            check(ui, &snapshots)
        })
    }

    fn replace(snapshots: &Snapshots) {
        let mut shown = EngineSnapshot::clone(&snapshots.load());
        let (index, value) = (1, shown.fx.parameter(FxSlotAddress::Master(1), 1));
        let value = *value.expect("EQ holds MID").descriptor().range().end();
        for edit in [
            FxSlotEdit::Select(Some(MasterFx::Tone)),
            FxSlotEdit::Control(MasterFx::Tone, FxParamChange { index, value }),
        ] {
            let slot = FxSlotAddress::Master(2);
            let cells = shown.fx.resolve(&[FxSlotChange { slot, edit }]);
            for cell in cells.expect("the slot takes EQ") {
                shown.fx.apply(cell, None);
            }
        }
        snapshots.store(Arc::new(shown));
    }

    fn events(act: Act, at: Pt) -> Vec<Event> {
        let moved = |position| Event::Mouse(mouse::Event::CursorMoved { position });
        let at = at.into();
        let down = Event::Mouse(mouse::Event::ButtonPressed(Button::Left));
        let up = Event::Mouse(mouse::Event::ButtonReleased(Button::Left));
        match act {
            Act::Click(_) => vec![moved(at), down, up],
            Act::Sweep(_, true) => vec![down, moved(at), up],
            Act::Sweep(_, false) => vec![down, moved(at)],
            Act::Across(from) => vec![moved(from.into()), down, moved(at), up],
            Act::Down(..) => vec![moved(at), down],
            Act::Up => vec![up],
            Act::Key(key, code) => typed(key, code).into(),
            _ => vec![moved(at)],
        }
    }

    fn play(ui: &mut Ui<'_, Studio>, snapshots: &Snapshots, acts: &[Act]) -> Vec<Pt> {
        press(ui, "band/rail/master");
        let mut at = centre(ui, FX);
        let mut trace = Vec::new();
        for &act in acts {
            let mut cursor = Cursor::Available(at.into());
            match act {
                Act::Click(name) => at = centre(ui, &format!("band/front/master/body/fx/{name}")),
                Act::Hover(path) | Act::Sweep(path, _) => at = centre(ui, path),
                Act::Down(path, right, down) => {
                    at = centre(ui, path);
                    at.x += right;
                    at.y += down;
                }
                Act::Rise(up) => at.y -= up,
                Act::Hide => ui.resize((1440, 480), 1.0),
                Act::Show => ui.resize(WINDOW, 1.0),
                Act::Replace => {
                    replace(snapshots);
                    ui.frame(Duration::ZERO);
                }
                Act::Up | Act::Key(..) | Act::Across(_) => {}
            }
            if !matches!(act, Act::Hide | Act::Show | Act::Replace) {
                for event in events(act, at) {
                    if let Event::Mouse(mouse::Event::CursorMoved { position }) = event {
                        cursor = Cursor::Available(position);
                    }
                    ui.input(input_at(&event, cursor).expect("a portable input"));
                }
            }
            trace.push(at);
        }
        trace
    }

    fn typed(key: Named, code: Code) -> [Event; 2] {
        let key = keyboard::Key::Named(key);
        let (location, modifiers) = (Location::Standard, keyboard::Modifiers::empty());
        let physical_key = Physical::Code(code);
        [
            Event::Keyboard(keyboard::Event::KeyPressed {
                location,
                modifiers,
                physical_key,
                key: key.clone(),
                modified_key: key.clone(),
                text: None,
                repeat: false,
            }),
            Event::Keyboard(keyboard::Event::KeyReleased {
                location,
                modifiers,
                physical_key,
                key: key.clone(),
                modified_key: key,
            }),
        ]
    }

    fn replay(rig: &mut Rig, acts: &[Act], trace: &[Pt]) -> Vec<String> {
        let mut renderer = futures::executor::block_on(size_stability::renderer());
        let mut cache = Cache::default();
        let mut gestures = Vec::new();
        rig.ui.ui.cache.modules.request_front("master");
        let mut size = Size::new(1440.0, 900.0);
        rig.message(Message::WindowResized(size));
        for (&act, &at) in acts.iter().zip(trace) {
            if matches!(act, Act::Replace) {
                replace(&rig.snapshots);
                rig.frame();
            } else if matches!(act, Act::Hide | Act::Show) {
                size.height = if act == Act::Show { 900.0 } else { 480.0 };
                rig.message(Message::WindowResized(size));
            }
            let events = events(act, at);
            let together = matches!(act, Act::Sweep(..) | Act::Across(_));
            let batch = if together { events.len() } else { 1 };
            for batch in events.chunks(batch) {
                let mut messages = Vec::new();
                let view = window(&rig.ui, rig.ui.window_id);
                let mut ui = UserInterface::build(view, size, mem::take(&mut cache), &mut renderer);
                let cursor = Cursor::Available(at.into());
                let mut clipboard = clipboard::Null;
                let _ = ui.update(batch, cursor, &mut renderer, &mut clipboard, &mut messages);
                cache = ui.into_cache();
                for message in messages {
                    if let Message::Ui(Published::Gesture { path, .. }) = &message {
                        gestures.push(path.clone());
                    }
                    rig.message(message);
                }
            }
        }
        gestures
    }

    fn limiter(reads: &dyn Reads) -> (bool, String) {
        match (
            reads.get("master.limiter.enabled"),
            reads.get("master.limiter.caption"),
        ) {
            (Some(ReadValue::Bool(enabled)), Some(ReadValue::Text(caption))) => {
                (enabled, caption.to_owned())
            }
            other => panic!("the limiter draws {other:?}"),
        }
    }

    #[kithara::test(native, timeout(Long))]
    #[case::the_words_of_the_switch(&[Act::Down(STATE, 0.0, 0.0), Act::Up], (false, "\u{2212}0.2 dB"))]
    #[case::a_key_on_the_switch(&[Act::Down(STATE, 0.0, 0.0), Act::Up, ENTER], (true, "\u{2212}0.2 dB"))]
    #[case::a_key_after_the_dial(&[Act::Down(STATE, 0.0, 0.0), Act::Up, Act::Down(CEILING, 0.0, 0.0), Act::Up, ENTER], (false, "\u{2212}0.3 dB"))]
    #[case::the_name_takes_no_press(&[Act::Down(NAME, 0.0, 0.0), Act::Up, ENTER], (true, "\u{2212}0.2 dB"))]
    #[case::a_drag(&[Act::Down(CEILING, 0.0, 0.0), Act::Rise(-14.0), Act::Up, Act::Rise(-28.0)], (true, "\u{2212}1.4 dB"))]
    #[case::release_over_the_switch(&[Act::Down(CEILING, 0.0, 0.0), Act::Rise(-35.0), Act::Up], (true, "\u{2212}3.2 dB"))]
    #[case::hiding_ends_the_drag(&[Act::Down(CEILING, 0.0, 0.0), Act::Rise(-14.0), Act::Hide, Act::Rise(-28.0), Act::Show, Act::Rise(-28.0)], (true, "\u{2212}1.4 dB"))]
    #[case::hiding_takes_the_keys(&[Act::Down(STATE, 0.0, 0.0), Act::Up, Act::Hide, ENTER, Act::Show, ENTER], (false, "\u{2212}0.2 dB"))]
    fn both_hosts_drive_the_limiter_alike(#[case] acts: &[Act], #[case] drawn: (bool, &str)) {
        let drawn = (drawn.0, drawn.1.to_owned());
        let mut trace = Vec::new();
        studio(Vec::new(), WINDOW, |ui| {
            trace = play(ui, &session(), acts);
            assert_eq!(ui.app().reads(limiter), drawn, "retained");
        });
        let mut rig = Rig::offline();
        replay(&mut rig, acts, &trace);
        let root = ReadRoot::new(&rig.ui);
        assert_eq!(limiter(&Walk::new(&root)), drawn, "immediate");
    }

    #[kithara::test(native, timeout(Long))]
    #[case::release_later(&[Act::Hover(CEILING), Act::Sweep(STATE, false), Act::Up], true)]
    #[case::release_together(&[Act::Hover(CEILING), Act::Sweep(STATE, true)], true)]
    #[case::switch(&[Act::Hover(STATE), Act::Sweep(STATE, true)], false)]
    fn iced_routes_a_batch_from_the_point_of_press(#[case] acts: &[Act], #[case] enabled: bool) {
        let mut trace = Vec::new();
        let mut expected = None;
        studio(Vec::new(), WINDOW, |ui| {
            trace = play(ui, &session(), acts);
            expected = Some(ui.app().reads(limiter));
        });
        let mut rig = Rig::offline();
        let gestures = replay(&mut rig, acts, &trace);
        let drawn = limiter(&Walk::new(&ReadRoot::new(&rig.ui)));
        let commands = rig.apply();
        assert_eq!(drawn.0, enabled, "{drawn:?}, {gestures:?}, {commands:?}");
        assert_eq!(Some(drawn), expected);
        assert_eq!(commands.len(), 1);
    }

    #[kithara::test(native, timeout(Long))]
    fn a_second_drag_starts_where_the_first_released_the_ceiling() {
        let acts = [
            Act::Down(CEILING, 0.0, -6.0),
            Act::Rise(-6.0),
            Act::Up,
            Act::Sweep(STATE, true),
        ];
        let mut trace = Vec::new();
        let mut expected = None;
        studio(Vec::new(), WINDOW, |ui| {
            trace = play(ui, &session(), &acts);
            expected = Some(ui.app().reads(limiter));
        });
        let mut rig = Rig::offline();
        let gestures = replay(&mut rig, &acts, &trace);
        let drawn = limiter(&Walk::new(&ReadRoot::new(&rig.ui)));
        assert_eq!(gestures, [CEILING, CEILING]);
        assert!(drawn.0, "{drawn:?}, {gestures:?}");
        assert_eq!(Some(drawn), expected);
    }

    #[kithara::test(native, timeout(Long))]
    fn iced_routes_a_popover_batch_from_the_point_of_press() {
        let click = Act::Click("slot-2/number");
        let mut rig = Rig::mastering();
        rig.frame();
        mastering(|ui, snapshots| {
            let mut trace = play(ui, snapshots, &[click]);
            let from = centre(ui, "band/front/master/body/fx/choices-2/sub/name");
            trace.push(centre(ui, "band/front/master/body/fx/choices-2/empty/name"));
            replay(&mut rig, &[click, Act::Across(from)], &trace);
        });
        assert_eq!(slots(&rig)[1], "SUB off 0.683");
        assert!(!rig.ui.ui.view().flag("master-slot-2"));
    }

    #[kithara::test(native, timeout(Long))]
    #[case::the_words_of_fx(FX, 0.0, 0.0, Some("fx"))]
    #[case::the_rec_track(REC, 0.0, 0.0, Some("rec"))]
    #[case::the_live_track(FX, 0.0, 41.0, None)]
    #[case::the_clock_track(FX, 0.0, 61.5, None)]
    #[case::the_first_slot(NAME, -1052.0, 30.0, None)]
    #[case::the_fourth_slot(NAME, -263.0, 30.0, None)]
    fn only_fx_and_rec_select_a_block(
        #[case] path: &'static str,
        #[case] right: f32,
        #[case] down: f32,
        #[case] expected: Option<&str>,
    ) {
        let acts = [Act::Down(path, right, down), Act::Up, ENTER];
        let mut trace = Vec::new();
        studio(Vec::new(), WINDOW, |ui| {
            trace = play(ui, &session(), &acts);
            assert_eq!(ui.view().page("band/block"), expected, "retained");
        });
        let gestures = replay(&mut Rig::offline(), &acts, &trace);
        let paths = expected.map_or_else(Vec::new, |name| {
            vec![format!("band/front/master/{name}"); 2]
        });
        assert_eq!(gestures, paths, "immediate");
    }

    #[kithara::test(native, timeout(Long))]
    #[case::switch(&[REC], "rec")]
    #[case::repress(&[REC, REC], "rec")]
    #[case::return_to_fx(&[REC, REC, FX], "fx")]
    fn leaving_the_slot_list_keeps_the_rack(#[case] pages: &[&'static str], #[case] last: &str) {
        let mut acts = vec![Act::Click("slot-2/number")];
        for &path in pages {
            acts.extend([Act::Down(path, 0.0, 0.0), Act::Up]);
        }
        let check = |view: &ViewState| {
            assert_eq!(view.page("band/block"), Some(last));
            assert!(!view.flag("master-slot-2"));
        };
        let mut trace = Vec::new();
        let commands = mastering(|ui, snapshots| {
            trace = play(ui, snapshots, &acts);
            check(ui.view());
        });
        assert_eq!(commands, 0);
        let mut rig = Rig::mastering();
        rig.frame();
        replay(&mut rig, &acts, &trace);
        check(rig.ui.ui.view());
        assert_eq!(slots(&rig), START);
        assert!(matches!(
            rig.commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    const START: [&str; 4] = [
        "SUB off 0.683",
        "EQ off 0.500 0.500 0.500",
        "GLUE off 0.333",
        "DRIVE off 0.250",
    ];

    fn slot(reads: &dyn Reads, number: u8) -> String {
        const KNOBS: [(&str, u8); 4] = [("sub", 1), ("eq", 3), ("glue", 1), ("drive", 1)];
        let read = |name: &str, scope: String| {
            let key = format!("master.slot.{name}@{scope}slot={number}");
            reads.get(&key).unwrap_or_else(|| panic!("no `{key}`"))
        };
        let ReadValue::Text(name) = read("name", String::new()) else {
            panic!("slot {number} draws its name");
        };
        let on = read("on", String::new()) == ReadValue::Bool(true);
        let mut drawn = format!("{name} {}", if on { "on" } else { "off" });
        for (choice, knobs) in KNOBS {
            if read("absent", format!("choice={choice},")) == ReadValue::Bool(true) {
                continue;
            }
            for param in 0..knobs {
                let ReadValue::Scalar(travel) =
                    read("control", format!("choice={choice},param={param},"))
                else {
                    panic!("slot {number} draws a pointer for {choice} {param}");
                };
                write!(drawn, " {travel:.3}").expect("a string takes the text");
            }
        }
        let choices = ["sub", "eq", "glue", "drive", "empty"];
        let marked = choices.iter().filter(|choice| {
            read("selected", format!("choice={choice},")) == ReadValue::Bool(true)
        });
        assert_eq!(marked.count(), 1, "slot {number} marks one choice");
        drawn
    }

    fn slots(rig: &Rig) -> [String; 4] {
        let root = ReadRoot::new(&rig.ui);
        [1, 2, 3, 4].map(|number| slot(&Walk::new(&root), number))
    }

    fn asked(rig: &mut Rig, key: &str, value: WriteValue) -> Option<Message> {
        let key = format!("master.slot.{key}");
        translate(&mut rig.ui, UiEvent::Write { key, value })
    }

    fn ask(rig: &mut Rig, key: &str, value: WriteValue) {
        let message = asked(rig, key, value).expect("the write asks for a slot edit");
        rig.message(message);
    }

    fn answer(rig: &mut Rig) {
        mock::render(rig, 4 * u64::from(Rig::DEVICE_BLOCK_FRAMES.get()));
        rig.engine.publish();
        rig.frame();
        assert!(rig.snapshots.load().unsettled.is_empty());
    }

    #[kithara::test(native, timeout(Long))]
    #[case::the_number_opens_the_list(&[Act::Click("slot-1/number")], &[], Some(1))]
    #[case::the_name_opens_the_list(&[Act::Click("slot-4/name")], &[], Some(4))]
    #[case::navigation_only(&[Act::Click("slot-4/name"), PREV], &[], Some(4))]
    #[case::enter_selects_drive(&[Act::Click("slot-3/number"), NEXT, ENTER], &[(3, "DRIVE off 0.250")], None)]
    #[case::enter_selects_empty(&[Act::Click("slot-4/name"), NEXT, ENTER], &[(4, "\u{2014} off")], None)]
    #[case::space_selects_eq(&[Act::Click("slot-4/name"), PREV, PREV, SPACE], &[(4, "EQ off 0.500 0.500 0.500")], None)]
    #[case::the_picker_again(&[Act::Click("slot-1/number"), Act::Click("slot-1/number")], &[], None)]
    #[case::a_row_by_its_square(&[Act::Click("slot-1/number"), Act::Down(DRIVE_ROW, -53.0, 0.0), Act::Up, ENTER], &[(1, "DRIVE off 0.250")], None)]
    #[case::a_row_by_its_name(&[Act::Click("slot-1/number"), Act::Click("choices-1/drive/name"), ENTER], &[(1, "DRIVE off 0.250")], None)]
    #[case::the_row_below_the_band(&[Act::Click("slot-4/number"), Act::Click("choices-4/empty/name")], &[(4, "\u{2014} off")], None)]
    #[case::empty_is_inert(&[Act::Click("slot-4/number"), Act::Click("choices-4/empty/name"), Act::Click("slot-4/off-state"), ENTER, Act::Down(REST, 0.0, 0.0), Act::Rise(14.0), Act::Up, ENTER], &[(4, "\u{2014} off")], None)]
    #[case::a_refill_waits_for_its_switch(&[Act::Click("slot-4/number"), Act::Click("choices-4/empty/name"), Act::Click("slot-4/number"), Act::Click("choices-4/glue/name")], &[(4, "GLUE off 0.333")], None)]
    #[case::the_switch(&[Act::Click("slot-2/on-state")], &[(2, "EQ on 0.500 0.500 0.500")], None)]
    #[case::the_switch_twice(&[Act::Click("slot-2/on-state"), ENTER], &[], None)]
    #[case::another_picker_shuts_the_list(&[Act::Click("slot-1/number"), Act::Click("slot-2/number")], &[], None)]
    #[case::the_edit_goes_to_the_last_picker(&[Act::Click("slot-1/number"), Act::Click("slot-2/number"), Act::Click("slot-2/number"), Act::Click("choices-2/sub/name")], &[(2, "SUB off 0.683")], None)]
    #[case::fx_shuts_the_list(&[Act::Click("slot-1/number"), Act::Down(FX, 0.0, 0.0), Act::Up], &[], None)]
    #[case::escape(&[Act::Click("slot-1/number"), ESCAPE], &[], None)]
    #[case::cancel_navigation(&[Act::Click("slot-1/number"), NEXT, ESCAPE], &[], None)]
    #[case::a_press_outside(&[Act::Click("slot-1/number"), Act::Click("slot-3/on-state")], &[], None)]
    #[case::leaving_master(&[Act::Click("slot-1/number"), Act::Down(WAVES, 0.0, 0.0), Act::Up, Act::Down(WAVES, 0.0, 0.0), Act::Up], &[], None)]
    #[case::hiding_the_picker_closes_its_list(&[Act::Click("slot-1/number"), Act::Hide, Act::Show], &[], None)]
    #[case::a_caption_takes_no_press(&[Act::Click("slot-2/low/caption"), ENTER], &[], None)]
    #[case::a_drag(&[Act::Down(AMOUNT, 0.0, 0.0), Act::Rise(14.0), Act::Up, Act::Rise(14.0)], &[(3, "GLUE off 0.433")], None)]
    #[case::a_reset(&[Act::Down(AMOUNT, 0.0, 0.0), Act::Rise(14.0), Act::Up, ENTER], &[], None)]
    #[case::a_drag_ends_with_its_knob(&[Act::Down(AMOUNT, 0.0, 0.0), Act::Rise(14.0), Act::Replace, Act::Rise(14.0), Act::Up, ENTER], &[(3, "EQ off 0.500 1.000 0.500")], None)]
    fn both_hosts_drive_the_slots_alike(
        #[case] acts: &[Act],
        #[case] edited: &[(u8, &str)],
        #[case] list: Option<u8>,
    ) {
        let open = |view: &ViewState| {
            let open = |slot: &u8| view.flag(&format!("master-slot-{slot}"));
            (1..=4).filter(open).collect::<Vec<_>>()
        };
        let mut drawn = START.map(str::to_owned);
        for (number, slot) in edited {
            drawn[usize::from(*number) - 1] = (*slot).to_owned();
        }
        let expected = (drawn, list.into_iter().collect::<Vec<_>>());
        let mut trace = Vec::new();
        let commands = mastering(|ui, snapshots| {
            trace = play(ui, snapshots, acts);
            let shown = ui.app().reads(|r| [1, 2, 3, 4].map(|n| slot(r, n)));
            assert_eq!((shown, open(ui.view())), expected, "retained");
        });
        let mut rig = Rig::mastering();
        rig.frame();
        replay(&mut rig, acts, &trace);
        assert_eq!((slots(&rig), open(rig.ui.ui.view())), expected, "immediate");
        if acts.contains(&NEXT) || acts.contains(&PREV) {
            assert_eq!([commands, rig.commands.len()], [edited.len(); 2]);
        }
    }

    #[kithara::test(native, timeout(Long))]
    fn a_list_hangs_below_its_picker_and_grows_into_the_block() {
        mastering(|ui, _| {
            press(ui, "band/rail/master");
            for slot in 1..=4 {
                let part = |name| format!("band/front/master/body/fx/{name}");
                let number = part(format!("slot-{slot}/number"));
                press(ui, &number);
                let picker = laid(ui, &number).expect("the number stands");
                let name = laid(ui, &part(format!("slot-{slot}/name"))).expect("the name stands");
                let mut row = |choice| {
                    let row = laid(ui, &part(format!("choices-{slot}/{choice}/name")));
                    row.expect("the list offers the choice")
                };
                let (first, last) = (row("sub"), row("empty"));
                assert!(first.y > picker.y + picker.h, "{first:?} below {picker:?}");
                assert!(last.y > picker.y + 82.0, "{last:?} below the band");
                let left = first.x - 10.0 - 6.0 - 8.0;
                let right = first.x + first.w + 10.0;
                assert_eq!(right - left + 2.0, 120.0);
                let offset = if slot > 2 {
                    name.x + name.w + 6.0 - right
                } else {
                    picker.x - 6.0 - left
                };
                assert!(
                    offset.abs() < 0.5,
                    "list {slot} must align its inner edge with the picker: {first:?} {picker:?} {name:?}"
                );
                press(ui, FX);
            }
        });
    }

    #[kithara::test(native, timeout(Long))]
    fn a_slot_draws_each_edit_at_once_and_as_the_host_applies_it() {
        const GO: WriteValue = WriteValue::Trigger;

        let mut rig = Rig::mastering();
        rig.frame();
        let mut drawn = START;
        assert_eq!(slots(&rig), drawn);
        assert!(rig.apply().is_empty(), "a start sends no edit");

        let amount = "control@choice=glue,param=0,slot=4";
        let mid = "control@choice=eq,param=1,slot=4";
        let reset = "control_reset@choice=eq,param=1,slot=4";
        for (key, value, fourth) in [
            ("select@choice=empty,slot=4", GO, "\u{2014} off"),
            ("select@choice=glue,slot=4", GO, "GLUE off 0.333"),
            (amount, WriteValue::Scalar(0.8), "GLUE off 0.800"),
            ("toggle@slot=4", GO, "GLUE on 0.800"),
            ("select@choice=eq,slot=4", GO, "EQ on 0.500 0.500 0.500"),
            (mid, WriteValue::Scalar(1.0), "EQ on 0.500 1.000 0.500"),
            ("select@choice=glue,slot=4", GO, "GLUE on 0.800"),
            ("select@choice=glue,slot=4", GO, "GLUE on 0.800"),
            ("select@choice=empty,slot=4", GO, "\u{2014} off"),
            ("select@choice=eq,slot=4", GO, "EQ off 0.500 1.000 0.500"),
            (reset, GO, START[1]),
        ] {
            ask(&mut rig, key, value);
            drawn[3] = fourth;
            assert_eq!(slots(&rig), drawn, "{key} draws at once");
            if key == "select@choice=empty,slot=4" {
                assert!(asked(&mut rig, "toggle@slot=4", GO).is_none());
            }
            assert_eq!(rig.apply().len(), 1, "one command per edit");
            answer(&mut rig);
            assert_eq!(slots(&rig), drawn, "the Host holds {key}");
        }
    }

    #[kithara::test(native)]
    fn a_slot_title_tells_what_stands_there() {
        let mut rig = Rig::mastering();
        rig.frame();
        for (number, work) in [
            (1, "low cut and mono bass"),
            (2, "three-band tone"),
            (3, "bus compressor"),
            (4, "saturator"),
            (4, "empty"),
        ] {
            if work == "empty" {
                ask(&mut rig, "select@choice=empty,slot=4", WriteValue::Trigger);
            }
            let expected = format!("Slot {number} \u{b7} {work} \u{b7} click to choose");
            let key = format!("master.slot.title@slot={number}");
            assert_eq!(rig.text(&key), Some(expected));
        }
    }

    #[kithara::test(native, timeout(Long))]
    fn a_slot_edit_the_host_refuses_leaves_the_pending_one() {
        let mut rig = Rig::mastering();
        rig.frame();
        let start = slots(&rig);

        ask(&mut rig, "toggle@slot=3", WriteValue::Trigger);
        assert_eq!(rig.apply().len(), 1);
        while mock::host(&mut rig).set_limiter_enabled(true).is_ok() {}
        ask(&mut rig, "toggle@slot=1", WriteValue::Trigger);
        ask(&mut rig, "select@choice=empty,slot=2", WriteValue::Trigger);
        let edited = ["SUB on 0.683", "\u{2014} off", "GLUE on 0.333", &start[3]];
        assert_eq!(slots(&rig), edited);

        assert_eq!(rig.apply().len(), 2, "the full session refuses both");
        rig.engine.publish();
        rig.frame();
        assert_eq!(slots(&rig), [&start[0], &start[1], edited[2], &start[3]]);
    }

    #[kithara::test(native)]
    fn a_slot_knob_asks_for_native_values_and_a_reset_for_the_start() {
        let mut rig = Rig::mastering();
        rig.frame();
        let rack = studio_rack();
        let mut wants = |key: &str, param: usize, choice, (index, fx), value| {
            let key = format!("{key}@choice={choice},param={param},slot={}", index + 1);
            match asked(&mut rig, &key, value)? {
                Message::AudioOutput(AppCmd::Fx(changes)) => match changes[..] {
                    [
                        FxSlotChange {
                            slot: FxSlotAddress::Master(slot),
                            edit: FxSlotEdit::Control(on, FxParamChange { index: at, value }),
                        },
                    ] if (slot, on, at) == (index, fx, param) => Some(value),
                    _ => panic!("{key} asks for {changes:?}"),
                },
                other => panic!("{key} asks for {other:?}"),
            }
        };
        for (at, choice, knobs, middle) in [
            ((0, MasterFx::Sub), "sub", 1, 8_000_f64.sqrt()),
            ((1, MasterFx::Tone), "eq", 3, 1.0),
            ((2, MasterFx::Glue), "glue", 1, 0.5),
            ((3, MasterFx::Drive), "drive", 1, 0.5),
        ] {
            for param in 0..knobs {
                let shown = rack.parameter(FxSlotAddress::Master(at.0), param);
                let shown = shown.expect("the processor starts in its slot");
                let (from, to) = shown.descriptor().range().clone().into_inner();
                for (travel, native) in [(0.0, from), (-1.0, from), (1.0, to), (1.5, to)] {
                    let value = WriteValue::Scalar(travel);
                    assert_eq!(wants("control", param, choice, at, value), Some(native));
                }
                let half = wants("control", param, choice, at, WriteValue::Scalar(0.5));
                assert!((half.expect("a value") - middle).abs() < 1e-9, "{half:?}");
                let start = wants("control_reset", param, choice, at, WriteValue::Trigger);
                assert_eq!(start, Some(shown.value()), "{choice} starts there");
                let lost = wants("control", param, choice, at, WriteValue::Scalar(f64::NAN));
                assert_eq!(lost, None);
            }
        }
        let sub = (0, MasterFx::Sub);
        let switch = wants("control", 1, "sub", sub, WriteValue::Scalar(1.0));
        assert_eq!(switch, None, "Enabled is not a knob");
        let drive = (0, MasterFx::Drive);
        let gone = wants("control", 0, "drive", drive, WriteValue::Scalar(0.5));
        assert_eq!(gone, None, "slot 1 holds another processor");
        assert!(asked(&mut rig, "toggle@slot=5", WriteValue::Trigger).is_none());
    }
}
