use std::{any::Any, ops::Range};

use iced::{
    Background, Border, Color, Element, Length, Padding, Rectangle, Size,
    advanced::{
        layout::Layout,
        mouse::Cursor,
        widget::{Id, Operation},
    },
    alignment::{Horizontal, Vertical},
    widget,
    widget::{Container, Space, container, container::Style as ContainerStyle, tooltip::Position},
};

use super::{
    control::{HostedControl, append_control_descriptors, append_control_targets},
    host::ModuleHost,
};
use crate::{
    consts,
    draw::Transform,
    engine::{Descriptor, Engine, PickerSnapshot, Presses, Target},
    expand::{ExpandedNode, header_path},
    hosts::{
        hosted::{HostedControlPlan, Resolving},
        picker::picker_hits,
        scroll::Bar,
        solve,
    },
    iced::{
        immediate::{clipped, corner_radius, frame_overlay},
        skin::IcedSkin,
    },
    interact::{PointerId, PointerInput, iced as iced_interact},
    layout::{FrameCorners, FrameSides},
    module::ChromeStyle,
    render::{Published, Skin, document::Ctx},
    size::{SizeSpec, Snapshot, branch, floats, is_hidden},
    skin::ColorRole,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PressKind {
    Free,
    Activation,
    Control,
    Custom,
    Blocked,
}

pub(crate) struct Picked {
    pub(crate) viewport: Option<String>,
    pub(crate) route: Option<String>,
    pub(crate) kind: PressKind,
}

impl Picked {
    pub(crate) fn control(path: &str, kind: PressKind) -> Self {
        Self {
            viewport: None,
            route: Some(path.to_owned()),
            kind,
        }
    }

    pub(crate) fn surface(kind: PressKind) -> Self {
        Self {
            viewport: None,
            route: None,
            kind,
        }
    }

    pub(crate) fn vetoes(&self) -> bool {
        matches!(self.kind, PressKind::Blocked)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Probe {
    pub(crate) pointer: PointerInput,
    pub(crate) clip: Rectangle,
}

impl Probe {
    pub(crate) fn cursor(self) -> Cursor {
        self.pointer
            .at
            .map_or(Cursor::Unavailable, |at| Cursor::Available(at.into()))
    }

    pub(crate) fn within(self, bounds: Rectangle) -> Option<Self> {
        let x = self.clip.x.max(bounds.x);
        let y = self.clip.y.max(bounds.y);
        let right = (self.clip.x + self.clip.width).min(bounds.x + bounds.width);
        let bottom = (self.clip.y + self.clip.height).min(bounds.y + bounds.height);
        let clip = Rectangle {
            x,
            y,
            width: (right - x).max(0.0),
            height: (bottom - y).max(0.0),
        };
        self.cursor().is_over(clip).then_some(Self { clip, ..self })
    }
}

struct Request(Option<Probe>);
struct Report(Option<Picked>);
struct Miss(String);

pub(crate) struct Capture(pub(crate) PointerId);

pub(crate) struct Pick {
    probe: Probe,
    pub(crate) target: Option<Picked>,
    pub(crate) misses: Vec<String>,
}

impl Pick {
    pub(crate) const fn new(probe: Probe) -> Self {
        Self {
            probe,
            target: None,
            misses: Vec::new(),
        }
    }

    pub(crate) fn request(operation: &mut dyn Operation, bounds: Rectangle) -> Option<Probe> {
        let mut request = Request(None);
        operation.custom(None, bounds, &mut request);
        request.0
    }

    pub(crate) fn report(operation: &mut dyn Operation, bounds: Rectangle, target: Picked) {
        operation.custom(None, bounds, &mut Report(Some(target)));
    }

    pub(crate) fn miss(operation: &mut dyn Operation, bounds: Rectangle, path: &str) {
        operation.custom(None, bounds, &mut Miss(path.to_owned()));
    }

    pub(crate) fn finish(self, operation: &mut dyn Operation, bounds: Rectangle) {
        for path in self.misses {
            operation.custom(None, bounds, &mut Miss(path));
        }
        if let Some(target) = self.target {
            Self::report(operation, bounds, target);
        }
    }

    pub(crate) fn vetoed(&self) -> bool {
        self.target.as_ref().is_some_and(Picked::vetoes)
    }
}

impl Operation for Pick {
    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Any) {
        if let Some(request) = state.downcast_mut::<Request>() {
            request.0 = Some(self.probe);
        } else if let Some(report) = state.downcast_mut::<Report>() {
            if !self.vetoed()
                && let Some(target) = report.0.take()
            {
                self.target = Some(target);
            }
        } else if let Some(miss) = state.downcast_mut::<Miss>() {
            self.misses.push(std::mem::take(&mut miss.0));
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
}

pub(crate) struct Rendered<'a> {
    element: Element<'a, Published>,
    align: Horizontal,
}

impl<'a> Rendered<'a> {
    pub(super) const fn new(element: Element<'a, Published>, align: Horizontal) -> Self {
        Self { element, align }
    }

    pub(super) const fn leading(element: Element<'a, Published>) -> Self {
        Self::new(element, Horizontal::Left)
    }

    pub(super) fn map(
        self,
        wrap: impl FnOnce(Element<'a, Published>) -> Element<'a, Published>,
    ) -> Self {
        Self::new(wrap(self.element), self.align)
    }
}

pub(super) fn hinted<'a>(
    element: Element<'a, Published>,
    hint: Option<&str>,
    skin: &Skin,
) -> Element<'a, Published> {
    let label = hint.map_or_else(|| Space::new().into(), |hint| hint_pill(hint, skin));
    widget::tooltip(element, label, Position::Right)
        .gap(consts::HINT_GAP)
        .into()
}

fn hint_pill<'a>(hint: &str, skin: &Skin) -> Element<'a, Published> {
    let style = ContainerStyle::default()
        .background(skin.color(skin.pop.background))
        .border(skin.border(skin.pop.frame));
    let text = skin.nav.text;
    let label = widget::text(hint.to_owned()).size(text.size);
    container(label.color(skin.color(text.color)))
        .padding(padding(consts::HINT_PAD_X, consts::HINT_PAD_Y))
        .style(move |_| style)
        .into()
}

pub(super) fn padding(horizontal: f32, vertical: f32) -> Padding {
    Padding::ZERO
        .top(vertical)
        .bottom(vertical)
        .left(horizontal)
        .right(horizontal)
}

pub(super) fn filled<'a>(
    element: Container<'a, Published>,
    background: Option<ColorRole>,
    alpha: Option<f32>,
    round: FrameCorners,
    skin: &Skin,
) -> Element<'a, Published> {
    let Some(role) = background else {
        return element.into();
    };
    let color = Color {
        a: alpha.unwrap_or(1.0),
        ..skin.color(role)
    };
    let radius = corner_radius(round, skin);
    element
        .style(move |_| {
            ContainerStyle::default()
                .background(Background::Color(color))
                .border(Border::default().rounded(radius))
        })
        .into()
}

