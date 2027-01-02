#[path = "../drag/pick.rs"]
mod pick;

use std::ops::Range;

use iced::{
    Background, Border, Color, Element, Length, Padding, Rectangle, Size,
    advanced::{layout::Layout, mouse::Cursor},
    alignment::{Horizontal, Vertical},
    widget,
    widget::{Container, Space, container, container::Style as ContainerStyle, tooltip::Position},
};

pub(crate) use self::pick::{Capture, Pick, Picked, PressKind, Probe};
use super::{
    control::{HostedControl, append_control_descriptors, append_control_targets},
    host::ModuleHost,
};
use crate::{
    consts,
    draw::{Rect, Transform},
    engine::{Descriptor, Engine, PickerSnapshot, Presses, Target},
    expand::{ExpandedNode, header_path},
    hosts::{
        hosted::{HostedControlPlan, Resolving},
        picker::{Menu, raise_menu},
        scroll::Bar,
        solve,
    },
    iced::{
        controls::scroll_layout::pointer_regions,
        immediate::{corner_radius, frame_overlay},
        skin as iced_skin,
    },
    interact::{Input, iced as iced_interact},
    layout::{FrameCorners, FrameSides},
    module::{ChromeStyle, HitRegion},
    render::{Published, Skin, document::Ctx, presentation::Recording},
    size::{SizeSpec, Snapshot, branch, floats, is_hidden},
    skin::ColorRole,
};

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
        .background(iced_skin::color(skin, skin.pop.background))
        .border(iced_skin::border(skin, skin.pop.frame));
    let text = skin.nav.text;
    let label = widget::text(hint.to_owned()).size(text.size);
    container(label.color(iced_skin::color(skin, text.color)))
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
        ..iced_skin::color(skin, role)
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
        Some(sides) => frame_overlay(element, sides, size, iced_skin::color(skin, role), width),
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
    Mask(Transform, Option<Box<HitRegion>>, Option<Box<Self>>),
    Layer(Recording, Box<Self>),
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
        children: Vec<Self>,
    },
    Control(Option<HostedControl>),
    SelfMeasuredControl(Option<HostedControl>),
    Pressable {
        sized: bool,
        plan: HostedControlPlan<()>,
        child: Option<Box<Self>>,
    },
}

impl HostedLayout {
    pub(super) fn content(&self) -> &Self {
        match self {
            Self::Layer(_, child) | Self::Transformed(_, child) => child,
            _ => self,
        }
    }

    pub(super) fn new(node: &ExpandedNode, ctx: Ctx<'_, '_>, skin: &Skin) -> Self {
        let recording = |path| ctx.presentation?.recording(ctx.ui.resolve(path));
        let child = match node {
            ExpandedNode::Control { path, .. } | ExpandedNode::Pressable { path, .. }
                if ctx.ui.delegates_input(*path) =>
            {
                Self::Leaf(ctx.ui.route(*path).to_owned())
            }
            ExpandedNode::Object {
                path,
                hit_region,
                decorative,
                ..
            } => {
                if recording(*path).is_some() {
                    return Self::unposed(node, ctx, skin);
                }
                if *decorative || hit_region.is_some() {
                    return Self::Leaf(ctx.ui.route(*path).to_owned());
                }
                let child = Self::unposed(node, ctx, skin);
                if let Self::Control(Some(c)) | Self::SelfMeasuredControl(Some(c)) = &child
                    && c.activation_path().is_some()
                {
                    return child;
                }
                let pose = crate::render::document::object_pose(node, ctx);
                Self::Transformed(pose.matrix(), Box::new(child))
            }
            _ => Self::unposed(node, ctx, skin),
        };
        if let ExpandedNode::Control { path, .. } | ExpandedNode::Pressable { path, .. } = node
            && let Some(member) = recording(*path)
        {
            return Self::Layer(member, Box::new(child));
        }
        child
    }

