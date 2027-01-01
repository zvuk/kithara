use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};

use iced::{
    Event, Point, Rectangle, Size, Vector,
    advanced::{
        Shell, clipboard, input_method,
        layout::{Layout, Limits},
        overlay::Nested,
        widget::Tree,
    },
    mouse,
};
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    compile::{CompiledNode, CompiledUi, SplitCell, compile},
    draw::Rect,
    expand::{Binding, ControlSpec, ExpandedNode, MeasureSpec},
    ids::InternId,
    module::{ChromeStyle, ViewSet, VuStereoStyle},
    render::{Clock, Ctx, Published, ReadValue, Reads, tree},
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
const WIDTH: f32 = 1280.0;

#[derive(Clone, Copy)]
enum Held {
    Flag(bool),
    Number(f64),
    Text(&'static str),
}

struct SteppedReads<'reads> {
    held: &'reads [(&'static str, Held)],
    domain: Option<(&'reads str, ReadValue<'reads>)>,
    inner: &'reads DemoReads,
    requested: Option<&'reads RefCell<BTreeSet<String>>>,
}

impl Reads for SteppedReads<'_> {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        if let Some((key, value)) = &self.domain
            && *key == endpoint
        {
            return Some(*value);
        }
        let id = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        if let Some(requested) = self.requested {
            requested.borrow_mut().insert(id.to_owned());
        }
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

type Step<'step> = (&'step str, &'step [(&'step str, Held)]);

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

enum Domain {
    Labels(Vec<InternId>),
    Indices(usize),
    Reading,
}

#[derive(Default)]
struct Snapshot {
    rects: BTreeMap<String, Rect>,
    interactive: BTreeSet<String>,
    targets: BTreeSet<(u32, u32, String)>,
    content: Option<Box<ExpandedNode>>,
    confirmed: BTreeSet<String>,
    disabled: BTreeSet<String>,
    domains: BTreeMap<String, Domain>,
    surfaces: BTreeSet<String>,
    commands: BTreeSet<String>,
    searches: BTreeSet<String>,
    drags: BTreeSet<String>,
    enclosing: Option<String>,
    owners: BTreeMap<String, String>,
    fallbacks: BTreeMap<String, InternId>,
    expected: BTreeSet<String>,
}

impl Snapshot {
    fn control(
        &mut self,
        ui: &CompiledUi,
        path: &str,
        layout: Layout<'_>,
        read: Option<&Binding>,
        spec: &ControlSpec,
    ) {
        self.rects.insert(path.to_owned(), bounds_rect(layout));
        if let Some(owner) = &self.enclosing {
            self.owners.insert(path.to_owned(), owner.clone());
        }
        if let Some(binding) = read {
            let domain = match spec {
                ControlSpec::Select { options, label } => {
                    let fallback = (!ui.resolve(*label).is_empty()).then_some(*label);
                    Domain::Labels(options.iter().copied().chain(fallback).collect())
                }
                ControlSpec::Segmented { items } => Domain::Indices(items.len()),
                _ => Domain::Reading,
            };
            self.domains
                .insert(ui.resolve(binding.key).to_owned(), domain);
        } else if let ControlSpec::Select { options, label } = spec {
            let fallback = if ui.resolve(*label).is_empty() {
                options.first().unwrap_or(label)
            } else {
                label
            };
            self.fallbacks.insert(path.to_owned(), *fallback);
        }
    }

    fn check_fallbacks(&self, ui: &CompiledUi, semantics: &tree::Semantics) {
        for (path, label) in &self.fallbacks {
            assert_eq!(semantics.value(path), Some(ui.resolve(*label)), "{path}");
        }
    }

