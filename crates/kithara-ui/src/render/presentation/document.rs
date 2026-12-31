use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    rc::Rc,
    sync::OnceLock,
};

#[cfg(feature = "iced")]
use iced::mouse::Cursor;
use kithara_platform::sync::Arc;

use super::{Endpoint, LayerKey, LayerState, Presentation, Rejected, Transition, TransitionError};
use crate::{
    compile::CompiledNode,
    draw::{DrawList, Pt, Rect, Transform},
    expand::{
        ControlSpec::{
            ContextBar, Custom, Search, Shader, Table, TitleBar, Tree, Vis, WindowControls,
            WindowDrag,
        },
        ExpandedNode as Node, adaptive_branch,
    },
    layout::FrameCorners,
    module::{ChromeStyle, HitRegion},
    render::{
        ArtBackend, Ctx, Reads,
        document::{extent, flow, object_pose},
    },
    size::{self, consts::NOTHING, is_hidden},
};

pub(super) type Masks = Vec<(Transform, Option<HitRegion>)>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Part {
    pub(crate) slot: usize,
    pub(crate) masks: Masks,
    pub(crate) bounds: Rect,
    pub(crate) list: Arc<DrawList>,
    pub(crate) axes: Transform,
}

impl Part {
    pub(crate) fn map(&self) -> Transform {
        let Rect { x, y, .. } = self.bounds;
        self.axes.then(Transform::translate(Pt { x, y }))
    }

    pub(super) fn project(&self, at: Pt, capture: bool) -> Option<Pt> {
        let mut p = self.map().unapply(at)?;
        let Rect { x, y, w, h } = self.bounds;
        let inside = (0.0..w).contains(&p.x) && (0.0..h).contains(&p.y);
        let visible = |(m, r): &(Transform, Option<HitRegion>)| {
            m.unapply(at)
                .zip(r.as_ref())
                .is_some_and(|(q, r)| r.contains(q))
        };
        p.x += x;
        p.y += y;
        (capture || inside && self.masks.iter().all(visible)).then_some(p)
    }

