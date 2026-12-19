//! Control and container boxes stay put while gallery readings change length.

use std::collections::BTreeMap;

use iced::{
    Size,
    advanced::{
        layout::{Layout, Limits},
        widget::Tree,
    },
};
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    compile::{CompiledNode, CompiledUi, SplitCell, compile},
    draw::Rect,
    expand::{ControlSpec, ExpandedNode, MeasureSpec},
    module::{ChromeStyle, MeasureAxis},
    render::{Clock, Ctx, ReadValue, Reads, tree},
    view::ViewState,
};

use super::walk::immediate;
use crate::{
    capture::Shot,
    custom,
    demo::DemoReads,
    fixture::resolver,
    sections::{self, Page},
};

const HEIGHT: f32 = 720.0;
const TOLERANCE: f32 = 1e-3;
const WIDTH: f32 = 1280.0;

/// One reading the wrapper answers in place of [`DemoReads`].
#[derive(Clone, Copy)]
enum Held {
    Flag(bool),
    Number(f64),
    Text(&'static str),
}

/// Answers a fixed set of endpoints and delegates every other one.
struct SteppedReads<'a> {
    held: &'a [(&'static str, Held)],
    inner: &'a DemoReads,
}

impl Reads for SteppedReads<'_> {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        if let Some((_, held)) = self.held.iter().find(|(name, _)| *name == id) {
            return Some(match *held {
                Held::Flag(value) => ReadValue::Bool(value),
                Held::Number(value) => ReadValue::Scalar(value),
                Held::Text(value) => ReadValue::Text(value),
            });
        }
        self.inner.get(endpoint)
    }
}

type Step<'a> = (&'a str, &'a [(&'a str, Held)]);

/// Named readings the size-stability walk steps through, including the
/// endpoints whose glyphs change width as their values move.
const STEPS: &[Step<'_>] = &[
    ("default", &[]),
    (
        "short",
        &[
            ("clock.bpm", Held::Text("60.00")),
            ("clock.source", Held::Text("A")),
            ("clock.warning", Held::Text("OK")),
            ("deck.playback.tempo", Held::Text("+0.0%")),
            ("deck.stream.quality", Held::Text("AUTO")),
            ("engine.latency", Held::Text("0.0 MS")),
            ("engine.load", Held::Number(0.05)),
            ("pivot.master.label", Held::Text("60")),
            ("pivot.range.max_label", Held::Text("8")),
            ("pivot.range.min_label", Held::Text("1")),
            ("pivot.selected.master", Held::Text("60.00")),
            ("pivot.selected.target", Held::Text("60.00")),
            ("ui.layouts.active", Held::Text("CLUB")),
            ("ui.modules.count", Held::Text("2 OF 11")),
            ("ui.set.cast_hint", Held::Text("OFF")),
            ("ui.set.record_hint", Held::Text("CMD+R")),
            ("ui.set.record_time", Held::Text("")),
            ("ui.set.recording", Held::Flag(false)),
            ("ui.window.count", Held::Text("1 WINDOW")),
        ],
    ),
    (
        "long",
        &[
            ("clock.bpm", Held::Text("180.00")),
            ("clock.source", Held::Text("MIDI")),
            ("clock.warning", Held::Text("ALL SOURCES STABLE")),
            ("deck.playback.tempo", Held::Text("-100.0%")),
            ("deck.stream.quality", Held::Text("FLAC")),
            ("engine.latency", Held::Text("100.0 MS")),
            ("engine.load", Held::Number(1.00)),
            ("pivot.master.label", Held::Text("180.00")),
            ("pivot.range.max_label", Held::Text("200")),
            ("pivot.range.min_label", Held::Text("168")),
            ("pivot.selected.master", Held::Text("180.00")),
            ("pivot.selected.target", Held::Text("180.00")),
            ("ui.layouts.active", Held::Text("STUDIO - 4 DECKS + VST")),
            ("ui.modules.count", Held::Text("11 OF 11")),
            ("ui.set.cast_hint", Held::Text("AUDIO LIVE")),
            ("ui.set.record_hint", Held::Text("RECORDING")),
            ("ui.set.record_time", Held::Text("11:11:11")),
            ("ui.set.recording", Held::Flag(true)),
            ("ui.window.count", Held::Text("3 WINDOWS")),
        ],
    ),
    ("recording-off", &[("ui.set.recording", Held::Flag(false))]),
    ("recording-on", &[("ui.set.recording", Held::Flag(true))]),
    (
        "record-time-empty",
        &[("ui.set.record_time", Held::Text(""))],
    ),
    (
        "record-time-zero",
        &[("ui.set.record_time", Held::Text("00:00:00"))],
    ),
    (
        "record-time-wide",
        &[("ui.set.record_time", Held::Text("11:11:11"))],
    ),
    ("engine-load-low", &[("engine.load", Held::Number(0.05))]),
    ("engine-load-full", &[("engine.load", Held::Number(1.00))]),
    (
        "engine-latency-short",
        &[("engine.latency", Held::Text("0.0 MS"))],
    ),
    (
        "engine-latency-long",
        &[("engine.latency", Held::Text("100.0 MS"))],
    ),
    ("clock-bpm-low", &[("clock.bpm", Held::Text("60.00"))]),
    ("clock-bpm-high", &[("clock.bpm", Held::Text("180.00"))]),
    (
        "deck-tempo-zero",
        &[("deck.playback.tempo", Held::Text("+0.0%"))],
    ),
    (
        "deck-tempo-floor",
        &[("deck.playback.tempo", Held::Text("-100.0%"))],
    ),
    (
        "deck-quality-auto",
        &[("deck.stream.quality", Held::Text("AUTO"))],
    ),
    (
        "deck-quality-flac",
        &[("deck.stream.quality", Held::Text("FLAC"))],
    ),
];

