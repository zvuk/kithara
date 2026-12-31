use num_traits::cast::AsPrimitive;

use super::{
    About, Band, Ctx, Group, GroupMount, Host, Lit, Measured, Modal, Module, PlacedMount, Popover,
    Presses, Snap, SplitMount, StageMount,
};
use crate::{
    compile::{Address, CompiledNode, CompiledUi, SplitCell},
    draw::{Pt, Transform},
    expand::{Binding, ColorSpec, ExpandedNode, MagnetSpec, MeasureSpec, SurfaceSpec},
    ids::InternId,
    layout::{Axis, FrameCorners, FrameSides, GeometryError},
    module::{ChromeStyle, MeasureAxis, Motion, PopoverAlign, PopoverAt, Pose, TextAlign},
    render::{InputOwner, ReadValue},
    size::{
        BlockNode, Dim, SizeSpec, Snapshot, branch as adaptive_branch,
        compiled_node_size_with_hidden, effective_size, floats, is_hidden,
        visible_compiled_children,
    },
    skin::{ColorRole, SkinDoc},
};

mod consts {
    pub(super) const HOSTED_MODULES: [&str; 27] = [
        "app-bar",
        "app-deck",
        "app-library",
        "app-menu",
        "app-menu-module-cell",
        "app-menu-window-row",
        "app-select-row",
        "app-strip",
        "app-strip-eq-3-band",
        "app-strip-eq-4-band",
        "app-mixer",
        "app-mixer-single",
        "app-overview",
        "app-overview-single",
        "deck-overview-row",
        "gallery-knobs",
        "gallery-meters",
        "gallery-toggles",
        "gallery-chips",
        "gallery-buttons-tab",
        "gallery-cells-tab",
        "gallery-faders-tab",
        "gallery-library2-tab",
        "gallery-table-tab",
        "gallery-tree-tab",
        "gallery-module-tabs",
        "gallery-nav",
    ];
}

/// Produces a complete host output from a compiled document.
///
/// The traversal, conditional visibility, retained-owner selection, and root
/// composition are toolkit-neutral. `host` mounts each already-traversed node
/// into its local layout, paint, and interaction vocabulary.
#[must_use]
pub fn render<H>(node: &CompiledNode, ctx: Ctx<'_, '_>, mut host: H) -> H::Output
where
    H: Host,
{
    let content = compiled(node, ctx, &mut host);
    host.window(content, ctx.ui.resize_edges)
}

fn compiled<H>(node: &CompiledNode, ctx: Ctx<'_, '_>, host: &mut H) -> H::Output
where
    H: Host,
{
    let snapshot: &dyn Snapshot = &ctx;
    match node {
        CompiledNode::Optional { child, .. } => compiled(child, ctx, host),
        CompiledNode::Adaptive {
            axis,
            size,
            base,
            steps,
        } => mount_measured_branches(host, *axis, *size, &**base, steps, |_, child, host| {
            compiled(child, ctx, host)
        }),
        CompiledNode::Split {
            axis,
            measure,
            children,
            ..
        } => {
            let mut mounted: Vec<SplitMount<H::Output>> = Vec::with_capacity(children.len());
            for cell in split_cells::<H>(children, snapshot) {
                let size = compiled_node_size_with_hidden(&cell.node, ctx.skin, snapshot);
                let output = compiled(&cell.node, ctx, host);
                mounted.push(SplitMount {
                    size,
                    output,
                    band: Band::new(cell.from, cell.until),
                    block: block_of(&cell.node),
                    weight: cell.weight,
                });
            }
            host.split(*axis, *measure, mounted)
        }
        CompiledNode::Module {
            instance,
            module,
            title,
            chip,
            assign,
            chrome,
            frame,
            corners,
            round,
            footer,
            drop,
            collapsed,
            root,
            ..
        } => {
            let collapsed = *chrome == ChromeStyle::Full
                && matches!(
                    ctx.get(ctx.ui.resolve(*collapsed)),
                    Some(ReadValue::Bool(true))
                );
            let footer = footer
                .as_ref()
                .and_then(|binding| ctx.read(binding))
                .and_then(|value| match value {
                    ReadValue::Text(text) => Some(text.to_owned()),
                    _ => None,
                });
            let content_hosted = consts::HOSTED_MODULES.contains(&ctx.ui.resolve(*module));
            let chrome_hosted = *chrome == ChromeStyle::Full || *drop;
            let content = (!collapsed).then(|| {
                let child = expanded(
                    root,
                    &Address::Root,
                    Branch {
                        decorative: false,
                        owner: *instance,
                        input_owner: if content_hosted {
                            InputOwner::Engine
                        } else {
                            InputOwner::Leaf
                        },
                        round: if *chrome == ChromeStyle::Plain {
                            *round
                        } else {
                            FrameCorners::EMPTY
                        },
                        transform: Transform::IDENTITY,
                    },
                    ctx,
                    host,
                );
                hosted_content(host, root, child, content_hosted)
            });
            host.module(
                Module {
                    assign,
                    footer,
                    collapsed,
                    chrome_hosted,
                    instance: *instance,
                    module: *module,
                    title: *title,
                    chip: *chip,
                    chrome: *chrome,
                    frame: *frame,
                    corners: *corners,
                    round: *round,
                    drop: *drop,
                },
                content,
            )
        }
    }
}