    fn unposed(node: &ExpandedNode, ctx: Ctx<'_, '_>, skin: &Skin) -> Self {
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
            ExpandedNode::Object { child, .. }
            | ExpandedNode::Optional { child, .. }
            | ExpandedNode::Reveal { child, .. } => Self::new(child, ctx, skin),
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
            ExpandedNode::Stage { id, children, .. } => {
                let mut layers: Vec<_> = [false, true]
                    .into_iter()
                    .flat_map(|floating| {
                        children
                            .iter()
                            .filter(move |child| floats(child) == floating)
                    })
                    .filter(|child| !is_hidden(*child, snapshot))
                    .map(|child| Self::new(child, ctx, skin))
                    .collect();
                if let Some(p) = ctx.presentation.and_then(|p| p.stage(ctx.ui.resolve(*id))) {
                    layers.insert(p.slot(layers.len()), Self::Control(None));
                }
                Self::Stage { children: layers }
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
                children: vec![Self::new(child, ctx, skin)],
            },
            ExpandedNode::Scroll {
                id, child, pinned, ..
            } => Self::Scroll {
                viewport: Some(ctx.ui.resolve(*id).to_owned()),
                grip: None,
                rail: Bar::new(skin.at(ctx.ui.resolve(*id))).rail(),
                children: if *pinned && let ExpandedNode::Column { children, .. } = child.as_ref() {
                    children
                        .iter()
                        .map(|part| Self::new(part, ctx, skin))
                        .collect()
                } else {
                    vec![Self::new(child, ctx, skin)]
                },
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
            _ => {}
        }
    }

    fn append_menus<'a>(&'a self, menus: &mut Vec<Menu<'a>>) {
        self.for_each_layout(&mut |node| {
            if let Self::Control(Some(control)) | Self::SelfMeasuredControl(Some(control)) = node {
                menus.extend(control.menu());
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
            Self::Chrome { drop, .. } => drop.as_ref().map(HostedControlPlan::path),
            _ => None,
        }
    }

    fn for_each_layout<'a>(&'a self, visit: &mut impl FnMut(&'a Self)) {
        visit(self);
        match self {
            Self::Group { children, .. }
            | Self::Scroll { children, .. }
            | Self::Measured { children }
            | Self::Slot { children, .. }
            | Self::Stage { children, .. } => {
                for child in children {
                    child.for_each_layout(visit);
                }
            }
            Self::Layer(_, child) | Self::Wrapper { child, .. } => {
                child.for_each_layout(visit);
            }
            Self::Transformed(_, child)
            | Self::Mask(_, _, Some(child))
            | Self::Pressable {
                child: Some(child), ..
            } => child.for_each_layout(visit),
            _ => {}
        }
    }

    pub(super) fn menus(&self) -> Vec<Menu<'_>> {
        let mut menus = Vec::new();
        self.append_menus(&mut menus);
        menus
    }

    pub(super) fn module(spec: ModuleHost<'_>) -> Self {
        let instance = spec.instance;
        Self::Chrome {
            collapsed: spec.collapsed,
            drop: spec.drop.map(|_| HostedControlPlan::crossing(instance)),
            header: (spec.chrome == ChromeStyle::Full).then(|| header_path(instance)),
        }
    }