pub(super) fn bordered<'a>(
    element: Element<'a, Published>,
    frame: Option<FrameSides>,
    tone: (ColorRole, f32),
    size: (Length, Length),
    skin: &Skin,
) -> Element<'a, Published> {
    let (role, width) = tone;
    match frame {
        Some(sides) => frame_overlay(element, sides, size, skin.color(role), width),
        None => element,
    }
}

pub(super) fn effective_size(
    node: &ExpandedNode,
    skin: &Skin,
    snapshot: &dyn Snapshot,
) -> Option<SizeSpec> {
    crate::size::effective_size(node, skin.document(), snapshot)
}

pub(super) fn apply_size<'a>(
    rendered: Rendered<'a>,
    size: Option<SizeSpec>,
) -> Element<'a, Published> {
    let Rendered { element, align } = rendered;
    let Some(size) = size else {
        return element;
    };
    let intrinsic = element.as_widget().size_hint();
    let width = solve::over(size.w, intrinsic.width.into());
    let height = solve::over(size.h, intrinsic.height.into());
    container(element)
        .width(Length::from(width))
        .height(Length::from(height))
        .align_x(align)
        .align_y(Vertical::Center)
        .into()
}

pub(super) fn apply_box<'a>(
    path: &str,
    rendered: Rendered<'a>,
    declared: Option<solve::Size<solve::Length>>,
) -> Element<'a, Published> {
    let Rendered { element, align } = rendered;
    let Some(declared) = declared else {
        return element;
    };
    container(element)
        .id(path.to_owned())
        .width(Length::from(declared.width))
        .height(Length::from(declared.height))
        .align_x(align)
        .align_y(Vertical::Center)
        .into()
}

pub(super) enum HostedLayout {
    Leaf(String),
    Transformed(Transform, Box<Self>),
    Mask(
        Transform,
        Option<Box<crate::module::HitRegion>>,
        Option<Box<Self>>,
    ),
    Chrome {
        drop: Option<HostedControlPlan<()>>,
        header: Option<String>,
        collapsed: bool,
    },
    Group {
        sized: bool,
        surfaced: Option<String>,
        painted: bool,
        framed: bool,
        children: Vec<Self>,
    },
    Slot {
        sized: bool,
        children: Vec<Self>,
    },
    Stage {
        children: Vec<Self>,
    },
    Measured {
        children: Vec<Self>,
    },
    Wrapper {
        sized: bool,
        child: Box<Self>,
    },
    Scroll {
        viewport: Option<String>,
        grip: Option<String>,
        rail: f32,
        child: Box<Self>,
    },
    Control(Option<HostedControl>),
    SelfMeasuredControl(Option<HostedControl>),
    Pressable {
        transform: Transform,
        sized: bool,
        plan: HostedControlPlan<()>,
        child: Option<Box<Self>>,
    },
}