#[derive(Clone, Copy)]
struct Branch {
    decorative: bool,
    round: FrameCorners,
    input_owner: InputOwner,
    owner: InternId,
    transform: Transform,
}

#[derive(Clone, Copy)]
struct PopoverNode<'a> {
    open: &'a Binding,
    anchor: &'a ExpandedNode,
    content: &'a ExpandedNode,
    path: InternId,
    size: Option<SizeSpec>,
    align: PopoverAlign,
    at: PopoverAt,
}

#[derive(Clone, Copy, Default)]
struct FlowNode<'a> {
    active: Option<&'a Binding>,
    active_background: Option<&'a ColorSpec>,
    active_frame_color: Option<ColorRole>,
    background: Option<ColorRole>,
    background_alpha: Option<f32>,
    frame: Option<FrameSides>,
    frame_color: Option<ColorRole>,
    gap: Option<f32>,
    measure: Option<MeasureAxis>,
    pad: Option<f32>,
    pad_x: Option<f32>,
    pad_y: Option<f32>,
    size: Option<SizeSpec>,
    surface: Option<&'a SurfaceSpec>,
    align: TextAlign,
}

fn flow_group<'a>(
    axis: Axis,
    node: FlowNode<'a>,
    round: FrameCorners,
    ctx: Ctx<'_, '_>,
) -> Group<'a> {
    let padding = node.pad.unwrap_or(ctx.skin.layout.grid_pad);
    let frame_color = node.frame_color.unwrap_or(ctx.skin.divider.color);
    let lit = node.active.map(|flag| Lit {
        flag,
        background: ctx.color_role(node.active_background).or(node.background),
        background_source: node.active_background,
        frame_color: node.active_frame_color.unwrap_or(frame_color),
    });
    Group {
        axis,
        frame_color,
        round,
        background: node.background,
        background_alpha: node.background_alpha,
        frame: node.frame,
        lit,
        measure: node.measure,
        size: node.size,
        surface: node.surface,
        alignment: node.align,
        frame_width: ctx.skin.divider.width,
        gap: node.gap.unwrap_or(ctx.skin.layout.grid_gap),
        padding_x: node.pad_x.unwrap_or(padding),
        padding_y: node.pad_y.unwrap_or(padding),
    }
}

fn hosted_content<H>(host: &mut H, node: &ExpandedNode, child: H::Output, hosted: bool) -> H::Output
where
    H: Host,
{
    if hosted {
        host.hosted(node, child)
    } else {
        child
    }
}

fn expanded<H>(
    node: &ExpandedNode,
    address: &Address<'_>,
    branch: Branch,
    ctx: Ctx<'_, '_>,
    host: &mut H,
) -> H::Output
where
    H: Host,
{
    let layered = match node {
        ExpandedNode::Stage { .. } => true,
        ExpandedNode::Row { surface, .. } | ExpandedNode::Column { surface, .. } => {
            surface.is_some()
        }
        _ => false,
    };
    if branch.input_owner == InputOwner::Leaf
        && (layered || hosts_engine(ctx.ui, branch.owner, address))
    {
        let child = expanded(
            node,
            address,
            Branch {
                input_owner: InputOwner::Engine,
                ..branch
            },
            ctx,
            host,
        );
        return hosted_content(host, node, child, true);
    }
    mounted(node, address, branch, ctx, host)
}

struct Adaptive<'a> {
    base: &'a ExpandedNode,
    node: &'a ExpandedNode,
    measure: &'a MeasureSpec,
    steps: &'a [(f32, ExpandedNode)],
}

