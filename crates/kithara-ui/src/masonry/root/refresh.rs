use std::collections::BTreeSet;

use kithara_test_macros as kithara;
use masonry::core::WidgetId;

use super::MasonryRoot;
use crate::{
    backends::affine,
    compile::CompiledNode,
    expand::ExpandedNode,
    ids::InternId,
    layout::GeometryError,
    masonry::{
        poses::{Placements, placements},
        retained::{node::Node, picker, popover::SurfaceKind},
        widgets::{
            built::{BlockRegistration, Watched, Within},
            window_layer::WindowLayer,
        },
    },
    render::document::Ctx,
};

impl<Action> MasonryRoot<Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    pub(crate) fn cancel_for_layout(&mut self) {
        if let Err(error) = self.cancel_owner() {
            tracing::error!(%error, "contact cancellation");
        }
    }

    pub(in crate::masonry) fn surface_shuts_out(
        &self,
        target: Option<WidgetId>,
        include_popovers: bool,
    ) -> bool {
        self.popovers
            .iter()
            .rev()
            .find(|p| {
                p.item.state.standing().is_some()
                    && (include_popovers || matches!(p.item.state.kind(), SurfaceKind::Modal))
            })
            .is_some_and(|p| !target.is_some_and(|id| p.item.holds(&self.root, id)))
    }

    pub(super) fn sync_outlines(&mut self) {
        let moved = self
            .engines
            .iter()
            .filter(|entry| entry.item.take_moved_outline());
        for Within { item, .. } in moved {
            self.root.edit_widget(item.owner(), |mut owner| {
                owner.ctx.request_render();
                owner.ctx.request_accessibility_update();
            });
        }
    }

    pub(super) fn sync_surface_input(&mut self, opened: bool) {
        if opened {
            self.reset_pointers = true;
            self.cancel_drag();
            self.double_click = false;
            for engine in &self.engines {
                engine.item.retain_visible_input(&[]);
            }
            if self.root.pointer_capture_target().is_some() {
                self.root.handle_pointer_event(picker::cancel());
            }
        }
        if self.surface_shuts_out(self.root.focused_widget(), true) {
            self.root.focus_on(None);
        }
    }
}