    fn relative(mut self, mut parent: Transform) -> Option<Self> {
        let Rect { x, y, .. } = self.bounds;
        let origin = parent.unapply(Pt { x, y })?;
        for (m, _) in &mut self.masks {
            m.dx -= parent.dx;
            m.dy -= parent.dy;
        }
        (self.bounds.x, self.bounds.y) = (origin.x, origin.y);
        (parent.dx, parent.dy) = (0.0, 0.0);
        let col = |x, y| parent.unapply(Pt { x, y });
        let a = col(self.axes.xx, self.axes.yx)?;
        let b = col(self.axes.xy, self.axes.yy)?;
        (self.axes.xx, self.axes.yx) = (a.x, a.y);
        (self.axes.xy, self.axes.yy) = (b.x, b.y);
        Some(self)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Recording {
    part: Rc<RefCell<Option<Part>>>,
    pub(super) masks: Rc<RefCell<Masks>>,
    pub(super) input: Rc<Cell<super::InputPolicy>>,
    pub(super) selected: Rc<Cell<Option<Pt>>>,
    pub(crate) claimed: Rc<Cell<bool>>,
    pub(super) owner: Option<Rc<(String, LayerKey)>>,
}

impl Recording {
    pub(crate) fn blocked(&self) -> bool {
        self.input.get() == super::InputPolicy::Blocked
    }

    pub(crate) fn clear(&self) {
        *self.part.borrow_mut() = None;
    }

    #[cfg(feature = "iced")]
    pub(crate) fn cursor(&self, cursor: Cursor) -> Cursor {
        cursor
            .position()
            .and_then(|_| self.point())
            .map_or(Cursor::Unavailable, |p| Cursor::Available(p.into()))
    }

    pub(crate) fn excluded(&self) -> bool {
        self.blocked() || self.selected.get().is_none()
    }

    pub(crate) fn keep_transformed(&self, bounds: Rect, list: &DrawList, axes: Transform) {
        let mut part = self.part.borrow_mut();
        let masks = self.masks.borrow();
        if part.as_ref().is_some_and(|old| {
            old.bounds == bounds && old.axes == axes && old.masks == *masks && *old.list == *list
        }) {
            return;
        }
        let list = Arc::new(list.clone());
        *part = Some(Part {
            slot: 0,
            masks: masks.clone(),
            bounds,
            axes,
            list,
        });
    }

    pub(crate) fn point(&self) -> Option<Pt> {
        self.selected.get()
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn same_owner(a: Option<&Self>, b: Option<&Self>) -> bool {
        a.map(|r| &r.owner) == b.map(|r| &r.owner) && !b.is_some_and(Self::blocked)
    }
}

/// A member path and the exclusive end of its subtree in paint order.
pub(super) type Members = Vec<(String, usize)>;

#[derive(Clone, Debug, Default)]
pub(crate) struct Group {
    pub(crate) refused: Arc<OnceLock<()>>,
    pub(crate) parts: Members,
    pub(crate) picture: Arc<Vec<Part>>,
}

impl Group {
    pub(super) fn record(&mut self, parent: Transform, members: &HashMap<String, Recording>) {
        if self.parts.is_empty() {
            return;
        }
        let slots = self.parts.iter().enumerate();
        let parts = slots.filter_map(|(slot, (path, _))| {
            let mut part = members[path].part.borrow().clone()?;
            part.slot = slot;
            part.relative(parent)
        });
        self.picture = Arc::new(parts.collect());
    }
}

#[derive(Default)]
pub(super) struct Stage {
    pub(super) layers: Vec<Endpoint>,
    pub(super) slot: usize,
    pub(super) parts: HashMap<LayerKey, Members>,
    pub(super) hidden: Members,
    gap: bool,
}

fn unsupported(spec: &crate::expand::ControlSpec, backend: ArtBackend) -> bool {
    match spec {
        Search | Table { .. } | Tree { .. } | ContextBar { .. } => backend == ArtBackend::Iced,
        Shader(_) | Custom { .. } | Vis | WindowDrag | WindowControls { .. } | TitleBar { .. } => {
            true
        }
        _ => false,
    }
}

fn content(
    node: &Node,
    ctx: Ctx<'_, '_>,
    backend: ArtBackend,
    key: &LayerKey,
    paths: &mut Members,
    hidden: &mut Members,
) -> Result<(), TransitionError> {
    let refused = || TransitionError::Unsupported {
        key: key.clone(),
        operation: "layer content",
    };
    let children = match node {
        Node::Control { spec, .. } if unsupported(spec, backend) => return Err(refused()),
        Node::Pressable {
            hover_background, ..
        } if hover_background.is_some() => return Err(refused()),
        Node::Control { path, .. } | Node::Pressable { path, .. } => {
            let slot = paths.len();
            paths.push((ctx.ui.resolve(*path).to_owned(), slot + 1));
            if let Node::Pressable {
                art: None, child, ..
            } = node
            {
                content(child, ctx, backend, key, paths, hidden)?;
                paths[slot].1 = paths.len();
            }
            return Ok(());
        }
        Node::Optional { child, .. } if is_hidden(node, &ctx) => {
            if backend == ArtBackend::Iced {
                return Ok(());
            }
            return content(child, ctx, backend, key, hidden, &mut Vec::new());
        }
        Node::Optional { child, .. }
        | Node::Object {
            child, layer: None, ..
        } => return content(child, ctx, backend, key, paths, hidden),
        Node::Row { .. } | Node::Column { .. } => {
            let (group, children) = flow(node, FrameCorners::EMPTY, ctx);
            if group.lit().is_some()
                || group.background().is_some()
                || group.frame().is_some()
                || group.surface().is_some()
            {
                return Err(refused());
            }
            children
        }
        Node::Stage { children, .. } => children,
        _ => return Err(refused()),
    };
    children
        .iter()
        .try_for_each(|n| content(n, ctx, backend, key, paths, hidden))
}

#[derive(Default)]
struct Selection {
    scopes: BTreeMap<String, Stage>,
    branches: Vec<usize>,
    scope: String,
}

fn collect(
    node: &Node,
    ctx: Ctx<'_, '_>,
    backend: ArtBackend,
    mut room: Rect,
    stages: &mut Selection,
) -> Result<(), TransitionError> {
    if is_hidden(node, &ctx) {
        return Ok(());
    }
    if let Some(size) = size::effective_size(node, ctx.skin, &ctx) {
        room.w = room.w.min(size.w.max().unwrap_or(room.w));
        room.h = room.h.min(size.h.max().unwrap_or(room.h));
    }
    match node {
        Node::Stage { id, children, .. } => {
            let name = ctx.ui.resolve(*id).to_owned();
            let outer = std::mem::replace(&mut stages.scope, name.clone());
            let stage = stage_children(children, ctx, backend, room, stages)?;
            if stages.scopes.insert(name, stage).is_some() {
                return Err(TransitionError::InvalidScope);
            }
            stages.scope = outer;
        }
        Node::Object {
            layer: Some(name), ..
        } => {
            return Err(TransitionError::Unsupported {
                key: LayerKey::try_new(ctx.ui.resolve(*name))?,
                operation: "outside stage",
            });
        }
        Node::Row { .. } | Node::Column { .. } | Node::Slot { .. } => {
            return ctx
                .flow_rooms(node, room)
                .ok_or(TransitionError::MissingViewport)?
                .into_iter()
                .try_for_each(|(child, room)| collect(child, ctx, backend, room, stages));
        }
        Node::Optional { child, .. }
        | Node::Reveal { child, .. }
        | Node::Placed { child, .. }
        | Node::Object { child, .. }
        | Node::Pressable { child, .. } => return collect(child, ctx, backend, room, stages),
        Node::Scroll { id, child, .. } => {
            let path = ctx.ui.resolve(*id);
            let mut window = crate::hosts::scroll::Window::new();
            window.bind(path, ctx.scroll(path));
            if !window.empty() {
                return collect(child, ctx, backend, room, stages);
            }
        }
        Node::Popover {
            anchor,
            content,
            open,
            ..
        } => {
            collect(anchor, ctx, backend, room, stages)?;
            if ctx.flag(Some(open)) {
                return collect(content, ctx, backend, room, stages);
            }
        }
        Node::Modal { content, open, .. } => {
            if ctx.flag(Some(open)) {
                let mut room = ctx.stage_room();
                room.w = (room.w - crate::MODAL_MARGIN * 2.0).max(0.0);
                room.h = (room.h - crate::MODAL_MARGIN * 2.0).max(0.0);
                return collect(content, ctx, backend, room, stages);
            }
        }
        Node::Adaptive {
            base,
            steps,
            measure,
            ..
        } => {
            let node = if let Some(axis) = measure.axis() {
                let extent = extent(axis, room);
                if extent <= 0.0 {
                    return Err(TransitionError::MissingViewport);
                }
                adaptive_branch(base, steps, Some(extent))
            } else {
                size::branch(measure, base, steps, &ctx)
            };
            stages.branches.push(
                steps
                    .iter()
                    .position(|(_, child)| std::ptr::eq(node, child))
                    .unwrap_or(steps.len()),
            );
            return collect(node, ctx, backend, room, stages);
        }
        Node::Control { .. } => {}
    }
    Ok(())
}

impl Presentation {
    pub(crate) fn admit(
        &self,
        node: &CompiledNode,
        ctx: Ctx<'_, '_>,
        backend: ArtBackend,
        rule: Option<&Transition>,
    ) -> Result<(), Rejected> {
        let reject = |e| Rejected::new(rule, e);
        let mut stages = Selection::default();
        if ctx.ui.has_layers || rule.is_some() {
            let visible = ctx
                .visible_modules(node, ctx.stage_room())
                .ok_or_else(|| reject(TransitionError::MissingViewport))?;
            for (module, mut room) in visible {
                if let CompiledNode::Adaptive { axis, steps, .. } = module {
                    stages
                        .branches
                        .push(steps.partition_point(|(from, _)| *from <= extent(*axis, room)));
                    continue;
                }
                let CompiledNode::Module {
                    root,
                    chrome,
                    collapsed,
                    ..
                } = module
                else {
                    continue;
                };
                let folded = ctx.get(ctx.ui.resolve(*collapsed));
                if *chrome == ChromeStyle::Full
                    && matches!(folded, Some(crate::render::ReadValue::Bool(true)))
                {
                    continue;
                }
                let size = size::with_module_chrome(NOTHING, *chrome, ctx.skin);
                room.h = (room.h - size.h.min()).max(0.0);
                if let Err(e) = collect(root, ctx, backend, room, &mut stages) {
                    let mut error = reject(e);
                    if !stages.scope.is_empty() && stages.scope != error.scope {
                        error.scope = stages.scope;
                        error.revision = 0;
                    }
                    return Err(error);
                }
            }
        }
        let mut scopes = stages.scopes;
        scopes.retain(|name, s| {
            !s.parts.is_empty() || !s.hidden.is_empty() || rule.is_some_and(|r| r.scope == *name)
        });
        let requested = rule.map(|r| &r.scope);
        let scope = requested
            .or_else(|| scopes.keys().next())
            .cloned()
            .unwrap_or_default();
        if requested.is_some() && !scopes.contains_key(&scope) {
            return Err(reject(TransitionError::InvalidScope));
        }
        let stage = scopes.remove(&scope).unwrap_or_default();
        let mut others: Vec<Self> = Vec::new();
        for (name, stage) in scopes {
            let p = self.peer(&name);
            p.submit(&name, stage.layers, None, ctx.clock.elapsed)
                .map_err(|e| Rejected {
                    scope: name,
                    revision: 0,
                    cause: e.into(),
                })?;
            p.reconcile(stage.parts, &stage.hidden, backend, stage.slot);
            others.push(p);
        }
        self.admit_stage(ctx, &scope, stage, rule, backend, (stages.branches, others))
            .map_err(|e| Rejected { scope, ..reject(e) })
    }
}

fn stage_children(
    children: &[Node],
    ctx: Ctx<'_, '_>,
    backend: ArtBackend,
    room: Rect,
    stages: &mut Selection,
) -> Result<Stage, TransitionError> {
    let mut stage = Stage::default();
    let mut count = 0;
    for node in children {
        let mut hidden = is_hidden(node, &ctx);
        let mut root = node;
        while let Node::Optional { child, .. } = root {
            hidden |= is_hidden(child.as_ref(), &ctx);
            root = child;
        }
        if hidden && backend == ArtBackend::Iced {
            continue;
        }
        count += 1;
        if let Node::Object {
            layer: Some(name),
            path,
            layer_clip,
            layer_opacity,
            decorative,
            child,
            ..
        } = root
        {
            let key = LayerKey::try_new(ctx.ui.resolve(*name))?;
            let mut paths = vec![(ctx.ui.resolve(*path).to_owned(), 1)];
            content(child, ctx, backend, &key, &mut paths, &mut stage.hidden)?;
            if hidden {
                stage.hidden.extend(paths);
                continue;
            }
            if stage.gap {
                return Err(TransitionError::Unsupported {
                    key,
                    operation: "interleaved stage",
                });
            }
            stage.slot = count;
            stage.parts.insert(key.clone(), paths);
            stage.layers.push(Endpoint::new(
                key,
                LayerState {
                    pose: object_pose(root, ctx),
                    clip: *layer_clip,
                    opacity: layer_opacity.unwrap_or(1.0),
                },
                *decorative,
            ));
        } else {
            if hidden {
                continue;
            }
            stage.gap |= !stage.layers.is_empty();
            collect(root, ctx, backend, room, stages)?;
        }
    }
    stages.branches.push(stage.slot);
    Ok(stage)
}