/// How an adaptive block becomes host output.
///
/// An axis names a room only the layout pass knows, so every branch is mounted
/// and the host chooses. A measured reading is answered here.
fn mount_adaptive<H>(
    adaptive: &Adaptive<'_>,
    address: &Address<'_>,
    branch: Branch,
    ctx: Ctx<'_, '_>,
    host: &mut H,
) -> H::Output
where
    H: Host,
{
    let &Adaptive {
        node,
        measure,
        base,
        steps,
    } = adaptive;
    let snapshot: &dyn Snapshot = &ctx;
    match measure.axis() {
        Some(axis) => {
            let size = effective_size(node, ctx.skin, snapshot).unwrap_or(SizeSpec::FILL);
            mount_measured_branches(host, axis, size, base, steps, |index, child, host| {
                expanded(child, &address.child(index), branch, ctx, host)
            })
        }
        None => expanded(
            adaptive_branch(measure, base, steps, snapshot),
            &address.child(0),
            branch,
            ctx,
            host,
        ),
    }
}

fn mount_flow<H>(
    node: &ExpandedNode,
    address: &Address<'_>,
    branch: Branch,
    ctx: Ctx<'_, '_>,
    host: &mut H,
) -> H::Output
where
    H: Host,
{
    let (group, children) = flow(node, branch.round, ctx);
    let children = expanded_group_children(children, group.axis, address, branch, &ctx, ctx, host);
    host.group(group, children)
}

pub(super) fn flow<'a>(
    node: &'a ExpandedNode,
    round: FrameCorners,
    ctx: Ctx<'_, '_>,
) -> (Group<'a>, &'a [ExpandedNode]) {
    let snapshot: &dyn Snapshot = &ctx;
    let (axis, active, active_background, active_frame_color) = match node {
        ExpandedNode::Row {
            active,
            active_background,
            active_frame_color,
            ..
        } => (
            Axis::Horizontal,
            active.as_ref(),
            active_background.as_ref(),
            *active_frame_color,
        ),
        ExpandedNode::Column { .. } => (Axis::Vertical, None, None, None),
        ExpandedNode::Slot { children, .. } => {
            let slot = FlowNode {
                pad: Some(0.0),
                ..FlowNode::default()
            };
            return (flow_group(Axis::Vertical, slot, round, ctx), children);
        }
        _ => unreachable!("only rows, columns and slots use flow"),
    };
    let (ExpandedNode::Row {
        measure,
        children,
        gap,
        align,
        pad,
        pad_x,
        pad_y,
        frame,
        background,
        background_alpha,
        frame_color,
        surface,
        ..
    }
    | ExpandedNode::Column {
        measure,
        children,
        gap,
        align,
        pad,
        pad_x,
        pad_y,
        frame,
        background,
        background_alpha,
        frame_color,
        surface,
        ..
    }) = node
    else {
        unreachable!("mount_flow is called only for a row or column");
    };
    let group = flow_group(
        axis,
        FlowNode {
            active,
            active_background,
            active_frame_color,
            background: *background,
            background_alpha: *background_alpha,
            frame: *frame,
            frame_color: *frame_color,
            gap: *gap,
            measure: *measure,
            pad: *pad,
            pad_x: *pad_x,
            pad_y: *pad_y,
            size: effective_size(node, ctx.skin, snapshot),
            surface: surface.as_ref(),
            align: *align,
        },
        round,
        ctx,
    );
    (group, children)
}

fn mount_illustrated<H: Host>(
    node: &ExpandedNode,
    transform: Transform,
    ctx: Ctx<'_, '_>,
    host: &mut H,
) -> Option<H::Output> {
    let (path, occurrence, spec, about) = match node {
        ExpandedNode::Control {
            path,
            art: Some(occurrence),
            spec,
            ..
        } => (
            *path,
            *occurrence,
            Some(spec),
            About {
                hint: spec.hint(),
                ..About::default()
            },
        ),
        ExpandedNode::Pressable {
            path,
            art: Some(occurrence),
            button,
            hint,
            ..
        } => (
            *path,
            *occurrence,
            None,
            About {
                button: button.as_ref(),
                hint: hint.clone(),
            },
        ),
        _ => return None,
    };
    let frame = ctx.art_at(ctx.ui.resolve(path), occurrence)?;
    let output = host.illustrated(
        path,
        frame,
        spec,
        effective_size(node, ctx.skin, &ctx),
        transform,
    )?;
    Some(host.described(output, about))
}

