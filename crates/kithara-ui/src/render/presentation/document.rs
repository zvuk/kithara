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
    expand::{ControlSpec, ExpandedNode},
    render::{Ctx, document::ObjectTrack},
    size::{Snapshot, is_hidden},
};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Part {
    pub(crate) bounds: Rect,
    pub(crate) list: DrawList,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Recording(Rc<RefCell<Option<Part>>>, Rc<Cell<bool>>);

impl Recording {
    pub(crate) fn keep(&self, bounds: Rect, list: &DrawList) {
        let mut part = self.0.borrow_mut();
        if part
            .as_ref()
            .is_none_or(|old| old.bounds != bounds || old.list != *list)
        {
            *part = Some(Part {
                bounds,
                list: list.clone(),
            });
        }
    }

    fn local(&self, parent: Transform) -> Option<Part> {
        let mut part = self.0.borrow().clone()?;
        part.bounds = Self::local_bounds(parent, part.bounds)?;
        Some(part)
    }

    fn local_bounds(parent: Transform, bounds: Rect) -> Option<Rect> {
        let Pt { x, y } = parent.unapply(Pt {
            x: bounds.x,
            y: bounds.y,
        })?;
        Some(Rect { x, y, ..bounds })
    }

    fn matches(&self, parent: Transform, old: &Part) -> bool {
        self.0.borrow().as_ref().is_some_and(|part| {
            Self::local_bounds(parent, part.bounds) == Some(old.bounds) && part.list == old.list
        })
    }

    delegate::delegate! {
        to self.1 {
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
    key: &LayerKey,
    paths: &mut Vec<String>,
    hidden: &mut Vec<String>,
) -> Result<(), TransitionError> {
    match node {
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
        } => return content(child, ctx, key, paths, hidden),
        ExpandedNode::Optional { child, .. } => {
            if is_hidden(node, &ctx) {
                return content(child, ctx, key, hidden, &mut Vec::new());
            }
            return content(child, ctx, key, paths, hidden);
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
                content(child, ctx, key, paths, hidden)?;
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
    stages: &mut HashMap<String, Stage>,
) -> Result<(), TransitionError> {
    if is_hidden(node, &ctx) {
        return Ok(());
    }
    match node {
        ExpandedNode::Stage { id, children, .. } => {
            let stage = stage_children(children, ctx, stages)?;
            stages.insert(ctx.ui.resolve(*id).to_owned(), stage);
        }
        ExpandedNode::Object {
            layer: Some(name), ..
        } => {
            return Err(TransitionError::Unsupported {
                key: LayerKey::new(ctx.ui.resolve(*name))?,
                operation: "outside stage",
            });
        }
        ExpandedNode::Row { children, .. }
        | ExpandedNode::Column { children, .. }
        | ExpandedNode::Slot { children, .. } => {
            for child in children {
                collect(child, ctx, stages)?;
            }
        }
        ExpandedNode::Optional { child, .. }
        | ExpandedNode::Reveal { child, .. }
        | ExpandedNode::Placed { child, .. }
        | ExpandedNode::Object { child, .. }
        | ExpandedNode::Pressable { child, .. }
        | ExpandedNode::Scroll { child, .. } => collect(child, ctx, stages)?,
        ExpandedNode::Popover {
            anchor,
            content,
            open,
            ..
        } => {
            collect(anchor, ctx, stages)?;
            if ctx.flag(Some(open)) {
                collect(content, ctx, stages)?;
            }
        }
        ExpandedNode::Modal { content, open, .. } => {
            if ctx.flag(Some(open)) {
                collect(content, ctx, stages)?;
            }
        }
        ExpandedNode::Adaptive {
            base,
            steps,
            measure,
            ..
        } => collect(crate::size::branch(measure, base, steps, &ctx), ctx, stages)?,
        ExpandedNode::Control { .. } => {}
    }
    Ok(())
}

fn visit(
    node: &CompiledNode,
    ctx: Ctx<'_, '_>,
    stages: &mut HashMap<String, Stage>,
) -> Result<(), TransitionError> {
    match node {
        CompiledNode::Module { root, .. } => collect(root, ctx, stages)?,
        CompiledNode::Optional { child, block } => {
            if !ctx.hidden(block) {
                visit(child, ctx, stages)?;
            }
        }
        CompiledNode::Split { children, .. } => {
            for cell in children {
                visit(&cell.node, ctx, stages)?;
            }
        }
        CompiledNode::Adaptive { base, .. } => visit(base, ctx, stages)?,
    }
    Ok(())
}

impl Presentation {
    pub(crate) fn admit(
        &self,
        node: &CompiledNode,
        ctx: Ctx<'_, '_>,
        rule: Option<&Transition>,
    ) -> Result<(), Rejected> {
        let reject = |e| Rejected::new(rule, e);
        let mut stages = HashMap::new();
        visit(node, ctx, &mut stages).map_err(reject)?;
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
        self.reconcile(stage.parts, &stage.hidden);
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
            let key = LayerKey::new(ctx.ui.resolve(*name))?;
            if hidden {
                content(child, ctx, &key, &mut stage.hidden, &mut Vec::new())?;
                continue;
            }
            if stage.gap {
                return Err(TransitionError::Unsupported {
                    key,
                    operation: "interleaved stage",
                });
            }
            let mut paths = Vec::new();
            content(child, ctx, &key, &mut paths, &mut stage.hidden)?;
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
                    opacity: layer_opacity.unwrap_or(1.),
                },
                *decorative,
            ));
        } else {
            if hidden {
                continue;
            }
            stage.gap |= !stage.layers.is_empty();
            collect(root, ctx, stages)?;
        }
    }
    Ok(stage)
}