    fn mark(&mut self, path: &str, spec: &ControlSpec, ctx: Ctx<'_, '_>) {
        match spec {
            ControlSpec::Knob { disabled, .. } if ctx.flag(disabled.as_ref()) => {
                self.disabled.insert(path.to_owned());
                return;
            }
            ControlSpec::Knob { .. }
            | ControlSpec::Fader { .. }
            | ControlSpec::Crossfader { .. }
            | ControlSpec::VuStereo {
                style: VuStereoStyle::Main,
            }
            | ControlSpec::VuVertical { .. } => {
                self.drags.insert(path.to_owned());
            }
            ControlSpec::Search => {
                self.searches.insert(path.to_owned());
            }
            ControlSpec::Button { .. }
            | ControlSpec::SettingsButton
            | ControlSpec::PresetSelector
            | ControlSpec::Chip { .. }
            | ControlSpec::Checkbox
            | ControlSpec::Toggle
            | ControlSpec::TabLarge { .. }
            | ControlSpec::NavItem { .. }
            | ControlSpec::Segmented { .. } => {}
            _ => return,
        }
        self.interactive.insert(path.to_owned());
    }

    fn overlay(&mut self, path: &str, layout: Layout<'_>) {
        self.rects.insert(path.to_owned(), bounds_rect(layout));
        self.target(path, layout);
        let children = children(layout);
        for (index, child) in children.into_iter().enumerate() {
            self.overlay(&format!("{path}/{index}"), child);
        }
    }

    fn range_targets(&mut self, path: &str, layout: Layout<'_>, value: Option<ReadValue<'_>>) {
        let Some(ReadValue::Range(range)) = value else {
            panic!("missing range fixture for {path}");
        };
        let bounds = layout.bounds();
        assert!(
            bounds.width >= 1.0 && bounds.height > 0.0,
            "{path}: {bounds:?}"
        );
        let y = bounds.center().y;
        for (edge, value) in [("min", range.min), ("max", range.max)] {
            let x = bounds.x + (bounds.width * value).clamp(0.5, bounds.width - 0.5);
            let handle = format!("{path}/{edge}");
            self.interactive.insert(handle.clone());
            self.drags.insert(handle.clone());
            self.targets.insert((x.to_bits(), y.to_bits(), handle));
        }
    }

    fn probe(
        &mut self,
        layout: Layout<'_>,
        mut deliver: impl FnMut(
            Event,
            mouse::Cursor,
        ) -> (iced::advanced::layout::Node, Vec<Published>, bool),
    ) {
        for &(x, y, ref path) in &self.targets {
            let position = Point::new(f32::from_bits(x), f32::from_bits(y));
            assert!(
                Rectangle::with_size(Size::new(WIDTH, HEIGHT)).contains(position),
                "{path}"
            );
            let active = self.interactive.contains(path);
            let mut step = |event, at| {
                let press = matches!(event, Event::Mouse(mouse::Event::ButtonPressed(_)));
                let (next, messages, captured) = deliver(event, mouse::Cursor::Available(at));
                compare_layout(path, layout, Layout::new(&next));
                if press && self.disabled.contains(path) {
                    assert!(
                        !captured && messages.is_empty(),
                        "disabled knob accepted a press on {path}"
                    );
                }
                let mut answered = false;
                for message in messages {
                    if let Published::Gesture { path: actual, .. } = message {
                        if active || self.owners.contains_key(path) {
                            assert!(
                                actual == *path || self.owners.get(path) == Some(&actual),
                                "{path} reached {actual} at {at:?}"
                            );
                        }
                        answered = true;
                    }
                }
                answered
            };
            step(
                Event::Mouse(mouse::Event::CursorMoved { position }),
                position,
            );
            let mut answered = step(
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                position,
            );
            if active && !answered && self.drags.contains(path) {
                for offset in [-8.0, 8.0] {
                    let drag = Point::new(position.x, position.y + offset);
                    answered = step(
                        Event::Mouse(mouse::Event::CursorMoved { position: drag }),
                        drag,
                    );
                    if answered {
                        break;
                    }
                }
            }
            answered |= step(
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                position,
            );
            if self.searches.contains(path) {
                answered |= step(
                    Event::InputMethod(input_method::Event::Commit("x".to_owned())),
                    position,
                );
            }
            if active {
                assert!(answered, "missing gesture on {path} at {position:?}");
                self.confirmed.insert(path.clone());
            }
        }
    }