fn standing(tab: Page, module: Option<Page>) -> (CompiledUi, ViewState) {
    let shot = Shot { tab, module };
    let view = shot.standing();
    let ui = compile(
        sections::entry(),
        &resolver(),
        &crate::demo::registry(),
        builtin::skin_doc(),
        builtin::text_doc(),
        custom::config(),
        &view,
    )
    .unwrap_or_else(|error| panic!("the {shot:?} page must compile: {error}"));
    (ui, view)
}

fn boxes(
    ui: &CompiledUi,
    view: &ViewState,
    reads: &dyn Reads,
    renderer: &iced::Renderer,
) -> BTreeMap<String, Rect> {
    let kinds = custom::kinds();
    let ctx = Ctx::new(ui, reads, view, builtin::skin_doc(), Clock::default())
        .with_kinds(&kinds)
        .with_viewport(Some(Rect {
            x: 0.0,
            y: 0.0,
            w: WIDTH,
            h: HEIGHT,
        }));
    let mut element = tree::render(&ui.root, ctx, builtin::skin());
    let mut state = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut state,
        renderer,
        &Limits::new(Size::ZERO, Size::new(WIDTH, HEIGHT)),
    );
    let layout = Layout::new(&node);
    let content = if ui.resize_edges {
        first_child(layout, "window")
    } else {
        layout
    };
    let mut out = BTreeMap::new();
    walk_compiled(&ui.root, ui, ctx, content, "", 0, &mut out);
    out
}

fn first_child<'a>(layout: Layout<'a>, path: &str) -> Layout<'a> {
    layout
        .children()
        .next()
        .unwrap_or_else(|| panic!("expected child layout at `{path}`"))
}

fn children<'a>(layout: Layout<'a>) -> Vec<Layout<'a>> {
    layout.children().collect()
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

fn stood(layout: Layout<'_>) -> bool {
    let bounds = layout.bounds();
    bounds.width > 0.0 || bounds.height > 0.0 || layout.children().next().is_some()
}

fn named_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn positional_path(parent: &str, kind: &str, position: usize) -> String {
    named_path(parent, &format!("{kind}[{position}]"))
}

fn compiled_hidden(node: &CompiledNode, ctx: Ctx<'_, '_>) -> bool {
    match node {
        CompiledNode::Optional { block, .. } => ctx.flag(Some(&block.hidden)),
        _ => false,
    }
}