fn mounted<H>(
    node: &ExpandedNode,
    address: &Address<'_>,
    branch: Branch,
    ctx: Ctx<'_, '_>,
    host: &mut H,
) -> H::Output
where
    H: Host,
{
    let snapshot: &dyn Snapshot = &ctx;
    if let Some(output) = mount_illustrated(node, branch.transform, ctx, host) {
        return output;
    }
    match node {
        ExpandedNode::Optional { child, .. }
        | ExpandedNode::Placed { child, .. }
        | ExpandedNode::Reveal { child, .. } => {
            expanded(child, &address.child(0), branch, ctx, host)
        }
        ExpandedNode::Adaptive {
            measure,
            base,
            steps,
            ..
        } => mount_adaptive(
            &Adaptive {
                base,
                node,
                measure,
                steps,
            },
            address,
            branch,
            ctx,
            host,
        ),
        ExpandedNode::Row { .. } | ExpandedNode::Column { .. } => {
            mount_flow(node, address, branch, ctx, host)
        }
        ExpandedNode::Popover {
            path,
            open,
            at,
            align,
            anchor,
            content,
        } => mount_popover(
            PopoverNode {
                open,
                anchor,
                content,
                path: *path,
                at: *at,
                align: *align,
                size: effective_size(node, ctx.skin, snapshot),
            },
            address,
            branch,
            ctx,
            host,
        ),
        ExpandedNode::Modal {
            path,
            open,
            content,
        } => {
            let content_address = address.child(0);
            host.modal(
                Modal {
                    path: *path,
                    open: ctx.flag(Some(open)),
                    flag: open,
                },
                &mut |host| expand_overlay(host, content, &content_address, (branch, ctx)),
            )
        }
        ExpandedNode::Pressable { .. } => mount_pressable(node, address, branch, ctx, host),
        ExpandedNode::Scroll { id, child, .. } => {
            let child = expanded(child, &address.child(0), branch, ctx, host);
            host.scroll(*id, child, effective_size(node, ctx.skin, snapshot))
        }
        ExpandedNode::Slot { children, .. } => {
            let mounted = expanded_group_children(
                children,
                Axis::Vertical,
                address,
                branch,
                snapshot,
                ctx,
                host,
            );
            host.slot(mounted, effective_size(node, ctx.skin, snapshot))
        }
        ExpandedNode::Stage { id, children, .. } => {
            let scene = Scene::of(children, ctx);
            let mut mounted: Vec<_> = children
                .iter()
                .enumerate()
                .filter(|(_, child)| H::MOUNTS_HIDDEN || !is_hidden(*child, snapshot))
                .map(|(index, child)| StageMount {
                    block: block_of(child),
                    floats: floats(child),
                    output: mount_staged(child, &address.child(index), branch, &scene, ctx, host),
                })
                .collect();
            if let Some((slot, output)) = host.composite(*id, mounted.len()) {
                mounted.insert(
                    slot,
                    StageMount {
                        output,
                        block: None,
                        floats: false,
                    },
                );
            }
            host.stage(mounted, effective_size(node, ctx.skin, snapshot))
        }
        ExpandedNode::Object { .. } => mount_object(node, address, branch, ctx, host),
        ExpandedNode::Control {
            path, spec, read, ..
        } => {
            let output = host.control(
                *path,
                spec,
                read.as_ref(),
                if spec.owns_gesture() {
                    InputOwner::Leaf
                } else {
                    branch.input_owner
                },
                effective_size(node, ctx.skin, snapshot),
                branch.transform,
            );
            host.described(
                output,
                About {
                    hint: spec.hint(),
                    ..About::default()
                },
            )
        }
    }
}

fn mount_pressable<H>(
    node: &ExpandedNode,
    address: &Address<'_>,
    branch: Branch,
    ctx: Ctx<'_, '_>,
    host: &mut H,
) -> H::Output
where
    H: Host,
{
    let ExpandedNode::Pressable {
        path,
        secondary,
        double,
        button,
        hint,
        child,
        ..
    } = node
    else {
        unreachable!("mount_pressable is called only for a pressable");
    };
    let child = expanded(child, &address.child(0), branch, ctx, host);
    let presses = Presses {
        secondary: secondary.is_some(),
        double: double.is_some(),
        keys: button.is_some(),
    };
    let output = host.pressable(
        *path,
        presses,
        branch.input_owner,
        child,
        effective_size(node, ctx.skin, &ctx),
    );
    host.described(
        output,
        About {
            button: button.as_ref(),
            hint: hint.clone(),
        },
    )
}