    fn surface(&mut self, node: &ExpandedNode, ui: &CompiledUi, ctx: Ctx<'_, '_>) {
        if let ExpandedNode::Popover { open, content, .. }
        | ExpandedNode::Modal { open, content, .. } = node
        {
            self.surfaces.insert(ui.resolve(open.key).to_owned());
            if ctx.flag(Some(open)) {
                assert!(
                    self.content.replace(content.clone()).is_none(),
                    "multiple surfaces for {}",
                    ui.resolve(open.key)
                );
            }
        }
    }

    fn surface_controls(&mut self, node: &ExpandedNode, ui: &CompiledUi, ctx: Ctx<'_, '_>) {
        match node {
            ExpandedNode::Row { children, .. }
            | ExpandedNode::Column { children, .. }
            | ExpandedNode::Slot { children, .. } => {
                for child in children {
                    self.surface_controls(child, ui, ctx);
                }
            }
            ExpandedNode::Optional { .. } if expanded_hidden(node, ctx) => {}
            ExpandedNode::Optional { child, .. } | ExpandedNode::Scroll { child, .. } => {
                self.surface_controls(child, ui, ctx);
            }
            ExpandedNode::Pressable { path, child, .. } => {
                let path = ui.resolve(*path).to_owned();
                self.interactive.insert(path.clone());
                self.commands.insert(path);
                self.surface_controls(child, ui, ctx);
            }
            ExpandedNode::Control {
                path, size, spec, ..
            } => {
                self.mark(ui.resolve(*path), spec, ctx);
                if size.is_some() {
                    self.expected.insert(ui.resolve(*path).to_owned());
                }
            }
            other => panic!("unmeasured surface node: {other:?}"),
        }
    }