fn expanded_hidden(node: &ExpandedNode, ctx: Ctx<'_, '_>) -> bool {
    match node {
        ExpandedNode::Optional { block, .. } => ctx.flag(Some(&block.hidden)),
        _ => false,
    }
}

fn boxed(node: &ExpandedNode) -> bool {
    match node {
        ExpandedNode::Adaptive { size, .. }
        | ExpandedNode::Column { size, .. }
        | ExpandedNode::Row { size, .. }
        | ExpandedNode::Scroll { size, .. }
        | ExpandedNode::Slot { size, .. }
        | ExpandedNode::Stage { size, .. } => size.is_some(),
        ExpandedNode::Control { size, spec, .. } => {
            size.is_some() || !matches!(spec, ControlSpec::TabLarge { .. })
        }
        ExpandedNode::Object { child, .. }
        | ExpandedNode::Optional { child, .. }
        | ExpandedNode::Placed { child, .. }
        | ExpandedNode::Pressable { child, .. }
        | ExpandedNode::Reveal { child, .. } => boxed(child),
        ExpandedNode::Popover { anchor, .. } => boxed(anchor),
        _ => false,
    }
}

fn selected_adaptive<'a>(
    measure: &MeasureSpec,
    base: &'a ExpandedNode,
    steps: &'a [(f32, ExpandedNode)],
    ctx: Ctx<'_, '_>,
    layout: Layout<'_>,
) -> &'a ExpandedNode {
    let value = match measure {
        MeasureSpec::Width => Some(layout.bounds().width),
        MeasureSpec::Height => Some(layout.bounds().height),
        MeasureSpec::Read(binding) => match ctx.read(binding) {
            Some(ReadValue::Scalar(value)) => {
                let value: f32 = num_traits::cast::AsPrimitive::as_(value);
                value.is_finite().then_some(value)
            }
            _ => None,
        },
        _ => None,
    };
    let Some(value) = value else {
        return base;
    };
    steps
        .iter()
        .rev()
        .find(|(from, _)| *from <= value)
        .map_or(base, |(_, node)| node)
}

fn selected_compiled<'a>(
    axis: MeasureAxis,
    base: &'a CompiledNode,
    steps: &'a [(f32, CompiledNode)],
    layout: Layout<'_>,
) -> &'a CompiledNode {
    let value = match axis {
        MeasureAxis::Width => layout.bounds().width,
        MeasureAxis::Height => layout.bounds().height,
        _ => return base,
    };
    steps
        .iter()
        .rev()
        .find(|(from, _)| *from <= value)
        .map_or(base, |(_, node)| node)
}

fn drawn_branch(layout: Layout<'_>) -> usize {
    layout
        .children()
        .position(stood)
        .expect("an adaptive block lays out the branch that fits")
}

