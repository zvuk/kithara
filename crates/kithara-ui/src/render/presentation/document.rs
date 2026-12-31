use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::OnceLock,
};

use kithara_platform::sync::Arc;

use super::{Endpoint, LayerKey, LayerState, Presentation, Rejected, Transition, TransitionError};
use crate::{
    compile::CompiledNode,
    draw::{DrawList, Pt, Rect, Transform},
    expand::{ControlSpec, ExpandedNode, adaptive_branch},
    module::{ChromeStyle, MeasureAxis},
    render::{ArtBackend, Ctx, document::ObjectTrack},
    size::{Snapshot, is_hidden},
};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Part {
    pub(crate) bounds: Rect,
    pub(crate) list: DrawList,
    pub(crate) axes: Transform,
}

impl Part {
    pub(crate) fn map(&self) -> Transform {
        Transform {
            dx: self.bounds.x,
            dy: self.bounds.y,
            ..self.axes
        }
    }

    pub(crate) fn contains(&self, at: Pt) -> bool {
        self.map().unapply(at).is_some_and(|p| {
            Rect {
                x: 0.0,
                y: 0.0,
                ..self.bounds
            }
            .contains(p)
        })
    }

    fn relative(&self, parent: Transform) -> Option<(Rect, Transform)> {
        let Pt { x, y } = parent.unapply(Pt {
            x: self.bounds.x,
            y: self.bounds.y,
        })?;
        let axes = Transform {
            dx: 0.0,
            dy: 0.0,
            ..parent
        };
        let col = |x, y| axes.unapply(Pt { x, y });
        let a = col(self.axes.xx, self.axes.yx)?;
        let b = col(self.axes.xy, self.axes.yy)?;
        Some((
            Rect {
                x,
                y,
                ..self.bounds
            },
            Transform {
                xx: a.x,
                yx: a.y,
                xy: b.x,
                yy: b.y,
                ..Transform::IDENTITY
            },
        ))
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Recording {
    part: Rc<RefCell<Option<Part>>>,
    blocked: Rc<Cell<bool>>,
    excluded: Rc<Cell<bool>>,
}

impl Recording {
    #[cfg(any(feature = "iced", test))]
    pub(crate) fn keep(&self, bounds: Rect, list: &DrawList) {
        self.keep_transformed(bounds, list, Transform::IDENTITY);
    }

    pub(crate) fn keep_transformed(&self, bounds: Rect, list: &DrawList, axes: Transform) {
        let mut part = self.part.borrow_mut();
        if part
            .as_ref()
            .is_none_or(|old| old.bounds != bounds || old.axes != axes || old.list != *list)
        {
            *part = Some(Part {
                bounds,
                axes,
                list: list.clone(),
            });
        }
    }

    #[cfg(any(feature = "iced", test))]
    pub(crate) fn clear(&self) {
        *self.part.borrow_mut() = None;
    }

    fn local(&self, parent: Transform) -> Option<Part> {
        let mut part = self.part.borrow().clone()?;
        (part.bounds, part.axes) = part.relative(parent)?;
        Some(part)
    }

    fn matches(&self, parent: Transform, old: &Part) -> bool {
        self.part.borrow().as_ref().is_some_and(|part| {
            part.relative(parent) == Some((old.bounds, old.axes)) && part.list == old.list
        })
    }

    delegate::delegate! {
        to self.excluded {
            #[call(set)]
            pub(crate) fn exclude(&self, excluded:bool);
            #[call(get)]
            pub(crate) fn excluded(&self)->bool;
        }
        to self.blocked {
            #[call(set)]
            pub(crate) fn block(&self, blocked:bool);
            #[call(get)]
            pub(crate) fn blocked(&self)->bool;
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Group {
    pub(crate) refused: Arc<OnceLock<()>>,
    pub(crate) parts: Vec<(String, Recording)>,
    pub(crate) cached: RefCell<Option<Arc<Vec<Part>>>>,
}

impl Group {
    pub(crate) fn frozen(picture: Arc<Vec<Part>>) -> Self {
        Self {
            cached: RefCell::new(Some(picture)),
            ..Self::default()
        }
    }

    pub(crate) fn displayed(&self, parent: Transform) -> Arc<Vec<Part>> {
        let picture = self.cached.borrow().clone();
        picture.unwrap_or_else(|| self.picture(parent))
    }

    pub(crate) fn freeze(&mut self, parent: Transform) {
        self.picture(parent);
        self.parts.clear();
    }

    pub(crate) fn picture(&self, parent: Transform) -> Arc<Vec<Part>> {
        let mut cache = self.cached.borrow_mut();
        if let Some(old) = cache.as_ref()
            && (self.parts.is_empty()
                || (self.parts.len() == old.len()
                    && old
                        .iter()
                        .zip(&self.parts)
                        .all(|(part, (_, rec))| rec.matches(parent, part))))
        {
            return Arc::clone(old);
        }
        let parts = Arc::new(
            self.parts
                .iter()
                .filter_map(|(_, p)| p.local(parent))
                .collect(),
        );
        *cache = Some(Arc::clone(&parts));
        parts
    }
}

#[derive(Default)]
struct Stage {
    layers: Vec<Endpoint>,
    parts: HashMap<LayerKey, Vec<String>>,
    hidden: Vec<String>,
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
            spec:
                ControlSpec::Search
                | ControlSpec::Table { .. }
                | ControlSpec::Tree { .. }
                | ControlSpec::ContextBar { .. },
            ..
        } if backend == ArtBackend::Iced => {}
        ExpandedNode::Control {
            spec:
                ControlSpec::Shader(_)
                | ControlSpec::Custom { .. }
                | ControlSpec::Vis
                | ControlSpec::WindowDrag
                | ControlSpec::WindowControls { .. }
                | ControlSpec::TitleBar { .. },
            ..
        } => {}
        ExpandedNode::Control { path, .. }
        | ExpandedNode::Pressable {
            path, art: Some(_), ..
        } => {
            paths.push(ctx.ui.resolve(*path).to_owned());
            return Ok(());
        }
        ExpandedNode::Pressable { child, .. }
        | ExpandedNode::Object {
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

fn collect(
    node: &ExpandedNode,
    ctx: Ctx<'_, '_>,
    backend: ArtBackend,
    room: Rect,
    stages: &mut HashMap<String, Stage>,
) -> Result<(), TransitionError> {
    if is_hidden(node, &ctx) {
        return Ok(());
    }
    let room = match node {
        ExpandedNode::Row {
            size: Some(size), ..
        }
        | ExpandedNode::Column {
            size: Some(size), ..
        }
        | ExpandedNode::Adaptive {
            size: Some(size), ..
        } => Rect {
            w: size.w.max().map_or(room.w, |w| w.min(room.w)),
            h: size.h.max().map_or(room.h, |h| h.min(room.h)),
            ..room
        },
        _ => room,
    };
    let extent = |axis| match axis {
        MeasureAxis::Width => room.w,
        MeasureAxis::Height => room.h,
    };
    match node {
        ExpandedNode::Stage { id, children, .. } => {
            let stage = stage_children(children, ctx, backend, room, stages)?;
            stages.insert(ctx.ui.resolve(*id).to_owned(), stage);
        }
        ExpandedNode::Object {
            layer: Some(name), ..
        } => {
            return Err(TransitionError::Unsupported {
                key: LayerKey::try_new(ctx.ui.resolve(*name))?,
                operation: "outside stage",
            });
        }
        ExpandedNode::Row {
            children, measure, ..
        }
        | ExpandedNode::Column {
            children, measure, ..
        } => {
            for child in children {
                if let (Some(axis), ExpandedNode::Reveal { from, until, .. }) = (measure, child) {
                    let room = extent(*axis);
                    if room <= 0.0 {
                        return Err(TransitionError::MissingViewport);
                    }
                    if !crate::size::stands(*from, *until, room) {
                        continue;
                    }
                }
                collect(child, ctx, backend, room, stages)?;
            }
        }
        ExpandedNode::Slot { children, .. } => {
            for child in children {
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
                let extent = extent(axis);
                if extent <= 0.0 {
                    return Err(TransitionError::MissingViewport);
                }
                adaptive_branch(base, steps, Some(extent))
            } else {
                crate::size::branch(measure, base, steps, &ctx)
            };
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
        let mut stages = HashMap::new();
        if ctx.ui.keyed || rule.is_some() {
            let visible = ctx
                .visible_modules(node)
                .ok_or_else(|| reject(TransitionError::MissingViewport))?;
            for (module, room) in visible {
                let CompiledNode::Module {
                    root,
                    chrome,
                    collapsed,
                    ..
                } = module
                else {
                    continue;
                };
                if *chrome == ChromeStyle::Full
                    && matches!(
                        ctx.get(ctx.ui.resolve(*collapsed)),
                        Some(crate::render::ReadValue::Bool(true))
                    )
                {
                    continue;
                }
                collect(root, ctx, backend, room, &mut stages).map_err(reject)?;
            }
        }
        let scope = if let Some(r) = rule {
            r.scope.clone()
        } else {
            let mut names = stages
                .iter()
                .filter(|(_, s)| !s.layers.is_empty() || !s.hidden.is_empty())
                .map(|(name, _)| name.clone());
            let name = names.next().unwrap_or_default();
            if names.next().is_some() {
                return Err(reject(TransitionError::InvalidScope));
            }
            name
        };
        let stage = if scope.is_empty() && rule.is_none() {
            Stage::default()
        } else {
            stages
                .remove(&scope)
                .ok_or_else(|| reject(TransitionError::InvalidScope))?
        };
        if stages
            .values()
            .any(|other| !other.layers.is_empty() || !other.hidden.is_empty())
        {
            return Err(reject(TransitionError::InvalidScope));
        }
        if let Some(rule) = rule
            && self.changed_paths(rule, &stage.parts)
        {
            return Err(reject(TransitionError::StaleRevision));
        }
        self.submit(&scope, stage.layers, rule, ctx.clock.elapsed)
            .map_err(reject)?;
        self.reconcile(stage.parts, &stage.hidden, backend);
        Ok(())
    }

    pub(crate) fn keyed(mut node: &ExpandedNode) -> bool {
        while let ExpandedNode::Optional { child, .. } = node {
            node = child;
        }
        matches!(node, ExpandedNode::Object { layer: Some(_), .. })
    }
}

fn stage_children(
    children: &[ExpandedNode],
    ctx: Ctx<'_, '_>,
    backend: ArtBackend,
    room: Rect,
    stages: &mut HashMap<String, Stage>,
) -> Result<Stage, TransitionError> {
    let mut stage = Stage::default();
    for node in children {
        let mut hidden = is_hidden(node, &ctx);
        let mut root = node;
        while let ExpandedNode::Optional { child, .. } = root {
            hidden |= is_hidden(child.as_ref(), &ctx);
            root = child;
        }
        if let ExpandedNode::Object {
            layer: Some(name),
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
            if hidden {
                if backend == ArtBackend::Iced {
                    continue;
                }
                content(
                    child,
                    ctx,
                    backend,
                    &key,
                    &mut stage.hidden,
                    &mut Vec::new(),
                )?;
                continue;
            }
            if stage.gap {
                return Err(TransitionError::Unsupported {
                    key,
                    operation: "interleaved stage",
                });
            }
            let mut paths = Vec::new();
            content(child, ctx, backend, &key, &mut paths, &mut stage.hidden)?;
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
    Ok(stage)
}