fn mount_popover<H>(
    node: PopoverNode<'_>,
    address: &Address<'_>,
    branch: Branch,
    ctx: Ctx<'_, '_>,
    host: &mut H,
) -> H::Output
where
    H: Host,
{
    let anchor = expanded(node.anchor, &address.child(0), branch, ctx, host);
    let content = address.child(1);
    host.popover(
        Popover {
            path: node.path,
            at: node.at,
            align: node.align,
            open: ctx.flag(Some(node.open)),
            flag: node.open,
            size: node.size,
        },
        anchor,
        &mut |host| expand_overlay(host, node.content, &content, (branch, ctx)),
    )
}

fn expanded_group_children<H>(
    children: &[ExpandedNode],
    axis: Axis,
    address: &Address<'_>,
    branch: Branch,
    snapshot: &dyn Snapshot,
    ctx: Ctx<'_, '_>,
    host: &mut H,
) -> Vec<GroupMount<H::Output>>
where
    H: Host,
{
    children
        .iter()
        .enumerate()
        .filter(|(_, child)| H::MOUNTS_HIDDEN || !is_hidden(*child, snapshot))
        .map(|(index, child)| {
            let (minimum, maximum) = main_bounds(child, axis, ctx.skin, snapshot);
            GroupMount {
                band: band_of(child),
                block: block_of(child),
                minimum,
                maximum,
                floats: floats(child),
                output: expanded(
                    child,
                    &address.child(index),
                    Branch {
                        round: FrameCorners::EMPTY,
                        ..branch
                    },
                    ctx,
                    host,
                ),
            }
        })
        .collect()
}

fn split_cells<'a, H>(
    children: &'a [SplitCell],
    snapshot: &'a dyn Snapshot,
) -> Box<dyn Iterator<Item = &'a SplitCell> + 'a>
where
    H: Host,
{
    if H::MOUNTS_HIDDEN {
        Box::new(children.iter())
    } else {
        Box::new(visible_compiled_children(children, snapshot))
    }
}

fn block_of<N: BlockNode>(node: &N) -> Option<Binding> {
    node.block().map(|block| block.hidden.clone())
}

pub(super) fn band_of(node: &ExpandedNode) -> Band {
    match node {
        ExpandedNode::Reveal { from, until, .. } => Band::new(*from, *until),
        _ => Band::ALWAYS,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Track<'doc> {
    pub(crate) motion: Option<&'doc Motion<Binding>>,
    pub(crate) phase: Option<&'doc Binding>,
    pub(crate) to: Option<&'doc Pose>,
    pub(crate) from: Pose,
}

impl Track<'_> {
    pub(crate) fn resolve(self, ctx: Ctx<'_, '_>) -> Pose {
        let along = match (self.phase, self.motion) {
            (Some(phase), None) => scalar(ctx, phase),
            (None, Some(motion)) => scalar(ctx, &motion.clock).map(|at| motion.phase_at(at)),
            (None, None) | (Some(_), Some(_)) => None,
        };
        match (self.to, along) {
            (Some(to), Some(along)) => self.from.between(to, along),
            _ => self.from,
        }
    }
}

fn scalar(ctx: Ctx<'_, '_>, binding: &Binding) -> Option<f32> {
    match ctx.read(binding)? {
        ReadValue::Scalar(value) => Some(value.as_()),
        _ => None,
    }
}

pub(crate) type Masks = Vec<(Transform, Option<crate::module::HitRegion>)>;

/// The child and this object's hit region share the same composed pose.
fn mount_object<H: Host>(
    node: &ExpandedNode,
    address: &Address<'_>,
    mut branch: Branch,
    ctx: Ctx<'_, '_>,
    host: &mut H,
) -> H::Output {
    let ExpandedNode::Object {
        path,
        layer,
        hit_region,
        decorative,
        pose,
        to,
        phase,
        motion,
        child,
        ..
    } = node
    else {
        unreachable!("only objects have a track")
    };
    let track = Track {
        from: *pose,
        to: to.as_ref(),
        phase: phase.as_ref(),
        motion: motion.as_ref(),
    };
    let masks: Option<&std::cell::RefCell<Masks>> = match ctx {
        #[cfg(any(feature = "iced", feature = "masonry"))]
        Ctx {
            presentation: Some(p),
            ..
        } => Some(&p.masks),
        _ => None,
    };
    if layer.is_none() || masks.is_none() {
        branch.transform = track.resolve(ctx).matrix().then(branch.transform);
    }
    branch.decorative |= *decorative;
    let mask = masks.filter(|_| *decorative || hit_region.is_some());
    if let Some(p) = mask {
        let region = hit_region.as_deref().filter(|_| !*decorative).cloned();
        p.borrow_mut().push((branch.transform, region));
    }
    let output = expanded(child, &address.child(0), branch, ctx, host);
    if let Some(p) = mask {
        p.borrow_mut().pop();
    }
    let output = if layer.is_some() {
        host.layer(output, ctx.ui.resolve(*path))
    } else {
        output
    };
    let output = host.hit_region(
        output,
        *path,
        branch.transform,
        hit_region.as_deref(),
        *decorative,
    );
    if branch.decorative || branch.transform.is_invertible() {
        output
    } else {
        host.invalid_geometry(output, GeometryError { field: "transform" })
    }
}