impl<Action: std::fmt::Debug + Send + 'static> MasonryRoot<Action> {
    pub(super) fn carry_ghost(&mut self) -> bool {
        let Some(window) = &mut self.window else {
            return false;
        };
        let Some(layer) = window.layer else {
            return false;
        };
        let label = self.drag.label();
        window.carrying = label.is_some();
        self.root.edit_widget(layer, |mut widget| {
            let mut window = widget.downcast::<WindowLayer>();
            let carried = window.widget.carry(label);
            if carried {
                window.ctx.request_paint_only();
            }
            carried
        })
    }

    fn open_surfaces(&mut self, ctx: Ctx<'_, '_>) -> bool {
        let mut opened = false;
        let mut changed: Vec<WidgetId> = Vec::new();
        for Within { item, within } in &self.popovers {
            let open = within.shown() && ctx.flag(Some(&item.flag));
            if open != item.state.is_open() {
                item.state.latch(open);
                opened |= item.state.standing().is_some();
                changed.push(item.layer);
            }
        }
        if !changed.is_empty() {
            self.sync_surface_input(opened);
        }
        for &layer in &changed {
            self.root.edit_widget(layer, |mut layer| {
                layer.ctx.request_layout();
            });
        }
        !changed.is_empty()
    }

    fn place_objects(&mut self, ctx: Ctx<'_, '_>, placed: &Placements) -> bool {
        if let Some(owner) = self.contact_owner()
            && let Some(path) = self.watched.iter().find_map(|entry| match &entry.item {
                Watched::Placed { id, path } if *id == owner => Some(*path),
                _ => None,
            })
        {
            let moved = placed.get(&path).is_some_and(|transform| {
                self.read_widget(owner, |node: &Node| Some(node.moved(*transform))) == Some(true)
            });
            let masks: BTreeSet<_> = self
                .watched
                .iter()
                .filter_map(|entry| {
                    let Watched::Mask { path, frame } = &entry.item else {
                        return None;
                    };
                    (frame.get() != *placed.get(path)?).then_some(*path)
                })
                .collect();
            if moved || (!masks.is_empty() && mask_changed(&ctx.ui.root, path, &masks)) {
                self.cancel_for_layout();
            }
        }
        let mut moved = false;
        for watched in &self.watched {
            if let Watched::Mask { path, frame } = &watched.item
                && let Some(transform) = placed.get(path)
            {
                frame.set(*transform);
            }
            let Watched::Placed { id, path } = &watched.item else {
                continue;
            };
            let Some(transform) = placed.get(path).copied() else {
                continue;
            };
            let placed = self.root.edit_widget(*id, |mut widget| {
                let mut node = widget.downcast::<Node>();
                let moved = node.widget.place(transform);
                if moved {
                    node.ctx.set_transform(affine(transform));
                }
                moved
            });
            if placed {
                kithara::probe_event!(masonry_object_moved, widget = id.to_raw());
            }
            moved |= placed;
        }
        moved
    }

    /// Keeps the last valid revision if the new geometry fails admission.
    pub fn refresh(&mut self, ctx: Ctx<'_, '_>) {
        if let Err(error) = self.try_refresh(ctx) {
            tracing::error!(%error, "rejected geometry update");
        }
    }

    fn replaces_contact(&self, ctx: Ctx<'_, '_>, owner: WidgetId) -> bool {
        if self.read_widget(owner, |node: &Node| Some(node.blocked())) == Some(true) {
            return true;
        }
        let covers = |id| {
            self.root
                .get_widget(id)
                .is_some_and(|widget| widget.find_widget_by_id(owner).is_some())
        };
        self.blocks.iter().any(|block| {
            block.within.shown()
                && covers(block.item.root)
                && block.item.state.is_hidden() != hidden(&block.item, ctx)
        }) || self.watched.iter().any(|entry| {
            if let Watched::Snapshot { id } = &entry.item {
                return covers(*id)
                    && self.read_widget(*id, |node: &Node| Some(node.changes_branch(ctx)))
                        == Some(true);
            }
            let Watched::Spot { id, binding } = &entry.item else {
                return false;
            };
            covers(*id)
                && ctx
                    .point(Some(binding))
                    .is_some_and(|at| self.read_widget(*id, Node::spot_at) != Some(at))
        }) || self.popovers.iter().any(|surface| {
            surface.item.state.is_open()
                && covers(surface.item.layer)
                && !ctx.flag(Some(&surface.item.flag))
        })
    }

    fn reread_plans(&mut self, ctx: Ctx<'_, '_>) {
        let shown = self.engines.iter().filter(|engine| engine.within.shown());
        for engine in shown {
            engine.item.reread(ctx);
        }
    }

    fn show_values(&mut self, ctx: Ctx<'_, '_>) -> bool {
        let mut moved = false;
        let shown = self.watched.iter().filter(|watched| watched.within.shown());
        for watched in shown {
            moved |= watched.item.show(&mut self.root, ctx);
        }
        moved
    }

    fn stand_blocks(&mut self, ctx: Ctx<'_, '_>) -> bool {
        let mut changed: Vec<WidgetId> = Vec::new();
        let blocks = self.blocks.iter().rev().filter(|block| {
            block.within.shown() && block.item.state.latch(hidden(&block.item, ctx))
        });
        changed.extend(blocks.map(|block| block.item.flow));
        if changed.is_empty() {
            return false;
        }
        self.stand_engines();
        self.sync_menus();
        for flow in changed {
            self.root.edit_widget(flow, |mut flow| {
                flow.ctx.request_layout();
            });
        }
        true
    }

    pub(super) fn stand_engines(&self) {
        for engine in &self.engines {
            engine.item.stand(engine.within.shown());
        }
    }

    /// Updates mounted values and cancels capture before geometry changes.
    ///
    /// # Errors
    /// Returns the invalid transform field before applying any changes.
    pub fn try_refresh(&mut self, ctx: Ctx<'_, '_>) -> Result<(), GeometryError> {
        let poses = placements(ctx)?;
        while self.fire_due(ctx.clock.elapsed, false) {}
        self.refresh_placed(ctx, &poses);
        Ok(())
    }

    pub(crate) fn refresh_placed(&mut self, ctx: Ctx<'_, '_>, poses: &Placements) {
        if let Some(presentation) = ctx.presentation {
            presentation.sync_input();
            if self.root.focused_widget().is_some_and(|id| {
                self.read_widget(id, |node: &Node| Some(node.blocked())) == Some(true)
            }) {
                self.root.focus_on(None);
            }
        }
        if self
            .contact_owner()
            .is_some_and(|owner| self.replaces_contact(ctx, owner))
        {
            self.cancel_for_layout();
        }
        let blocks = self.stand_blocks(ctx);
        let scrolled = self.refresh_scrolls(ctx);
        let shown = self.show_values(ctx);
        self.reread_plans(ctx);
        let placed = !poses.is_empty() && self.place_objects(ctx, poses);
        let surfaces = self.open_surfaces(ctx);
        self.sync_outlines();
        let carried = self.carry_ghost();
        self.moved = shown || placed || carried;
        if placed || shown || blocks || surfaces || scrolled {
            self.sync_popovers();
            self.sync_boxes();
            self.sync_menus();
        }
        self.flush_presses();
    }
}

fn hidden(block: &BlockRegistration, ctx: Ctx<'_, '_>) -> bool {
    if block.requires_bool {
        !matches!(
            ctx.read(&block.hidden),
            Some(crate::render::ReadValue::Bool(_))
        )
    } else {
        ctx.flag(Some(&block.hidden))
    }
}

fn mask_changed(node: &CompiledNode, owner: InternId, masks: &BTreeSet<InternId>) -> bool {
    let check = |child| mask_changed(child, owner, masks);
    match node {
        CompiledNode::Module { root, .. } => masked(root, owner, masks, false),
        CompiledNode::Split { children, .. } => children.iter().any(|cell| check(&cell.node)),
        CompiledNode::Optional { child, .. } => check(child),
        CompiledNode::Adaptive { base, steps, .. } => {
            check(base) || steps.iter().any(|(_, step)| check(step))
        }
    }
}

fn masked(node: &ExpandedNode, owner: InternId, masks: &BTreeSet<InternId>, changed: bool) -> bool {
    let check = |child| masked(child, owner, masks, changed);
    match node {
        ExpandedNode::Control { path, .. } => changed && *path == owner,
        ExpandedNode::Object { path, child, .. } => {
            masked(child, owner, masks, changed || masks.contains(path))
        }
        ExpandedNode::Row { children, .. }
        | ExpandedNode::Column { children, .. }
        | ExpandedNode::Stage { children, .. }
        | ExpandedNode::Slot { children, .. } => children.iter().any(check),
        ExpandedNode::Popover {
            anchor, content, ..
        } => check(anchor) || check(content),
        ExpandedNode::Modal { content, .. } => check(content),
        ExpandedNode::Optional { child, .. }
        | ExpandedNode::Placed { child, .. }
        | ExpandedNode::Pressable { child, .. }
        | ExpandedNode::Reveal { child, .. }
        | ExpandedNode::Scroll { child, .. } => check(child),
        ExpandedNode::Adaptive { base, steps, .. } => {
            check(base) || steps.iter().any(|(_, step)| check(step))
        }
    }
}