impl HostedLayout {
    pub(super) fn new(node: &ExpandedNode, ctx: Ctx<'_, '_>, skin: &Skin) -> Self {
        let snapshot: &dyn Snapshot = &ctx;
        let lit = matches!(node, ExpandedNode::Row { active: Some(flag), active_background: Some(_), .. } if ctx.flag(Some(flag)));
        match node {
            ExpandedNode::Row {
                size,
                surface,
                background,
                background_alpha,
                frame,
                children,
                ..
            }
            | ExpandedNode::Column {
                size,
                surface,
                background,
                background_alpha,
                frame,
                children,
                ..
            } => Self::Group {
                sized: size.is_some(),
                surfaced: surface.as_ref().map(|s| ctx.ui.route(s.path).to_owned()),
                painted: (lit || background.is_some()) && background_alpha.unwrap_or(1.0) > 0.0,
                framed: frame.is_some(),
                children: children
                    .iter()
                    .filter(|child| !is_hidden(*child, snapshot))
                    .map(|child| Self::new(child, ctx, skin))
                    .collect(),
            },
            ExpandedNode::Object {
                path,
                hit_region,
                decorative,
                ..
            } if *decorative || hit_region.is_some() => Self::Leaf(ctx.ui.route(*path).to_owned()),
            ExpandedNode::Object { child, .. } => {
                Self::Transformed(node.object_pose(ctx), Box::new(Self::new(child, ctx, skin)))
            }
            ExpandedNode::Optional { child, .. } | ExpandedNode::Reveal { child, .. } => {
                Self::new(child, ctx, skin)
            }
            ExpandedNode::Adaptive {
                measure,
                base,
                steps,
                ..
            } => match measure.axis() {
                Some(_) => Self::Measured {
                    children: std::iter::once(base.as_ref())
                        .chain(steps.iter().map(|(_, node)| node))
                        .map(|node| Self::new(node, ctx, skin))
                        .collect(),
                },
                None => Self::new(branch(measure, base, steps, snapshot), ctx, skin),
            },
            ExpandedNode::Slot { size, children, .. } => Self::Slot {
                sized: size.is_some(),
                children: children
                    .iter()
                    .filter(|child| !is_hidden(*child, snapshot))
                    .map(|child| Self::new(child, ctx, skin))
                    .collect(),
            },
            ExpandedNode::Stage { children, .. } => Self::Stage {
                children: [false, true]
                    .into_iter()
                    .flat_map(|floating| {
                        children
                            .iter()
                            .filter(move |child| floats(child) == floating)
                    })
                    .filter(|child| !is_hidden(*child, snapshot))
                    .map(|child| Self::new(child, ctx, skin))
                    .collect(),
            },
            ExpandedNode::Control { path, .. } | ExpandedNode::Pressable { path, .. }
                if ctx.ui.delegates_input(*path) =>
            {
                Self::Leaf(ctx.ui.route(*path).to_owned())
            }
            ExpandedNode::Modal { .. }
            | ExpandedNode::Control { art: Some(_), .. }
            | ExpandedNode::Pressable { art: Some(_), .. } => Self::Control(None),
            ExpandedNode::Control {
                path, spec, read, ..
            } => {
                let control = HostedControl::new(
                    ctx.ui.route(*path),
                    spec,
                    read.as_ref().and_then(|binding| ctx.read(binding)),
                    read.as_ref(),
                    ctx.scope(read.as_ref()),
                    Resolving {
                        skin: skin.at(ctx.ui.resolve(*path)),
                        ctx,
                    },
                );
                if effective_size(node, skin, snapshot).is_none() {
                    Self::SelfMeasuredControl(control)
                } else {
                    Self::Control(control)
                }
            }
            ExpandedNode::Popover { open, .. } if ctx.flag(Some(open)) => Self::Control(None),
            ExpandedNode::Popover { anchor, .. } => Self::Wrapper {
                sized: effective_size(node, skin, snapshot).is_some(),
                child: Box::new(Self::new(anchor, ctx, skin)),
            },
            ExpandedNode::Pressable {
                path,
                secondary,
                double,
                button,
                child,
                ..
            } => Self::Pressable {
                transform: Transform::IDENTITY,
                sized: effective_size(node, skin, snapshot).is_some(),
                plan: HostedControlPlan::Activation {
                    path: ctx.ui.route(*path).to_owned(),
                    art: None,
                    policy: ctx.ui.press_policy(ctx.ui.route(*path)),
                    presses: Presses {
                        secondary: secondary.is_some(),
                        double: double.is_some(),
                        keys: button.is_some(),
                    },
                },
                child: Some(Box::new(Self::new(child, ctx, skin))),
            },
            ExpandedNode::Placed {
                child, path, write, ..
            } => Self::Scroll {
                viewport: None,
                grip: write.as_ref().map(|_| ctx.ui.route(*path).to_owned()),
                rail: 0.0,
                child: Box::new(Self::new(child, ctx, skin)),
            },
            ExpandedNode::Scroll { id, child, .. } => Self::Scroll {
                viewport: Some(ctx.ui.resolve(*id).to_owned()),
                grip: None,
                rail: Bar::new(skin.at(ctx.ui.resolve(*id))).rail(),
                child: Box::new(Self::new(child, ctx, skin)),
            },
        }
    }

