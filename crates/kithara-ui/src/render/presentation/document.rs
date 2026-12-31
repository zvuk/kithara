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
pub(crate) use crate::render::document::Masks;
use crate::{
    compile::CompiledNode,
    draw::{DrawList, Pt, Rect, Transform},
    expand::{
        ControlSpec::{
            ContextBar, Custom, Search, Shader, Table, TitleBar, Tree, Vis, WindowControls,
            WindowDrag,
        },
        ExpandedNode, adaptive_branch,
    },
    module::ChromeStyle,
    render::{
        ArtBackend, Ctx,
        document::{ObjectTrack, extent},
    },
    size::{self, Snapshot, is_hidden},
};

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
    pub(crate) fn contains(&self, at: Pt) -> bool {
        self.map().unapply(at).is_some_and(|p| {
            (0.0..self.bounds.w).contains(&p.x)
                && (0.0..self.bounds.h).contains(&p.y)
                && self.masks.iter().all(|(m, region)| {
                    m.unapply(self.axes.apply(p))
                        .zip(region.as_ref())
                        .is_some_and(|(at, r)| r.contains(at))
                })
        })
    }
    fn relative(mut self, mut parent: Transform) -> Option<Self> {
        let Rect { x, y, .. } = self.bounds;
        let origin = parent.unapply(Pt { x, y })?;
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
    pub(super) masks: Masks,
    pub(super) blocked: Rc<Cell<bool>>,
    pub(super) selected: Rc<Cell<Option<Pt>>>,
    pub(crate) claimed: Rc<Cell<bool>>,
    pub(super) owner: Option<Rc<(String, LayerKey)>>,
}
impl Recording {
    #[cfg(feature = "masonry")]
    pub(crate) fn same_owner(a: Option<&Self>, b: Option<&Self>) -> bool {
        a.map(|r| &r.owner) == b.map(|r| &r.owner) && !b.is_some_and(Self::blocked)
    }
    pub(crate) fn keep_transformed(&self, bounds: Rect, list: &DrawList, axes: Transform) {
        let mut part = self.part.borrow_mut();
        if part
            .as_ref()
            .is_none_or(|old| old.bounds != bounds || old.axes != axes || *old.list != *list)
        {
            *part = Some(Part {
                slot: 0,
                masks: self.masks.clone(),
                bounds,
                axes,
                list: Arc::new(list.clone()),
            });
        }
    }
    pub(crate) fn clear(&self) {
        *self.part.borrow_mut() = None;
    }
    fn local(&self, parent: Transform, slot: usize) -> Option<Part> {
        let mut part = self.part.borrow().clone()?;
        part.slot = slot;
        part.relative(parent)
    }
    pub(crate) fn excluded(&self) -> bool {
        self.selected.get().is_none()
    }
    #[cfg(feature = "iced")]
    pub(crate) fn cursor(&self, cursor: Cursor) -> Cursor {
        cursor
            .position()
            .and(self.point())
            .map_or(Cursor::Unavailable, |p| Cursor::Available(p.into()))
    }
    pub(crate) fn point(&self) -> Option<Pt> {
        self.selected.get()
    }
    pub(crate) fn blocked(&self) -> bool {
        self.blocked.get()
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Group {
    pub(crate) refused: Arc<OnceLock<()>>,
    pub(crate) parts: Vec<(String, Recording)>,
    pub(crate) picture: Arc<Vec<Part>>,
}
impl Group {
    pub(crate) fn record(&mut self, parent: Transform) {
        if !self.parts.is_empty() {
            self.picture = Arc::new(
                self.parts
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (_, p))| p.local(parent, i))
                    .collect(),
            );
        }
    }
}

#[derive(Default)]
pub(super) struct Stage {
    pub(super) layers: Vec<Endpoint>,
    pub(super) slot: usize,
    pub(super) parts: HashMap<LayerKey, Vec<String>>,
    pub(super) hidden: Vec<String>,
    gap: bool,
}

fn content(
    node: &ExpandedNode,
    ctx: Ctx<'_, '_>,
    backend: ArtBackend,
    key: &LayerKey,
    paths: &mut Vec<String>,
    hidden: &mut Vec<String>,
) -> Result<(), TransitionError> {
    match node {
        ExpandedNode::Control {
            spec: Search | Table { .. } | Tree { .. } | ContextBar { .. },
            ..
        } if backend == ArtBackend::Iced => {}
        ExpandedNode::Control {
            spec:
                Shader(_) | Custom { .. } | Vis | WindowDrag | WindowControls { .. } | TitleBar { .. },
            ..
        } => {}
        ExpandedNode::Control { path, .. }
        | ExpandedNode::Pressable {
            path, art: Some(_), ..
        } => {
            paths.push(ctx.ui.resolve(*path).to_owned());
            return Ok(());
        }
        ExpandedNode::Pressable { path, child, .. } => {
            paths.push(ctx.ui.resolve(*path).to_owned());
            return content(child, ctx, backend, key, paths, hidden);
        }
        ExpandedNode::Object {
            layer: None, child, ..
        } => return content(child, ctx, backend, key, paths, hidden),
        ExpandedNode::Optional { child, .. } => {
            if is_hidden(node, &ctx) {
                if backend == ArtBackend::Iced {
                    return Ok(());
                }
                return content(child, ctx, backend, key, hidden, &mut Vec::new());
            }
            return content(child, ctx, backend, key, paths, hidden);
        }
        ExpandedNode::Stage { children, .. }
        | ExpandedNode::Row {
            children,
            background: None,
            active: None,
            frame: None,
            surface: None,
            ..
        }
        | ExpandedNode::Column {
            children,
            background: None,
            frame: None,
            surface: None,
            ..
        } => {
            for child in children {
                content(child, ctx, backend, key, paths, hidden)?;
            }
            return Ok(());
        }
        _ => {}
    }
    Err(TransitionError::Unsupported {
        key: key.clone(),
        operation: "layer content",
    })
}