fn walk_compiled(
    node: &CompiledNode,
    ui: &CompiledUi,
    ctx: Ctx<'_, '_>,
    layout: Layout<'_>,
    parent: &str,
    position: usize,
    out: &mut BTreeMap<String, Rect>,
) {
    match node {
        CompiledNode::Optional { child, .. } => {
            if !compiled_hidden(node, ctx) {
                walk_compiled(child, ui, ctx, layout, parent, position, out);
            }
        }
        CompiledNode::Adaptive {
            axis, base, steps, ..
        } => {
            let path = positional_path(parent, "adaptive", position);
            out.insert(path.clone(), bounds_rect(layout));
            let drawn = drawn_branch(layout);
            let branch_layout = children(layout)
                .get(drawn)
                .copied()
                .unwrap_or_else(|| panic!("adaptive `{path}` is missing branch {drawn}"));
            let branch = selected_compiled(*axis, base, steps, layout);
            let _ = drawn;
            walk_compiled(branch, ui, ctx, branch_layout, &path, 0, out);
        }
        CompiledNode::Split {
            children: cells, ..
        } => {
            let path = positional_path(parent, "split", position);
            out.insert(path.clone(), bounds_rect(layout));
            let flex = first_child(layout, &path);
            let visible: Vec<&SplitCell> = cells
                .iter()
                .filter(|cell| !compiled_hidden(&cell.node, ctx))
                .collect();
            let child_layouts = children(flex);
            assert_eq!(
                child_layouts.len(),
                visible.len(),
                "split `{path}` laid out {} cells for {} standing children",
                child_layouts.len(),
                visible.len()
            );
            for (position, (cell, child_layout)) in visible.iter().zip(child_layouts).enumerate() {
                if stood(child_layout) {
                    walk_compiled(&cell.node, ui, ctx, child_layout, &path, position, out);
                }
            }
        }
        CompiledNode::Module {
            instance,
            chrome,
            drop,
            collapsed,
            root,
            ..
        } => {
            let path = ui.resolve(*instance).to_owned();
            out.insert(path.clone(), bounds_rect(layout));
            let shell = if *drop {
                first_child(layout, &path)
            } else {
                layout
            };
            let collapsed = *chrome == ChromeStyle::Full
                && matches!(ctx.get(ui.resolve(*collapsed)), Some(ReadValue::Bool(true)));
            let root_layout = match chrome {
                ChromeStyle::Plain => shell,
                ChromeStyle::Frame => first_child(first_child(shell, &path), &path),
                ChromeStyle::Full => {
                    if collapsed {
                        return;
                    }
                    let body = first_child(first_child(shell, &path), &path);
                    let chrome_children = children(body);
                    let content = chrome_children
                        .get(2)
                        .copied()
                        .unwrap_or_else(|| panic!("full chrome `{path}` is missing its content"));
                    first_child(content, &path)
                }
                _ => panic!("unexpected chrome at `{path}`"),
            };
            if !collapsed {
                walk_expanded(root, ui, ctx, root_layout, &path, 0, out);
            }
        }
        _ => panic!("unsupported compiled node"),
    }
}

fn walk_expanded(
    node: &ExpandedNode,
    ui: &CompiledUi,
    ctx: Ctx<'_, '_>,
    layout: Layout<'_>,
    parent: &str,
    position: usize,
    out: &mut BTreeMap<String, Rect>,
) {
    match node {
        ExpandedNode::Row {
            id,
            size,
            surface,
            frame,
            children: kids,
            ..
        }
        | ExpandedNode::Column {
            id,
            size,
            surface,
            frame,
            children: kids,
            ..
        } => {
            let path = id.map_or_else(
                || {
                    positional_path(
                        parent,
                        if matches!(node, ExpandedNode::Row { .. }) {
                            "row"
                        } else {
                            "column"
                        },
                        position,
                    )
                },
                |id| named_path(parent, ui.resolve(id)),
            );
            out.insert(path.clone(), bounds_rect(layout));
            walk_group(
                kids,
                ui,
                ctx,
                layout,
                &path,
                GroupWrappers {
                    sized: size.is_some(),
                    surfaced: surface.is_some(),
                    framed: frame.is_some(),
                },
                out,
            );
        }
        ExpandedNode::Slot {
            id,
            size,
            children: kids,
            ..
        } => {
            let path = named_path(parent, ui.resolve(*id));
            out.insert(path.clone(), bounds_rect(layout));
            let mut content = layout;
            if size.is_some() {
                content = first_child(content, &path);
            }
            let flex = first_child(content, &path);
            walk_visible_children(kids, ui, ctx, flex, &path, out);
        }
        ExpandedNode::Stage {
            id,
            size,
            children: kids,
            ..
        } => {
            let path = named_path(parent, ui.resolve(*id));
            out.insert(path.clone(), bounds_rect(layout));
            walk_stage(kids, size.is_some(), ui, ctx, layout, &path, out);
        }
        ExpandedNode::Scroll { id, child, .. } => {
            let path = named_path(parent, ui.resolve(*id));
            out.insert(path.clone(), bounds_rect(layout));
            walk_expanded(child, ui, ctx, first_child(layout, &path), &path, 0, out);
        }
        ExpandedNode::Placed { path, child, .. } => {
            let path = ui.resolve(*path).to_owned();
            out.insert(path.clone(), bounds_rect(layout));
            walk_expanded(child, ui, ctx, first_child(layout, &path), &path, 0, out);
        }
        ExpandedNode::Control { path, .. } | ExpandedNode::Modal { path, .. } => {
            out.insert(ui.resolve(*path).to_owned(), bounds_rect(layout));
        }
        ExpandedNode::Pressable { path, child, .. } => {
            let path = ui.resolve(*path).to_owned();
            out.insert(path.clone(), bounds_rect(layout));
            let content = if boxed(node) {
                first_child(layout, &path)
            } else {
                layout
            };
            walk_expanded(child, ui, ctx, content, &path, 0, out);
        }
        ExpandedNode::Popover { path, anchor, .. } => {
            let path = ui.resolve(*path).to_owned();
            out.insert(path.clone(), bounds_rect(layout));
            let content = if boxed(node) {
                first_child(layout, &path)
            } else {
                layout
            };
            walk_expanded(anchor, ui, ctx, content, &path, 0, out);
        }
        ExpandedNode::Optional { child, .. } | ExpandedNode::Object { child, .. } => {
            if !expanded_hidden(node, ctx) {
                walk_expanded(child, ui, ctx, layout, parent, position, out);
            }
        }
        ExpandedNode::Reveal { child, .. } => {
            if stood(layout) {
                walk_expanded(child, ui, ctx, layout, parent, position, out);
            }
        }
        ExpandedNode::Adaptive {
            measure,
            size,
            base,
            steps,
            ..
        } => {
            let path = positional_path(parent, "adaptive", position);
            out.insert(path.clone(), bounds_rect(layout));
            let content = if size.is_some() {
                first_child(layout, &path)
            } else {
                layout
            };
            walk_adaptive(
                AdaptiveBranch {
                    measure,
                    base,
                    steps,
                },
                ui,
                ctx,
                content,
                &path,
                out,
            );
        }
        _ => panic!("unsupported expanded node"),
    }
}