    fn target(&mut self, path: &str, layout: Layout<'_>) {
        let bounds = layout.bounds();
        if bounds.width > 0.0 && bounds.height > 0.0 {
            let Some(visible) =
                bounds.intersection(&Rectangle::with_size(Size::new(WIDTH, HEIGHT)))
            else {
                assert!(
                    !self.expected.contains(path) && !self.commands.contains(path),
                    "offscreen {path}"
                );
                self.interactive.remove(path);
                return;
            };
            let at = visible.center();
            self.targets
                .insert((at.x.to_bits(), at.y.to_bits(), path.to_owned()));
        }
    }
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

fn boxes(
    ui: &CompiledUi,
    view: &ViewState,
    reads: &dyn Reads,
    renderer: &mut iced::Renderer,
    pointers: bool,
) -> Snapshot {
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
    let mut out = Snapshot::default();
    walk_compiled(&ui.root, ui, ctx, content, "", 0, &mut out);
    let viewport = Rectangle::with_size(Size::new(WIDTH, HEIGHT));
    if !out.fallbacks.is_empty() {
        let mut semantics = tree::Semantics::default();
        element
            .as_widget_mut()
            .operate(&mut state, layout, renderer, &mut semantics);
        out.check_fallbacks(ui, &semantics);
        out.fallbacks.clear();
    }
    if pointers && out.content.is_none() {
        let limits = Limits::new(Size::ZERO, viewport.size());
        out.probe(layout, |event, cursor| {
            let widget = element.as_widget_mut();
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
            let captured = shell.is_event_captured();
            (
                widget.layout(&mut state, renderer, &limits),
                messages,
                captured,
            )
        });
    }
    if let Some(overlay) =
        element
            .as_widget_mut()
            .overlay(&mut state, layout, renderer, &viewport, Vector::ZERO)
    {
        let mut surface = Nested::new(overlay);
        let node = surface.layout(renderer, viewport.size());
        let layout = Layout::new(&node);
        out.targets.clear();
        out.overlay("overlay", layout);
        let mut semantics = tree::Semantics::default();
        surface.operate(layout, renderer, &mut semantics);
        if let Some(content) = out.content.take() {
            out.interactive.clear();
            out.surface_controls(&content, ui, ctx);
            let ExpandedNode::Column { children, .. } = content.as_ref() else {
                panic!("expected surface column")
            };
            let count = children
                .iter()
                .filter(|child| !expanded_hidden(child, ctx))
                .count();
            let flex = surface_rows(layout, count).expect("mounted surface column");
            walk_visible_children(children, ui, ctx, flex, "surface", &mut out);
        }
        for path in &out.expected {
            let rect = out
                .rects
                .get(path)
                .unwrap_or_else(|| panic!("missing overlay control {path}"));
            assert!(rect.w > 0.0 && rect.h > 0.0, "{path}: {rect:?}");
            assert_eq!(Some(*rect), semantics.bounds(path), "{path}");
        }
        out.check_fallbacks(ui, &semantics);
        if pointers {
            out.probe(layout, |event, cursor| {
                let mut messages = Vec::new();
                let mut shell = Shell::new(&mut messages);
                surface.update(
                    &event,
                    layout,
                    cursor,
                    renderer,
                    &mut clipboard::Null,
                    &mut shell,
                );
                let captured = shell.is_event_captured();
                (
                    surface.layout(renderer, viewport.size()),
                    messages,
                    captured,
                )
            });
        }
    } else {
        assert!(out.content.is_none(), "missing overlay: {:?}", out.expected);
    }
    if pointers {
        assert_eq!(
            out.interactive,
            out.confirmed,
            "untested: {:?}",
            out.interactive
                .difference(&out.confirmed)
                .collect::<Vec<_>>()
        );
    }
    out
}

fn compare_layout(path: &str, before: Layout<'_>, after: Layout<'_>) {
    assert_eq!(before.bounds(), after.bounds(), "{path}");
    assert_eq!(
        before.children().count(),
        after.children().count(),
        "{path}"
    );
    for (a, b) in before.children().zip(after.children()) {
        compare_layout(path, a, b);
    }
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
    out: &mut Snapshot,
) {
    match node {
        CompiledNode::Optional { child, .. } => {
            if !compiled_hidden(node, ctx) {
                walk_compiled(child, ui, ctx, layout, parent, position, out);
            }
        }
        CompiledNode::Adaptive { base, steps, .. } => {
            let path = positional_path(parent, "adaptive", position);
            out.rects.insert(path.clone(), bounds_rect(layout));
            let drawn = drawn_branch(layout);
            let branch_layout = children(layout)
                .get(drawn)
                .copied()
                .unwrap_or_else(|| panic!("adaptive `{path}` is missing branch {drawn}"));
            let branch = if drawn == 0 {
                base
            } else {
                &steps[drawn - 1].1
            };
            walk_compiled(branch, ui, ctx, branch_layout, &path, 0, out);
        }
        CompiledNode::Split {
            children: cells, ..
        } => {
            let path = positional_path(parent, "split", position);
            out.rects.insert(path.clone(), bounds_rect(layout));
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
            out.rects.insert(path.clone(), bounds_rect(layout));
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
    out: &mut Snapshot,
) {
    out.surface(node, ui, ctx);
    match node {
        ExpandedNode::Scroll { id, child, .. } => {
            let path = named_path(parent, ui.resolve(*id));
            out.rects.insert(path.clone(), bounds_rect(layout));
            walk_expanded(child, ui, ctx, first_child(layout, &path), &path, 0, out);
        }
        ExpandedNode::Placed { path, child, .. } => {
            out.target(ui.resolve(*path), layout);
            let path = ui.resolve(*path).to_owned();
            out.rects.insert(path.clone(), bounds_rect(layout));
            walk_expanded(child, ui, ctx, first_child(layout, &path), &path, 0, out);
        }
        ExpandedNode::Control {
            path, read, spec, ..
        } => {
            let path = ui.resolve(*path);
            out.mark(path, spec, ctx);
            if matches!(spec, ControlSpec::Range) {
                out.range_targets(
                    path,
                    layout,
                    read.as_ref().and_then(|binding| ctx.read(binding)),
                );
            } else {
                out.target(path, layout);
            }
            out.control(ui, path, layout, read.as_ref(), spec);
        }
        ExpandedNode::Modal { path, .. } => {
            out.rects
                .insert(ui.resolve(*path).to_owned(), bounds_rect(layout));
        }
        ExpandedNode::Popover { path, anchor, .. } => {
            out.rects
                .insert(ui.resolve(*path).to_owned(), bounds_rect(layout));
            let content = if boxed(node) {
                first_child(layout, ui.resolve(*path))
            } else {
                layout
            };
            walk_expanded(anchor, ui, ctx, content, parent, position, out);
        }
        ExpandedNode::Pressable { path, child, .. } => {
            out.interactive.insert(ui.resolve(*path).to_owned());
            out.target(ui.resolve(*path), layout);
            let path = ui.resolve(*path).to_owned();
            out.rects.insert(path.clone(), bounds_rect(layout));
            let content = if boxed(node) {
                first_child(layout, &path)
            } else {
                layout
            };
            let previous = out.enclosing.replace(path.clone());
            walk_expanded(child, ui, ctx, content, &path, 0, out);
            out.enclosing = previous;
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
            out.rects.insert(path.clone(), bounds_rect(layout));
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
        _ => walk_container(node, ui, ctx, layout, parent, position, out),
    }
}

fn walk_container(
    node: &ExpandedNode,
    ui: &CompiledUi,
    ctx: Ctx<'_, '_>,
    layout: Layout<'_>,
    parent: &str,
    position: usize,
    out: &mut Snapshot,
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
            out.rects.insert(path.clone(), bounds_rect(layout));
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
            out.rects.insert(path.clone(), bounds_rect(layout));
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
            out.rects.insert(path.clone(), bounds_rect(layout));
            walk_stage(kids, size.is_some(), ui, ctx, layout, &path, out);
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
struct AdaptiveBranch<'node> {
    measure: &'node MeasureSpec,
    base: &'node ExpandedNode,
    steps: &'node [(f32, ExpandedNode)],
}

fn walk_adaptive(
    adaptive: AdaptiveBranch<'_>,
    ui: &CompiledUi,
    ctx: Ctx<'_, '_>,
    content: Layout<'_>,
    path: &str,
    out: &mut Snapshot,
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
    out: &mut Snapshot,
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
    out: &mut Snapshot,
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
    out: &mut Snapshot,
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
    const TOLERANCE: f32 = 1e-3;

    (before.x - after.x).abs() > TOLERANCE
        || (before.y - after.y).abs() > TOLERANCE
        || (before.w - after.w).abs() > TOLERANCE
        || (before.h - after.h).abs() > TOLERANCE
}

fn steps() -> &'static [Step<'static>] {
    const STEPS: &[Step<'_>] = &[
        ("default", &[]),
        (
            "short",
            &[
                ("gallery.menu.bpm", Held::Text("99")),
                ("clock.bpm", Held::Text("60.00")),
                ("clock.source", Held::Text("A")),
                ("clock.warning", Held::Text("OK")),
                ("deck.playback.tempo", Held::Text("+0.0%")),
                ("deck.stream.quality", Held::Text("AUTO")),
                ("engine.latency", Held::Text("0.0 MS")),
                ("engine.load", Held::Number(0.05)),
                ("gallery.routing.position", Held::Number(0.0)),
                ("gallery.routing.amount", Held::Number(0.0)),
                ("gallery.routing.mode", Held::Number(0.0)),
                ("gallery.routing.pressed", Held::Text("")),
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
                ("gallery.menu.bpm", Held::Text("100.00")),
                ("clock.bpm", Held::Text("180.00")),
                ("clock.source", Held::Text("MIDI")),
                ("clock.warning", Held::Text("ALL SOURCES STABLE")),
                ("deck.playback.tempo", Held::Text("-100.0%")),
                ("deck.stream.quality", Held::Text("AUTO\u{b7}320k")),
                ("engine.latency", Held::Text("100.0 MS")),
                ("engine.load", Held::Number(1.00)),
                ("gallery.routing.position", Held::Number(-1.0)),
                ("gallery.routing.amount", Held::Number(1.0)),
                ("gallery.routing.mode", Held::Number(2.0)),
                ("gallery.routing.pressed", Held::Text("INSERT-ZERO")),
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
        (
            "inactive",
            &[
                ("deck.playback.playing", Held::Flag(false)),
                ("deck.playback.synced", Held::Flag(false)),
                ("demo.deck_tag.active", Held::Flag(false)),
                ("gallery.scene.sparked", Held::Flag(false)),
                ("gallery.menu.selected", Held::Flag(false)),
                ("deck.eq.selected", Held::Flag(false)),
                ("deck.key.locked", Held::Flag(false)),
                ("deck.stream.variant_active", Held::Flag(false)),
                ("clock.source.active", Held::Flag(false)),
                ("clock.source.synced", Held::Flag(false)),
                ("pivot.portal.active", Held::Flag(false)),
                ("ui.layout.selected", Held::Flag(false)),
                ("ui.module.on", Held::Flag(false)),
                ("ui.window.active", Held::Flag(false)),
                ("ui.window.can_open", Held::Flag(false)),
            ],
        ),
        (
            "active",
            &[
                ("deck.playback.playing", Held::Flag(true)),
                ("deck.playback.synced", Held::Flag(true)),
                ("demo.deck_tag.active", Held::Flag(true)),
                ("gallery.scene.sparked", Held::Flag(true)),
                ("gallery.menu.selected", Held::Flag(true)),
                ("deck.eq.selected", Held::Flag(true)),
                ("deck.key.locked", Held::Flag(true)),
                ("deck.stream.variant_active", Held::Flag(true)),
                ("clock.source.active", Held::Flag(true)),
                ("clock.source.synced", Held::Flag(true)),
                ("pivot.portal.active", Held::Flag(true)),
                ("ui.layout.selected", Held::Flag(true)),
                ("ui.module.on", Held::Flag(true)),
                ("ui.window.active", Held::Flag(true)),
                ("ui.window.can_open", Held::Flag(true)),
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
            &[("deck.stream.quality", Held::Text("AUTO\u{b7}320k"))],
        ),
    ];

    STEPS
}

fn assert_stable(label: &str, ui: &CompiledUi, view: &ViewState, renderer: &mut iced::Renderer) {
    let inner = DemoReads::default();
    let mut baseline = None;
    let mut failures = Vec::new();
    let requested = RefCell::new(BTreeSet::new());
    for (step, held) in steps() {
        if !held.is_empty()
            && !held
                .iter()
                .any(|(key, _)| requested.borrow().contains(*key))
        {
            continue;
        }
        let reads = SteppedReads {
            held,
            inner: &inner,
            domain: None,
            requested: held.is_empty().then_some(&requested),
        };
        let snapshot = boxes(ui, view, &reads, renderer, false);
        let laid = snapshot.rects;
        if *step == "default" {
            for (key, values) in snapshot.domains {
                let domain = match values {
                    Domain::Labels(items) => items
                        .into_iter()
                        .map(|item| ReadValue::Text(ui.resolve(item)))
                        .collect(),
                    Domain::Indices(count) => (0..count)
                        .map(|index| ReadValue::Scalar(num_traits::cast::AsPrimitive::as_(index)))
                        .collect(),
                    Domain::Reading if key.starts_with("deck.key.sounding@") => {
                        vec![ReadValue::Text("4m"), ReadValue::Text("11m")]
                    }
                    Domain::Reading => match inner.get(&key) {
                        Some(ReadValue::Bool(_)) => {
                            vec![ReadValue::Bool(false), ReadValue::Bool(true)]
                        }
                        Some(ReadValue::Scalar(_)) => {
                            vec![ReadValue::Scalar(0.0), ReadValue::Scalar(1.0)]
                        }
                        Some(ReadValue::Text(_)) => crate::demo::constant_read(&key).map_or_else(
                            || vec![ReadValue::Text("0"), ReadValue::Text("111:11:11")],
                            |value| vec![value],
                        ),
                        _ => Vec::new(),
                    },
                };
                for value in domain {
                    if inner.get(&key) == Some(value) {
                        continue;
                    }
                    let stepped = SteppedReads {
                        inner: &inner,
                        held: &[],
                        domain: Some((&key, value)),
                        requested: None,
                    };
                    let next = boxes(ui, view, &stepped, renderer, false);
                    assert_eq!(laid.len(), next.rects.len(), "{label} {key}");
                    for (name, before) in &laid {
                        let after = next.rects[name];
                        assert!(
                            !moved(*before, after),
                            "{label} {key}: {name} moved {before:?} -> {after:?}"
                        );
                    }
                }
            }
        }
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
    let mut renderer = immediate::renderer();
    for module in sections::modules().iter().copied() {
        let (ui, view) = standing(sections::MODULES, Some(module));
        assert_stable(&format!("module {module}"), &ui, &view, &mut renderer);
    }
}

#[kithara::test(timeout(Long))]
#[case(0)]
#[case(1)]
#[case(2)]
#[case(3)]
fn every_gallery_page_keeps_size_stability_across_read_steps(#[case] offset: usize) {
    let mut renderer = immediate::renderer();
    for tab in sections::pages().iter().copied().skip(offset).step_by(4) {
        let (ui, view) = standing(tab, None);
        assert_stable(&format!("page {tab}"), &ui, &view, &mut renderer);
    }
}

#[kithara::test(timeout(Long))]
#[case(0)]
#[case(1)]
#[case(2)]
#[case(3)]
#[case(4)]
#[case(5)]
#[case(6)]
#[case(7)]
#[case(8)]
#[case(9)]
#[case(10)]
#[case(11)]
#[case(12)]
#[case(13)]
#[case(14)]
#[case(15)]
fn every_gallery_control_keeps_its_neighbours_during_pointer_input(#[case] offset: usize) {
    let mut renderer = immediate::renderer();
    let reads = DemoReads::default();
    for shot in Shot::all().into_iter().skip(offset).step_by(16) {
        let (ui, mut view) = standing(shot.tab, shot.module);
        for key in shot.opens() {
            view.set(key, ViewSet::Off);
        }
        let snapshot = boxes(&ui, &view, &reads, &mut renderer, true);
        assert!(!snapshot.rects.is_empty(), "{shot:?}");
    }
}

#[kithara::test(timeout(Long))]
fn each_gallery_surface_measures_its_open_controls() {
    let mut renderer = immediate::renderer();
    let mut contexts = BTreeSet::new();
    for shot in Shot::all() {
        let (ui, mut view) = standing(shot.tab, shot.module);
        let reads = DemoReads::default();
        let surfaces = boxes(&ui, &view, &reads, &mut renderer, false).surfaces;
        for key in shot.opens() {
            assert!(surfaces.contains(key), "{shot:?} missing {key}");
            view.set(key, ViewSet::Off);
        }
        for state in surfaces {
            view.set(&state, ViewSet::On);
            let opened = boxes(&ui, &view, &reads, &mut renderer, true);
            assert!(!opened.expected.is_empty(), "{shot:?} {state}");
            if let Some(track) = state.strip_prefix("ctx/") {
                for id in [
                    "pop-title",
                    "pop-meta",
                    "deck-a-label",
                    "deck-b-label",
                    "queue-label",
                    "energy",
                ] {
                    let path = format!("ctx/track-{track}/{id}");
                    assert!(opened.rects.contains_key(&path), "{path}");
                }
                for id in ["deck-a", "deck-b", "queue"] {
                    let path = format!("ctx/track-{track}/{id}");
                    assert!(opened.confirmed.contains(&path), "{path}");
                }
                contexts.insert(state.clone());
            }
            if !shot.opens().any(|key| key == state) {
                assert_stable(&state, &ui, &view, &mut renderer);
            }
            view.set(&state, ViewSet::Off);
        }
    }
    assert_eq!(contexts.len(), 4);
}