    fn append_descriptors(&self, descriptors: &mut Vec<Descriptor>) {
        match self {
            Self::Chrome { drop, header, .. } => {
                if let Some(plan) = drop {
                    plan.append_descriptors(descriptors);
                }
                if let Some(path) = header {
                    descriptors.push(Descriptor::pressable(path.clone(), Presses::default()));
                }
            }
            Self::Control(Some(control)) | Self::SelfMeasuredControl(Some(control)) => {
                append_control_descriptors(control, descriptors);
            }
            Self::Pressable { plan, .. } => plan.append_descriptors(descriptors),
            Self::Leaf(_)
            | Self::Transformed(..)
            | Self::Mask(..)
            | Self::Group { .. }
            | Self::Measured { .. }
            | Self::Slot { .. }
            | Self::Stage { .. }
            | Self::Scroll { .. }
            | Self::Wrapper { .. }
            | Self::Control(None)
            | Self::SelfMeasuredControl(None) => {}
        }
    }

    fn append_open_picker_targets<'a>(
        &'a self,
        engine: &Engine,
        cursor: Cursor,
        targets: &mut Vec<Target<'a>>,
    ) {
        for (path, item_count, item_height) in self.pickers() {
            if !engine
                .picker_snapshot(path)
                .is_some_and(|snapshot| snapshot.open)
            {
                continue;
            }
            let Some(position) = targets
                .iter()
                .position(|target| target.path == path && target.index.is_none())
            else {
                continue;
            };
            let anchor = targets.remove(position);
            let area = anchor.hit.area();
            targets.push(anchor);
            for region in picker_hits(area, item_height, item_count) {
                let bounds = region.area();
                targets.push(Target::item(
                    path,
                    iced_interact::hit(
                        Rectangle {
                            x: bounds.x,
                            y: bounds.y,
                            width: bounds.w,
                            height: bounds.h,
                        },
                        cursor,
                    ),
                    *region.action(),
                ));
            }
        }
    }

    fn append_pickers<'a>(&'a self, pickers: &mut Vec<(&'a str, usize, f32)>) {
        self.for_each_layout(&mut |node| {
            if let Self::Control(Some(control)) | Self::SelfMeasuredControl(Some(control)) = node
                && let Some(picker) = control.picker()
            {
                pickers.push(picker);
            }
        });
    }

    pub(super) fn descriptors(&self) -> Vec<Descriptor> {
        let mut descriptors = Vec::new();
        self.for_each_layout(&mut |node| node.append_descriptors(&mut descriptors));
        descriptors
    }

    pub(super) fn drop_zone(&self) -> Option<&str> {
        match self {
            Self::Chrome {
                drop: Some(plan), ..
            } => Some(plan.path()),
            _ => None,
        }
    }

    fn for_each_layout<'a>(&'a self, visit: &mut impl FnMut(&'a Self)) {
        visit(self);
        match self {
            Self::Group { children, .. }
            | Self::Measured { children }
            | Self::Slot { children, .. }
            | Self::Stage { children, .. } => {
                for child in children {
                    child.for_each_layout(visit);
                }
            }
            Self::Scroll { child, .. } | Self::Wrapper { child, .. } => {
                child.for_each_layout(visit);
            }
            Self::Transformed(_, child)
            | Self::Mask(_, _, Some(child))
            | Self::Pressable {
                child: Some(child), ..
            } => child.for_each_layout(visit),
            Self::Chrome { .. }
            | Self::Leaf(_)
            | Self::Mask(..)
            | Self::Pressable { child: None, .. }
            | Self::Control(_)
            | Self::SelfMeasuredControl(_) => {}
        }
    }

    pub(super) fn module(spec: ModuleHost<'_>) -> Self {
        let ModuleHost {
            instance,
            chrome,
            collapsed,
            drop,
            os_hovered: _,
        } = spec;
        Self::Chrome {
            collapsed,
            drop: drop.map(|_| HostedControlPlan::crossing(instance)),
            header: (chrome == ChromeStyle::Full).then(|| header_path(instance)),
        }
    }

    pub(super) fn picker_snapshots<'a>(
        &'a self,
        engine: &Engine,
    ) -> Vec<(&'a str, PickerSnapshot)> {
        self.pickers()
            .into_iter()
            .filter_map(|(path, _, _)| {
                engine
                    .picker_snapshot(path)
                    .map(|snapshot| (path, snapshot))
            })
            .collect()
    }

    pub(super) fn pickers(&self) -> Vec<(&str, usize, f32)> {
        let mut pickers = Vec::new();
        self.append_pickers(&mut pickers);
        pickers
    }

    pub(super) fn pressable(
        path: &str,
        presses: Presses,
        policy: Option<crate::module::BoundPress>,
        transform: Transform,
    ) -> Self {
        Self::Pressable {
            transform,
            sized: false,
            plan: HostedControlPlan::Activation {
                path: path.to_owned(),
                art: None,
                policy,
                presses,
            },
            child: None,
        }
    }

    pub(super) fn reconcile<'a>(
        &'a self,
        layout: Layout<'_>,
        engine: &mut Engine,
    ) -> Vec<Target<'a>> {
        let mut targets = Vec::new();
        let mut descriptors = Vec::new();
        append_targets(
            self,
            layout,
            Cursor::Unavailable,
            Some(engine),
            &mut targets,
            &mut |node| node.append_descriptors(&mut descriptors),
            &mut |_, _| {},
        );
        engine.reconcile(descriptors);
        engine.retain_visible_input(&targets);
        self.append_open_picker_targets(engine, Cursor::Unavailable, &mut targets);
        targets
    }

    pub(super) fn targets_with_engine<'a>(
        &'a self,
        layout: Layout<'_>,
        cursor: Cursor,
        engine: Option<&Engine>,
    ) -> Vec<Target<'a>> {
        let mut targets = Vec::new();
        append_targets(
            self,
            layout,
            cursor,
            engine,
            &mut targets,
            &mut |_| {},
            &mut |_, _| {},
        );
        targets.retain(|t| t.delegated || !t.native || t.hit.over());
        if let Some(engine) = engine {
            self.append_open_picker_targets(engine, cursor, &mut targets);
        }
        targets
    }
}

