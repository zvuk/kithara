use std::rc::Rc;

use masonry::{
    app::RenderRootSignal,
    core::{Handled, PointerEvent, Widget, WidgetId, WidgetRef},
    kurbo::Point,
};

use super::{MasonryRoot, MasonryRootError, geometry::Contact};
use crate::{
    draw::Pt,
    interact::{
        CursorShape,
        masonry::{cursor_icon, pointer_info},
    },
    masonry::{
        retained::{
            node::{Node, admits_pointer},
            picker::{self, HostedEngine, PointerLocation},
            popover::SurfaceKind,
        },
        widgets::{built::Watched, mount::local_point, window_layer::WindowLayer},
    },
    render::Published,
};

impl<Action> MasonryRoot<Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    fn bank_pointer(&self, event: &PointerEvent) {
        let PointerEvent::Down(button) = event else {
            return;
        };
        if self
            .popovers
            .iter()
            .any(|popover| popover.item.state.standing().is_some())
        {
            return;
        }
        let position = button.state.logical_position();
        let point = Point::new(position.x, position.y);
        if self.window_owns(point) {
            return;
        }
        for popover in &self.popovers {
            popover.item.state.bank(point);
        }
    }

    pub(super) fn cancel_contact(&mut self) -> Result<(), MasonryRootError> {
        if let Some(Contact { info, .. }) = self.contact.take() {
            self.cancelled = Some(info);
            self.reset_pointers = true;
            self.dispatch_pointer(PointerEvent::Cancel(info))?;
        }
        Ok(())
    }

    fn covering_surface(&self, at: Option<Pt>) -> Option<usize> {
        let at = at?;
        let point = Point::new(at.x.into(), at.y.into());
        self.popovers.iter().rposition(|popover| {
            let state = &popover.item.state;
            state.standing().is_some()
                && match state.kind() {
                    SurfaceKind::Popover { .. } => state.surface().contains(point),
                    SurfaceKind::Modal => true,
                }
        })
    }

    fn dismisses_popover(&mut self, event: &PointerEvent) -> Result<bool, MasonryRootError> {
        let PointerEvent::Down(button) = event else {
            return Ok(false);
        };
        let Some((popover, anchor)) = self
            .popovers
            .iter()
            .rev()
            .find_map(|p| p.item.state.standing().map(|anchor| (&p.item, anchor)))
        else {
            return Ok(false);
        };
        if matches!(popover.state.kind(), SurfaceKind::Modal) {
            return Ok(false);
        }
        let position = button.state.logical_position();
        let point = Point::new(position.x, position.y);
        if self.window_owns(point) || popover.owns_press(&self.root, point, anchor) {
            return Ok(false);
        }
        let action = (popover.dismiss)();
        self.root.focus_on(None);
        self.push_action(Box::new(action))?;
        Ok(true)
    }

    fn dispatch_pointer(&mut self, event: PointerEvent) -> Result<Handled, MasonryRootError> {
        self.observe_pointer(&event);
        if let Some(at) = picker::pressed_at(&event) {
            let over = self
                .covering_surface(Some(at))
                .map(|index| &self.popovers[index].item);
            self.racks.press(&self.root, at, over);
        }
        if self.root.pointer_capture_target().is_some() || self.window_answers_first(&event) {
            return self.route_root_pointer(event);
        }
        let menu = self
            .engines
            .iter()
            .any(|engine| engine.item.has_open_picker());
        if !menu && self.dismisses_popover(&event)? {
            return Ok(Handled::Yes);
        }
        self.bank_pointer(&event);
        let at = picker::at(&event);
        let handled = if !self.engines.is_empty() && self.route_engines(&event)? {
            self.sync()?;
            Handled::Yes
        } else {
            self.route_root_pointer(event)?
        };
        if let Some(point) = at
            && !self.engines.is_empty()
            && !self.has_contact()
        {
            self.show_cursor(point);
        }
        Ok(handled)
    }

    fn follow_drag(
        &mut self,
        engine: &HostedEngine,
        event: &Published,
    ) -> Result<(), MasonryRootError> {
        if !self.window.as_ref().is_some_and(|window| window.drops) {
            return Ok(());
        }
        let hovered = self.drag.hovered().map(str::to_owned);
        let label = self.drag.label().map(str::to_owned);
        let engines = &self.engines;
        let dropped = self.drag.follow(event, |table, index| {
            engines
                .iter()
                .find_map(|engine| engine.item.carried(table, index))
        });
        if self.drag.hovered() != hovered.as_deref() {
            let hovered = self.drag.hovered().map(str::to_owned);
            self.light_zones(hovered.as_deref());
        }
        if self.drag.label() != label.as_deref() {
            let label = self.drag.label().map(str::to_owned);
            self.show_carried(label.as_deref());
        }
        if let Some(dropped) = dropped {
            self.push_action(Box::new(engine.action(dropped)))?;
        }
        Ok(())
    }

    /// Dispatches one pointer event, including origin banking and layer updates.
    ///
    /// # Errors
    ///
    /// Returns [`MasonryRootError`] when a widget violates the typed action contract.
    pub fn handle_pointer_event(
        &mut self,
        event: PointerEvent,
    ) -> Result<Handled, MasonryRootError> {
        if self.suspended() {
            return Ok(Handled::No);
        }
        let info = *pointer_info(&event);
        let pressed = matches!(event, PointerEvent::Down(_));
        if self
            .cancelled
            .is_some_and(|lost| lost.pointer_id == info.pointer_id)
        {
            if pressed {
                self.cancelled = None;
            } else if matches!(event, PointerEvent::Up(_) | PointerEvent::Cancel(_)) {
                self.cancelled = None;
                return Ok(Handled::No);
            }
        }
        let result = self.dispatch_pointer(event);
        if !self.has_contact() {
            self.contact = None;
        } else if pressed && self.contact.is_none() {
            self.contact = self.capture(info);
        }
        result
    }

    fn has_contact(&self) -> bool {
        self.root.pointer_capture_target().is_some()
            || self
                .engines
                .iter()
                .any(|entry| entry.item.captures_pointer())
    }

    fn leave_focus(&mut self, owner: WidgetId) {
        if self
            .root
            .focused_widget()
            .is_some_and(|focused| focused != owner)
        {
            self.root.focus_on(None);
        }
    }

    pub(crate) fn light_zones(&mut self, hovered: Option<&str>) {
        for watched in &self.watched {
            let Watched::Zone { id, path } = &watched.item else {
                continue;
            };
            let on = hovered == Some(path.as_str());
            self.root.edit_widget(*id, |mut widget| {
                let mut node = widget.downcast::<Node>();
                if node.widget.light(on) {
                    node.ctx.request_render();
                }
            });
        }
    }

    fn observe_pointer(&mut self, event: &PointerEvent) {
        if let Some(window) = &self.window {
            let at = picker::at(event);
            window.pointer.set(at.map(|at| PointerLocation {
                at,
                owner: self.picked(at, self.covering_surface(Some(at))),
            }));
            if window.carrying
                && matches!(
                    event,
                    PointerEvent::Move(_) | PointerEvent::Leave(_) | PointerEvent::Cancel(_)
                )
                && let Some(layer) = window.layer
            {
                self.root.edit_widget(layer, |mut layer| {
                    layer.ctx.request_paint_only();
                });
            }
        }
    }

    fn picked(&self, at: Pt, covered: Option<usize>) -> Option<WidgetId> {
        let point = Point::new(at.x.into(), at.y.into());
        if let Some(index) = covered {
            let surface = &self.popovers[index].item;
            let layer = self.root.get_widget(surface.layer)?;
            let hit = layer.find_widget_under_pointer(point)?.ctx().widget_id();
            if hit != surface.layer || matches!(surface.state.kind(), SurfaceKind::Modal) {
                return Some(hit);
            }
        }
        self.root
            .get_layer_root(0)
            .find_widget_under_pointer(point)
            .map(|node| node.ctx().widget_id())
    }

    fn reaches(&self, engine: &HostedEngine, covered: Option<usize>) -> bool {
        covered.is_none_or(|index| self.popovers[index].item.controls.contains(&engine.owner()))
    }

    /// Routes topmost-first and reports whether a router took the event outright.
    /// An existing or newly taken pointer capture ends the walk, including its release
    /// event, so a double click ending a drag reaches the dragged control. A router
    /// that only observes leaves the event for lower routers and the tree, allowing
    /// the destination module to observe a carried item above it.
    fn route_engines(&mut self, event: &PointerEvent) -> Result<bool, MasonryRootError> {
        let Some((input, at)) = picker::pointing(event, &mut self.double_click, self.scale) else {
            return Ok(false);
        };
        let covered = self.covering_surface(at);
        let held = self.has_contact();
        let picked = if held {
            None
        } else {
            at.and_then(|point| self.picked(point, covered))
        };
        for engine in self.routers(covered) {
            if held && !engine.captures_pointer() {
                continue;
            }
            let owner = engine.owner();
            let held = engine.captures_pointer();
            if engine.defers_press(event, at, picked) {
                return Ok(false);
            }
            let target_point = at.filter(|_| self.reaches(&engine, covered));
            let crossing = target_point.and_then(|point| {
                let zone = picker::crossing_node(&engine)?;
                let layer = match covered {
                    Some(index) => self.root.get_widget(self.popovers[index].item.layer),
                    None => Some(self.root.get_layer_root(0)),
                }?;
                contains_zone(layer, zone, Point::new(point.x.into(), point.y.into()))
                    .then_some(zone)
            });
            let routed = engine.route(input, target_point, picked, crossing);
            for node in &routed.repaint {
                self.root.edit_widget(*node, Node::invalidate);
            }
            if matches!(event, PointerEvent::Down(_)) {
                self.sync_picker_focus(owner, routed.focused);
            }
            let captured = routed.outcome.is_captured();
            if let Some(action) = routed.outcome.value() {
                self.push_action(Box::new(action))?;
            }
            if let Some(event) = routed.drag {
                self.follow_drag(&engine, &event)?;
            }
            if captured || held {
                if matches!(event, PointerEvent::Down(_)) {
                    self.leave_focus(owner);
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn route_root_pointer(&mut self, event: PointerEvent) -> Result<Handled, MasonryRootError> {
        let handled = self.root.handle_pointer_event(event);
        self.sync_popovers();
        self.sync()?;
        Ok(handled)
    }

    fn routers(&self, covered: Option<usize>) -> Vec<Rc<HostedEngine>> {
        let mut routers: Vec<_> = self
            .engines
            .iter()
            .rev()
            .filter(|engine| engine.within.shown())
            .map(|engine| Rc::clone(&engine.item))
            .filter(|engine| engine.captures_pointer() || self.reaches(engine, covered))
            .collect();
        if let Some(index) = routers
            .iter()
            .position(|engine| engine.captures_pointer())
            .or_else(|| routers.iter().position(|engine| engine.has_open_picker()))
        {
            routers[..=index].rotate_right(1);
        }
        routers
    }

    fn show_carried(&mut self, label: Option<&str>) {
        let Some(window) = &mut self.window else {
            return;
        };
        let Some(layer) = window.layer else {
            return;
        };
        window.carrying = label.is_some();
        self.root.edit_widget(layer, |mut widget| {
            let mut window = widget.downcast::<WindowLayer>();
            if window.widget.carry(label) {
                window.ctx.request_paint_only();
            }
        });
    }

    fn show_cursor(&mut self, point: Pt) {
        let covered = self.covering_surface(Some(point));
        let picked = self.picked(point, covered);
        let shape = self
            .routers(covered)
            .into_iter()
            .map(|engine| engine.cursor(point, picked))
            .find(|shape| *shape != CursorShape::None);
        if let Some(shape) = shape {
            self.platform
                .push(RenderRootSignal::SetCursor(cursor_icon(shape)));
        }
    }

    fn sync_picker_focus(&mut self, owner: WidgetId, focused: bool) {
        if focused && self.root.focused_widget() == Some(owner) {
            self.root.edit_widget(owner, Node::close_entry);
        } else if focused {
            self.root.focus_on(Some(owner));
            self.root
                .edit_widget(owner, |mut widget| widget.ctx.request_compose());
        } else if self.root.focused_widget() == Some(owner) {
            self.root.focus_on(None);
        }
    }

    pub(crate) fn take_pointer_reset(&mut self) -> bool {
        std::mem::take(&mut self.reset_pointers)
    }

    fn window_answers_first(&self, event: &PointerEvent) -> bool {
        let PointerEvent::Down(button) = event else {
            return false;
        };
        let position = button.state.logical_position();
        self.window_owns(Point::new(position.x, position.y))
    }

    fn window_owns(&self, point: Point) -> bool {
        let Some(layer) = self.window.as_ref().and_then(|window| window.layer) else {
            return false;
        };
        self.root
            .get_widget(layer)
            .and_then(|layer| layer.find_widget_under_pointer(point))
            .is_some()
    }
}

fn contains_zone(widget: WidgetRef<'_, dyn Widget>, target: WidgetId, pos: Point) -> bool {
    let ctx = widget.ctx();
    if ctx.is_stashed() || !ctx.bounding_rect().contains(pos) {
        return false;
    }
    if let Some(node) = widget.downcast::<Node>()
        && !admits_pointer(node.inner(), ctx, pos)
    {
        return false;
    }
    let Some(local) = local_point(ctx.window_transform(), pos) else {
        return false;
    };
    let local_pos = Point::new(local.x.into(), local.y.into());
    if ctx
        .clip_path()
        .is_some_and(|clip| !clip.contains(local_pos))
    {
        return false;
    }
    if widget.id() == target {
        return ctx.size().to_rect().contains(local_pos);
    }
    widget
        .children()
        .into_iter()
        .any(|child| contains_zone(child, target, pos))
}