#[derive(Clone, Copy)]
struct GroupWrappers {
    sized: bool,
    surfaced: bool,
    framed: bool,
}

#[derive(Clone, Copy)]
struct AdaptiveBranch<'a> {
    measure: &'a MeasureSpec,
    base: &'a ExpandedNode,
    steps: &'a [(f32, ExpandedNode)],
}

fn walk_adaptive(
    adaptive: AdaptiveBranch<'_>,
    ui: &CompiledUi,
    ctx: Ctx<'_, '_>,
    content: Layout<'_>,
    path: &str,
    out: &mut BTreeMap<String, Rect>,
) {
    match adaptive.measure {
        MeasureSpec::Read(_) => {
            let branch = selected_adaptive(
                adaptive.measure,
                adaptive.base,
                adaptive.steps,
                ctx,
                content,
            );
            walk_expanded(branch, ui, ctx, content, path, 0, out);
        }
        MeasureSpec::Width | MeasureSpec::Height => {
            let drawn = drawn_branch(content);
            let branch_layout = children(content)
                .get(drawn)
                .copied()
                .unwrap_or_else(|| panic!("adaptive `{path}` is missing branch {drawn}"));
            let branch = if drawn == 0 {
                adaptive.base
            } else {
                &adaptive.steps[drawn - 1].1
            };
            walk_expanded(branch, ui, ctx, branch_layout, path, 0, out);
        }
        _ => panic!("unsupported adaptive measure at `{path}`"),
    }
}

fn walk_stage(
    kids: &[ExpandedNode],
    sized: bool,
    ui: &CompiledUi,
    ctx: Ctx<'_, '_>,
    layout: Layout<'_>,
    path: &str,
    out: &mut BTreeMap<String, Rect>,
) {
    let visible: Vec<&ExpandedNode> = kids
        .iter()
        .filter(|child| !expanded_hidden(child, ctx))
        .collect();
    let in_flow: Vec<&ExpandedNode> = visible
        .iter()
        .copied()
        .filter(|child| !matches!(child, ExpandedNode::Modal { .. }))
        .collect();
    let floating: Vec<&ExpandedNode> = visible
        .iter()
        .copied()
        .filter(|child| matches!(child, ExpandedNode::Modal { .. }))
        .collect();
    let stacked = sized || in_flow.is_empty();
    let layouts = children(layout);
    let start = usize::from(stacked);
    let ordered: Vec<&ExpandedNode> = in_flow.into_iter().chain(floating).collect();
    assert_eq!(
        layouts.len(),
        ordered.len() + start,
        "stage `{path}` laid out {} layers for {} children",
        layouts.len(),
        ordered.len()
    );
    for (child, child_layout) in ordered.iter().zip(layouts.into_iter().skip(start)) {
        walk_expanded(child, ui, ctx, child_layout, path, 0, out);
    }
}