pub(super) fn press_target<'a>(
    node: &'a HostedLayout,
    layout: Layout<'_>,
    cursor: Cursor,
    engine: &Engine,
    child: Option<Picked>,
    misses: &[String],
) -> Option<Picked> {
    let mut targets: Vec<Target<'a>> = Vec::new();
    let mut windows: Vec<(&'a str, Range<usize>)> = Vec::new();
    let mut activations: Vec<String> = Vec::new();
    append_targets(
        node,
        layout,
        cursor,
        Some(engine),
        &mut targets,
        &mut |node| match node {
            HostedLayout::Pressable { plan, .. } => activations.push(plan.path().to_owned()),
            HostedLayout::Control(Some(control))
            | HostedLayout::SelfMeasuredControl(Some(control)) => {
                if let Some(path) = control.activation_path() {
                    activations.push(path.to_owned());
                }
            }
            _ => {}
        },
        &mut |path, range| windows.push((path, range)),
    );

    let active = targets.iter().enumerate().rev().find(|(_, target)| {
        !misses.iter().any(|path| path == target.path)
            && engine.active_hit(std::slice::from_ref(*target)).is_some()
    });
    let Some((index, hit)) = active else {
        return child;
    };

    let mut unranked = None;
    let leaf_wins = match child.as_ref() {
        Some(leaf) if matches!(leaf.kind, PressKind::Blocked) => true,
        Some(leaf) => leaf.route.as_deref().map_or_else(
            || {
                leaf.viewport.as_deref().is_some_and(|path| {
                    windows
                        .iter()
                        .any(|(window, range)| *window == path && range.start > index)
                })
            },
            |path| match targets.iter().rposition(|target| target.path == path) {
                Some(rank) => rank >= index,
                None if matches!(node, HostedLayout::Pressable { child: None, .. })
                    || hit.native =>
                {
                    true
                }
                None => {
                    unranked = Some(path.to_owned());
                    false
                }
            },
        ),
        None => false,
    };
    if leaf_wins {
        return child;
    }
    if let Some(path) = unranked {
        return Some(Picked::control(&path, PressKind::Control));
    }

    let target = if hit.native {
        let Some(parent) = hit.parent.and_then(|path| {
            targets.iter().find(|candidate| {
                candidate.path == path && candidate.hit.over() && !candidate.native
            })
        }) else {
            return Some(Picked::control(hit.path, PressKind::Control));
        };
        parent
    } else {
        hit
    };
    let kind = if !engine.timed_press(target.path) && activations.iter().any(|p| p == target.path) {
        PressKind::Activation
    } else {
        PressKind::Control
    };
    let mut picked = Picked::control(target.path, kind);
    picked.viewport = windows
        .iter()
        .find_map(|(path, range)| range.contains(&index).then(|| (*path).to_owned()));
    Some(picked)
}

fn native(path: Option<&str>, bounds: Rectangle, cursor: Cursor) -> Option<Target<'_>> {
    let path = path.filter(|_| cursor.is_over(bounds))?;
    Some(Target::native(path, iced_interact::hit(bounds, cursor)))
}