    pub(super) fn picker_snapshots<'a>(
        &'a self,
        engine: &Engine,
    ) -> Vec<(&'a str, PickerSnapshot)> {
        self.menus()
            .into_iter()
            .filter_map(|menu| {
                engine
                    .picker_snapshot(menu.path)
                    .map(|snapshot| (menu.path, snapshot))
            })
            .collect()
    }

    pub(super) fn pressable(plan: HostedControlPlan<()>) -> Self {
        Self::Pressable {
            sized: false,
            plan,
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
        targets
    }

    pub(super) fn targets_for_input(
        &self,
        engine: &Engine,
        input: Option<Input<'_>>,
        (layout, cursor, room): (Layout<'_>, Cursor, Rect),
    ) -> Vec<Target<'_>> {
        match input {
            None => Vec::new(),
            Some(Input::Wheel(_)) => self.targets_with_engine(layout, cursor, Some(engine)),
            Some(_) => self.targets_in(room, layout, cursor, engine),
        }
    }

    /// Hit-test open menus in the same viewport as their overlays.
    pub(super) fn targets_in<'a>(
        &'a self,
        room: Rect,
        layout: Layout<'_>,
        cursor: Cursor,
        engine: &Engine,
    ) -> Vec<Target<'a>> {
        let mut targets = self.targets_with_engine(layout, cursor, Some(engine));
        let open = self.menus().into_iter().filter(|menu| {
            engine
                .picker_snapshot(menu.path)
                .is_some_and(|snapshot| snapshot.open)
        });
        let point = cursor.position().map(Into::into);
        for menu in open {
            raise_menu(&mut targets, menu, point, Some(room));
        }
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
                None if matches!(node.content(), HostedLayout::Pressable { child: None, .. })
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
    let hit = |area: Layout<'_>| iced_interact::hit(area.bounds(), cursor);
    match node {
        HostedLayout::Layer(member, child) => {
            let start = targets.len();
            let cursor = member.cursor(cursor);
            append_targets(child, layout, cursor, engine, targets, visit, scroll);
            if member.blocked() || targets[start..].iter().all(|t| t.native && !t.delegated) {
                targets.truncate(start);
            }
        }
        HostedLayout::Chrome {
            drop,
            header,
            collapsed,
        } => {
            if let Some(plan) = drop {
                targets.push(Target::new(plan.path(), hit(layout)));
            }
            let Some(path) = header else {
                return;
            };
            let Some(header) = sized_child(layout, drop.is_some())
                .and_then(first_child)
                .and_then(first_child)
                .and_then(|content| sized_child(content, !*collapsed))
            else {
                return;
            };
            targets.push(Target::new(path, hit(header)));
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
            children,
        } => {
            let start = targets.len();
            let regions = pointer_regions(layout, cursor, *rail);
            for (child, (layout, pointer)) in children.iter().zip(regions) {
                targets.extend(native(grip.as_deref(), layout.bounds(), pointer));
                append_targets(child, layout, pointer, engine, targets, visit, scroll);
            }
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
        HostedLayout::Pressable { sized, plan, child } => {
            let Some(layout) = sized_child(layout, *sized) else {
                return;
            };
            let layer = targets.len();
            targets.push(plan.target(hit(layout)));
            Target::layer(&mut targets[layer..]);
            if let Some(child) = child {
                let start = targets.len();
                append_targets(child, layout, cursor, engine, targets, visit, scroll);
                for target in targets[start..].iter_mut().filter(|target| target.native) {
                    target.parent.get_or_insert_with(|| plan.path());
                }
            }
        }
        HostedLayout::Leaf(path) => {
            let mut target = Target::native(path, hit(layout));
            target.delegated = cursor.position().is_some();
            targets.push(target);
        }
        HostedLayout::Transformed(pose, child) | HostedLayout::Mask(pose, _, Some(child)) => {
            let at = hit(layout).unapply(*pose).at();
            let local = at.map_or(Cursor::Unavailable, |p| Cursor::Available(p.into()));
            append_targets(child, layout, local, engine, targets, visit, scroll);
        }
        _ => {}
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
    layout = sized_child(layout, sized)?;
    layout = sized_child(layout, surfaced)?;
    if framed {
        layout = first_child(first_child(layout)?)?;
    }
    first_child(layout)
}

pub(super) fn slot_children(layout: Layout<'_>, sized: bool) -> Option<Layout<'_>> {
    first_child(sized_child(layout, sized)?)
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
#[path = "tests/geometry.rs"]
mod tests;