/// Where every placement of one stage stands this frame.
///
/// Magnets need each placement's current point. The stage resolves all
/// points once so carried placements do not re-query the document.
struct Scene {
    at: Vec<(InternId, Pt)>,
}

impl Scene {
    fn of(children: &[ExpandedNode], ctx: Ctx<'_, '_>) -> Self {
        Self {
            at: children
                .iter()
                .filter_map(|child| match child {
                    ExpandedNode::Placed { id, at, read, .. } => {
                        Some((*id, point(*at, read.as_ref(), ctx)))
                    }
                    _ => None,
                })
                .collect(),
        }
    }

    fn snap(&self, magnet: &MagnetSpec) -> Snap {
        Snap {
            to: magnet
                .to
                .iter()
                .filter_map(|target| {
                    self.at
                        .iter()
                        .find_map(|(id, at)| (id == target).then_some(*at))
                })
                .collect(),
            within: magnet.within,
        }
    }
}

fn point(at: (f32, f32), read: Option<&Binding>, ctx: Ctx<'_, '_>) -> Pt {
    ctx.point(read).unwrap_or(Pt { x: at.0, y: at.1 })
}

fn mount_staged<H>(
    node: &ExpandedNode,
    address: &Address<'_>,
    branch: Branch,
    scene: &Scene,
    ctx: Ctx<'_, '_>,
    host: &mut H,
) -> H::Output
where
    H: Host,
{
    let ExpandedNode::Placed {
        path,
        at,
        read,
        write,
        magnet,
        child,
        ..
    } = node
    else {
        return expanded(node, address, branch, ctx, host);
    };
    let mounted = expanded(child, &address.child(0), branch, ctx, host);
    host.placed(
        PlacedMount {
            path: *path,
            at: point(*at, read.as_ref(), ctx),
            read: read.as_ref(),
            write: write.as_ref(),
            snap: magnet.as_ref().map(|magnet| scene.snap(magnet)),
        },
        mounted,
    )
}

pub(super) fn main_bounds(
    node: &ExpandedNode,
    axis: Axis,
    skin: &SkinDoc,
    snapshot: &dyn Snapshot,
) -> (Option<f32>, Option<f32>) {
    let Some(size) = effective_size(node, skin, snapshot) else {
        return (None, None);
    };
    let dim = match axis {
        Axis::Horizontal => size.w,
        Axis::Vertical => size.h,
    };
    match dim {
        Dim::Range { min, max } => (Some(min), max),
        _ => (None, None),
    }
}

fn expand_overlay<H>(
    host: &mut H,
    content: &ExpandedNode,
    address: &Address<'_>,
    walk: (Branch, Ctx<'_, '_>),
) -> H::Output
where
    H: Host,
{
    let (branch, ctx) = walk;
    let child = expanded(content, address, branch, ctx, host);
    hosted_content(
        host,
        content,
        child,
        branch.input_owner == InputOwner::Engine,
    )
}

fn hosts_engine(ui: &CompiledUi, owner: InternId, address: &Address<'_>) -> bool {
    consts::HOSTED_MODULES
        .iter()
        .any(|module| ui.includes_module(owner, address, module))
}

fn mount_measured_branches<H, T>(
    host: &mut H,
    axis: MeasureAxis,
    size: SizeSpec,
    base: &T,
    steps: &[(f32, T)],
    mut mount: impl FnMut(usize, &T, &mut H) -> H::Output,
) -> H::Output
where
    H: Host,
{
    let branches = std::iter::once(base)
        .chain(steps.iter().map(|(_, step)| step))
        .enumerate()
        .map(|(index, child)| mount(index, child, host))
        .collect();
    let steps = steps.iter().map(|(from, _)| *from).collect();
    host.measured(Measured { axis, size, steps }, branches)
}