pub(super) fn append_targets<'a>(
    node: &'a HostedLayout,
    layout: Layout<'_>,
    cursor: Cursor,
    engine: Option<&Engine>,
    targets: &mut Vec<Target<'a>>,
    visit: &mut impl FnMut(&HostedLayout),
    scroll: &mut impl FnMut(&'a str, Range<usize>),
) {
    if layout.bounds().size() == Size::ZERO {
        return;
    }
    visit(node);
    match node {
        HostedLayout::Chrome {
            drop,
            header,
            collapsed,
        } => {
            let shell = if let Some(plan) = drop {
                targets.push(Target::new(
                    plan.path(),
                    iced_interact::hit(layout.bounds(), cursor),
                ));
                let Some(shell) = first_child(layout) else {
                    return;
                };
                shell
            } else {
                layout
            };
            let Some(path) = header else {
                return;
            };
            let Some(body) = first_child(shell) else {
                return;
            };
            let Some(content) = first_child(body) else {
                return;
            };
            let header = if *collapsed {
                content
            } else {
                let Some(header) = first_child(content) else {
                    return;
                };
                header
            };
            targets.push(Target::new(
                path,
                iced_interact::hit(header.bounds(), cursor),
            ));
        }
        HostedLayout::Group {
            sized,
            surfaced,
            painted,
            framed,
            children,
        } => {
            let path = surfaced.as_deref().or_else(|| painted.then_some(""));
            targets.extend(native(path, layout.bounds(), cursor));
            let Some(layout) = group_children(layout, *sized, surfaced.is_some(), *framed) else {
                return;
            };
            for (child, layout) in children.iter().zip(layout.children()) {
                append_targets(child, layout, cursor, engine, targets, visit, scroll);
            }
        }
        HostedLayout::Slot { sized, children } => {
            let Some(layout) = slot_children(layout, *sized) else {
                return;
            };
            for (child, layout) in children.iter().zip(layout.children()) {
                append_targets(child, layout, cursor, engine, targets, visit, scroll);
            }
        }
        HostedLayout::Measured { children } | HostedLayout::Stage { children } => {
            let layers = layout.children();
            let spacer = layers.len().saturating_sub(children.len());
            for (child, layout) in children.iter().zip(layers.skip(spacer)) {
                append_targets(child, layout, cursor, engine, targets, visit, scroll);
            }
        }
        HostedLayout::Wrapper { sized, child } => {
            if let Some(layout) = sized_child(layout, *sized) {
                append_targets(child, layout, cursor, engine, targets, visit, scroll);
            }
        }
        HostedLayout::Scroll {
            viewport,
            grip,
            rail,
            child,
        } => {
            let bounds = layout.bounds();
            let shown = Rectangle {
                x: bounds.x + *rail,
                width: (bounds.width - *rail * 2.0).max(0.0),
                ..bounds
            };
            let cursor = clipped(cursor, shown);
            let Some(layout) = first_child(layout) else {
                return;
            };
            let start = targets.len();
            targets.extend(native(grip.as_deref(), layout.bounds(), cursor));
            append_targets(child, layout, cursor, engine, targets, visit, scroll);
            if let Some(path) = viewport {
                scroll(path.as_str(), start..targets.len());
            }
        }
        HostedLayout::Control(Some(control)) | HostedLayout::SelfMeasuredControl(Some(control)) => {
            let layout = match node {
                HostedLayout::Control(_) => first_child(layout),
                _ => Some(layout),
            };
            let Some(layout) = layout else { return };
            let start = targets.len();
            append_control_targets(control, layout, cursor, engine, targets);
            Target::layer(&mut targets[start..]);
        }
        HostedLayout::Pressable {
            sized,
            plan,
            child,
            transform,
        } => {
            let Some(layout) = sized_child(layout, *sized) else {
                return;
            };
            let layer = targets.len();
            targets
                .push(plan.target(iced_interact::hit(layout.bounds(), cursor).unapply(*transform)));
            Target::layer(&mut targets[layer..]);
            if let Some(child) = child {
                let start = targets.len();
                append_targets(child, layout, cursor, engine, targets, visit, scroll);
                for target in &mut targets[start..] {
                    if target.native {
                        target.parent.get_or_insert_with(|| plan.path());
                    }
                }
            }
        }
        HostedLayout::Leaf(path) => {
            let mut target = Target::native(path, iced_interact::hit(layout.bounds(), cursor));
            target.delegated = cursor.position().is_some();
            targets.push(target);
        }
        HostedLayout::Transformed(pose, child) | HostedLayout::Mask(pose, _, Some(child)) => {
            let at = iced_interact::hit(layout.bounds(), cursor)
                .unapply(*pose)
                .at();
            let local = at.map_or(Cursor::Unavailable, |p| Cursor::Available(p.into()));
            append_targets(child, layout, local, engine, targets, visit, scroll);
        }
        HostedLayout::Mask(_, _, None)
        | HostedLayout::Control(None)
        | HostedLayout::SelfMeasuredControl(None) => {}
    }
}