#[derive(Default)]
struct Selection {
    scopes: BTreeMap<String, Stage>,
    branches: Vec<usize>,
    scope: String,
}

fn collect(
    node: &ExpandedNode,
    ctx: Ctx<'_, '_>,
    backend: ArtBackend,
    room: Rect,
    stages: &mut Selection,
) -> Result<(), TransitionError> {
    if is_hidden(node, &ctx) {
        return Ok(());
    }
    let mut room = room;
    if let Some(size) = size::effective_size(node, ctx.skin, &ctx) {
        room.w = room.w.min(size.w.max().unwrap_or(room.w));
        room.h = room.h.min(size.h.max().unwrap_or(room.h));
    }
    match node {
        ExpandedNode::Stage { id, children, .. } => {
            let name = ctx.ui.resolve(*id).to_owned();
            let outer = std::mem::replace(&mut stages.scope, name.clone());
            let stage = stage_children(children, ctx, backend, room, stages)?;
            if stages.scopes.insert(name, stage).is_some() {
                return Err(TransitionError::InvalidScope);
            }
            stages.scope = outer;
        }
        ExpandedNode::Object {
            layer: Some(name), ..
        } => {
            return Err(TransitionError::Unsupported {
                key: LayerKey::try_new(ctx.ui.resolve(*name))?,
                operation: "outside stage",
            });
        }
        ExpandedNode::Row { .. } | ExpandedNode::Column { .. } | ExpandedNode::Slot { .. } => {
            for (child, room) in ctx
                .flow_rooms(node, room)
                .ok_or(TransitionError::MissingViewport)?
            {
                collect(child, ctx, backend, room, stages)?;
            }
        }
        ExpandedNode::Optional { child, .. }
        | ExpandedNode::Reveal { child, .. }
        | ExpandedNode::Placed { child, .. }
        | ExpandedNode::Object { child, .. }
        | ExpandedNode::Pressable { child, .. }
        | ExpandedNode::Scroll { child, .. } => collect(child, ctx, backend, room, stages)?,
        ExpandedNode::Popover {
            anchor,
            content,
            open,
            ..
        } => {
            collect(anchor, ctx, backend, room, stages)?;
            if ctx.flag(Some(open)) {
                collect(content, ctx, backend, room, stages)?;
            }
        }
        ExpandedNode::Modal { content, open, .. } => {
            if ctx.flag(Some(open)) {
                let mut room = ctx.stage_room();
                room.w = (room.w - crate::MODAL_MARGIN * 2.0).max(0.0);
                room.h = (room.h - crate::MODAL_MARGIN * 2.0).max(0.0);
                collect(content, ctx, backend, room, stages)?;
            }
        }
        ExpandedNode::Adaptive {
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
                crate::size::branch(measure, base, steps, &ctx)
            };
            stages.branches.push(
                steps
                    .iter()
                    .position(|(_, child)| std::ptr::eq(node, child))
                    .unwrap_or(steps.len()),
            );
            collect(node, ctx, backend, room, stages)?;
        }
        ExpandedNode::Control { .. } => {}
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
        if ctx.ui.keyed || rule.is_some() {
            let visible = ctx
                .visible_modules(node)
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
                let size = size::with_module_chrome(size::consts::NOTHING, *chrome, ctx.skin);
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
            !s.layers.is_empty() || !s.hidden.is_empty() || rule.is_some_and(|r| r.scope == *name)
        });
        let scope = rule
            .map(|r| r.scope.clone())
            .or_else(|| scopes.keys().next().cloned())
            .unwrap_or_default();
        let stage = if scope.is_empty() && rule.is_none() {
            Stage::default()
        } else {
            scopes
                .remove(&scope)
                .ok_or_else(|| reject(TransitionError::InvalidScope))?
        };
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
    children: &[ExpandedNode],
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
        while let ExpandedNode::Optional { child, .. } = root {
            hidden |= is_hidden(child.as_ref(), &ctx);
            root = child;
        }
        if hidden && backend == ArtBackend::Iced {
            continue;
        }
        count += 1;
        if let ExpandedNode::Object {
            layer: Some(name),
            path,
            pose,
            to,
            phase,
            motion,
            layer_clip,
            layer_opacity,
            decorative,
            child,
            ..
        } = root
        {
            let key = LayerKey::try_new(ctx.ui.resolve(*name))?;
            let mut paths = vec![ctx.ui.resolve(*path).to_owned()];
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
                    pose: ObjectTrack {
                        from: *pose,
                        to: to.as_ref(),
                        phase: phase.as_ref(),
                        motion: motion.as_ref(),
                    }
                    .resolve(ctx),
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