fn walk_group(
    kids: &[ExpandedNode],
    ui: &CompiledUi,
    ctx: Ctx<'_, '_>,
    layout: Layout<'_>,
    path: &str,
    wrappers: GroupWrappers,
    out: &mut BTreeMap<String, Rect>,
) {
    let mut content = layout;
    if wrappers.sized {
        content = first_child(content, path);
    }
    if wrappers.surfaced {
        content = first_child(content, path);
    }
    if wrappers.framed {
        content = first_child(first_child(content, path), path);
    }
    let flex = first_child(content, path);
    walk_visible_children(kids, ui, ctx, flex, path, out);
}

fn walk_visible_children(
    kids: &[ExpandedNode],
    ui: &CompiledUi,
    ctx: Ctx<'_, '_>,
    flex: Layout<'_>,
    path: &str,
    out: &mut BTreeMap<String, Rect>,
) {
    let visible: Vec<&ExpandedNode> = kids
        .iter()
        .filter(|child| !expanded_hidden(child, ctx))
        .collect();
    let child_layouts = children(flex);
    assert_eq!(
        child_layouts.len(),
        visible.len(),
        "container `{path}` laid out {} children for {} standing nodes",
        child_layouts.len(),
        visible.len()
    );
    for (position, (child, child_layout)) in visible.iter().zip(child_layouts).enumerate() {
        if stood(child_layout) || matches!(child, ExpandedNode::Modal { .. }) {
            walk_expanded(child, ui, ctx, child_layout, path, position, out);
        }
    }
}

fn moved(before: Rect, after: Rect) -> bool {
    (before.x - after.x).abs() > TOLERANCE
        || (before.y - after.y).abs() > TOLERANCE
        || (before.w - after.w).abs() > TOLERANCE
        || (before.h - after.h).abs() > TOLERANCE
}

fn assert_stable(label: &str, ui: &CompiledUi, view: &ViewState, renderer: &iced::Renderer) {
    let inner = DemoReads::default();
    let mut baseline = None;
    let mut failures = Vec::new();
    for (step, held) in STEPS {
        let reads = SteppedReads {
            held,
            inner: &inner,
        };
        let laid = boxes(ui, view, &reads, renderer);
        assert!(
            !laid.is_empty(),
            "{label} laid out no control or container boxes at `{step}`"
        );
        let Some(before) = baseline.as_ref() else {
            baseline = Some(laid);
            continue;
        };
        for (name, rect) in before {
            match laid.get(name) {
                Some(after) if !moved(*rect, *after) => {}
                Some(after) => failures.push(format!(
                    "{label} `{name}` moved from {rect:?} to {after:?} at `{step}`"
                )),
                None => failures.push(format!("{label} `{name}` left the layout at `{step}`")),
            }
        }
        for name in laid.keys() {
            if !before.contains_key(name) {
                failures.push(format!("{label} `{name}` entered the layout at `{step}`"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "these boxes changed across gallery readings: {failures:#?}"
    );
}

#[kithara::test(timeout(Long))]
fn every_module_demo_keeps_size_stability_across_read_steps() {
    let renderer = immediate::renderer();
    for module in sections::modules().iter().copied() {
        let (ui, view) = standing(sections::MODULES, Some(module));
        assert_stable(&format!("module {module}"), &ui, &view, &renderer);
    }
}

#[kithara::test(timeout(Long))]
fn every_gallery_page_keeps_size_stability_across_read_steps() {
    let renderer = immediate::renderer();
    for tab in sections::pages().iter().copied() {
        let (ui, view) = standing(tab, None);
        assert_stable(&format!("page {tab}"), &ui, &view, &renderer);
    }
}