pub(super) fn tree_input_layouts(
    layout: Layout<'_>,
    searched: bool,
) -> (Option<Layout<'_>>, Option<Layout<'_>>) {
    let mut children = layout.children();
    let search = if searched {
        children.next().and_then(first_child)
    } else {
        None
    };
    (search, children.next().and_then(first_child))
}

pub(super) fn group_children(
    mut layout: Layout<'_>,
    sized: bool,
    surfaced: bool,
    framed: bool,
) -> Option<Layout<'_>> {
    if sized {
        layout = first_child(layout)?;
    }
    if surfaced {
        layout = first_child(layout)?;
    }
    if framed {
        layout = first_child(first_child(layout)?)?;
    }
    first_child(layout)
}

pub(super) fn slot_children(mut layout: Layout<'_>, sized: bool) -> Option<Layout<'_>> {
    if sized {
        layout = first_child(layout)?;
    }
    first_child(layout)
}

fn sized_child(layout: Layout<'_>, sized: bool) -> Option<Layout<'_>> {
    if sized {
        first_child(layout)
    } else {
        Some(layout)
    }
}

pub(super) fn first_child(layout: Layout<'_>) -> Option<Layout<'_>> {
    layout.children().next()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use iced::{Size, widget::Space};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        expand::{Binding, BindingKind, BlockSpec, ControlSpec, MeasureSpec},
        ids::{InternId, Interner, SourceUri},
        module::{PopoverAlign, PopoverAt},
        size::{Dim, Snapshot, consts::DEFAULTS},
    };

    #[kithara::test]
    fn fixed_size_spec_sets_both_element_axes() {
        let element: Element<'static, Published> = Space::new().into();
        let element = apply_size(
            Rendered::leading(element),
            Some(SizeSpec::new(Dim::Fixed(34.0), Dim::Fixed(6.0))),
        );

        assert_eq!(
            element.as_widget().size(),
            Size::new(Length::Fixed(34.0), Length::Fixed(6.0))
        );
    }

    #[kithara::test]
    fn shrink_size_spec_reaches_the_toolkit() {
        let element: Element<'static, Published> =
            Space::new().width(Length::Fill).height(Length::Fill).into();
        let element = apply_size(
            Rendered::leading(element),
            Some(SizeSpec::new(Dim::Shrink, Dim::Fill)),
        );

        assert_eq!(
            element.as_widget().size(),
            Size::new(Length::Shrink, Length::Fill)
        );
    }

    fn timed(size: Option<SizeSpec>) -> (Skin, ExpandedNode) {
        let origin = SourceUri("tree-test.ron".to_owned());
        let skin = Skin::resolve(
            builtin::skin_doc().clone(),
            builtin::text_doc(),
            &origin,
            &builtin::resolver(),
        )
        .unwrap();
        let mut interner = Interner::new(1024);
        let id = interner.intern("cell", &origin).unwrap();
        let node = ExpandedNode::Control {
            art: None,
            path: id,
            id,
            spec: ControlSpec::Time,
            size,
            read: None,
            write: None,
        };
        (skin, node)
    }

    #[kithara::test]
    fn a_declared_box_reaches_both_axes_unchanged() {
        let declared = SizeSpec::new(Dim::Fixed(40.0), Dim::Shrink);
        let (skin, node) = timed(Some(declared));

        assert_eq!(effective_size(&node, &skin, DEFAULTS), Some(declared));
    }

    #[kithara::test]
    fn a_control_declaring_no_box_takes_the_one_its_skin_names() {
        let (skin, node) = timed(None);

        assert_eq!(
            effective_size(&node, &skin, DEFAULTS),
            Some(skin.document().deck.time_size)
        );
    }

    fn control(
        interner: &mut Interner,
        origin: &SourceUri,
        name: &str,
        size: SizeSpec,
    ) -> ExpandedNode {
        let id = interner.intern(name, origin).unwrap();
        ExpandedNode::Control {
            art: None,
            path: id,
            id,
            spec: ControlSpec::Time,
            size: Some(size),
            read: None,
            write: None,
        }
    }

    #[kithara::test]
    fn a_wrapper_over_an_adaptive_node_measures_the_selected_branch() {
        let origin = SourceUri("tree-test.ron".to_owned());
        let skin = Skin::resolve(
            builtin::skin_doc().clone(),
            builtin::text_doc(),
            &origin,
            &builtin::resolver(),
        )
        .unwrap();
        let mut interner = Interner::new(1024);
        let narrow = SizeSpec::new(Dim::Fixed(34.0), Dim::Fixed(45.0));
        let wide = SizeSpec::new(Dim::Fixed(68.0), Dim::Fixed(45.0));
        let pressable = ExpandedNode::Pressable {
            art: None,
            path: interner.intern("bank", &origin).unwrap(),
            press: model(interner.intern("deck.eq.menu", &origin).unwrap()),
            secondary: None,
            double: None,
            button: None,
            hint: None,
            hover_background: None,
            child: Box::new(ExpandedNode::Adaptive {
                measure: MeasureSpec::Read(model(
                    interner.intern("deck.eq.bands", &origin).unwrap(),
                )),
                size: None,
                base: Box::new(control(&mut interner, &origin, "three", narrow)),
                steps: vec![(4.0, control(&mut interner, &origin, "four", wide))],
            }),
        };

        assert_eq!(
            effective_size(&pressable, &skin, &Measured(Some(4.0))),
            Some(wide),
            "a press target takes the size of the branch that is drawn"
        );
        assert_eq!(
            effective_size(&pressable, &skin, &Measured(None)),
            Some(narrow),
            "nothing read leaves the base branch"
        );
    }

    struct Measured(Option<f32>);

    impl Snapshot for Measured {
        fn hidden(&self, _: &BlockSpec) -> bool {
            false
        }

        fn measure(&self, _: &Binding) -> Option<f32> {
            self.0
        }
    }

    fn model(id: InternId) -> Binding {
        Binding {
            kind: BindingKind::Model,
            id,
            key: id,
            with: BTreeMap::new(),
        }
    }

    #[kithara::test]
    fn a_popover_measures_its_anchor_and_a_pressable_its_child() {
        let origin = SourceUri("tree-test.ron".to_owned());
        let skin = Skin::resolve(
            builtin::skin_doc().clone(),
            builtin::text_doc(),
            &origin,
            &builtin::resolver(),
        )
        .unwrap();
        let mut interner = Interner::new(1024);
        let anchor = SizeSpec::new(Dim::Fixed(36.0), Dim::Fixed(36.0));
        let content = SizeSpec::new(Dim::Fixed(298.0), Dim::Fixed(400.0));
        let popover = ExpandedNode::Popover {
            path: interner.intern("menu", &origin).unwrap(),
            open: model(interner.intern("ui.menu.open", &origin).unwrap()),
            at: PopoverAt::Anchor,
            align: PopoverAlign::Start,
            anchor: Box::new(control(&mut interner, &origin, "burger", anchor)),
            content: Box::new(control(&mut interner, &origin, "pop", content)),
        };
        let pressable = ExpandedNode::Pressable {
            art: None,
            path: interner.intern("row", &origin).unwrap(),
            press: model(interner.intern("ui.menu.toggle", &origin).unwrap()),
            secondary: None,
            double: None,
            button: None,
            hint: None,
            hover_background: None,
            child: Box::new(control(&mut interner, &origin, "cell", content)),
        };

        assert_eq!(
            effective_size(&popover, &skin, DEFAULTS),
            Some(anchor),
            "the content is laid out in the overlay and never in flow"
        );
        assert_eq!(effective_size(&pressable, &skin, DEFAULTS), Some(content));
    }

    #[kithara::test]
    fn a_window_corner_takes_the_skin_radius() {
        let skin = builtin::skin();

        let radius = corner_radius(
            FrameCorners {
                top_left: true,
                ..FrameCorners::EMPTY
            },
            skin,
        );

        assert_eq!(radius.top_left, skin.chrome.frame.radius);
    }

    #[kithara::test]
    fn a_corner_the_layout_leaves_out_stays_square() {
        let radius = corner_radius(
            FrameCorners {
                top_left: true,
                ..FrameCorners::EMPTY
            },
            builtin::skin(),
        );

        assert_eq!(radius.top_right, 0.0);
    }

    #[kithara::test]
    fn range_preserves_widget_fill_portion() {
        let element: Element<'static, Published> = Space::new()
            .width(Length::FillPortion(2))
            .height(Length::Fill)
            .into();
        let element = apply_size(
            Rendered::leading(element),
            Some(SizeSpec::new(
                Dim::Range {
                    min: 20.0,
                    max: None,
                },
                Dim::Fill,
            )),
        );

        assert_eq!(
            element.as_widget().size(),
            Size::new(Length::FillPortion(2), Length::Fill)
        );
    }
}
