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
        CursorShape, Input, PointerInput, PointerPhase,
        masonry::{cursor_icon, pointer_info},
    },
    masonry::{
        retained::{
            node::{Node, admits_pointer},
            picker::{self, HostedEngine, PointerLocation},
            popover::SurfaceKind,
        },
        widgets::{built::Watched, mount::local_point},
    },
    render::Published,
};

impl<Action: std::fmt::Debug + Send + 'static> MasonryRoot<Action> {
    fn bank_pointer(&self, event: &PointerEvent) {
        let Some(point) = press_point(event) else {
            return;
        };
        let open = self
            .popovers
            .iter()
            .any(|p| p.item.state.standing().is_some());
        if open || self.window_owns(point) {
            return;
        }
        for popover in &self.popovers {
            popover.item.state.bank(point);
        }
    }

    pub(crate) fn cancel_contact(&mut self) -> Result<(), MasonryRootError> {
        self.scroll_pointer(PointerInput::cancel_every())?;
        self.cancel_owner()
    }

    pub(in crate::masonry) fn cancel_drag(&mut self) {
        if self.drag.cancel() {
            self.light_zones(None);
            self.carry_ghost();
        }
    }

    pub(in crate::masonry) fn cancel_child(&mut self) -> Result<(), MasonryRootError> {
        if let Some(contact) = self.contact.take() {
            self.reset_pointers = true;
            self.route_pointer(PointerEvent::Cancel(contact.info), None)?;
            self.flush_presses();
        }
        Ok(())
    }

    pub(super) fn cancel_owner(&mut self) -> Result<(), MasonryRootError> {
        if let Some(Contact { info, .. }) = self.contact.take() {
            self.cancelled = Some(info);
            self.reset_pointers = true;
            if self.root.pointer_capture_target().is_some() {
                self.route_root_pointer(PointerEvent::Cancel(info))?;
            } else {
                self.cancel_drag();
                self.double_click = false;
                let captured = self
                    .engines
                    .iter()
                    .filter(|engine| engine.item.captures_pointer());
                for engine in captured {
                    engine.item.retain_visible_input(&[]);
                }
            }
            self.flush_presses();
        }
        Ok(())
    }

    pub(crate) fn claim_layer(&self, at: Pt) -> bool {
        if !self.window_owns(at.into())
            && let Some(hit) = self.picked(at, self.covering_surface(Some(at)))
            && let Some(rec) = self.read_widget(hit, |n: &Node| n.recording.clone())
        {
            rec.claimed.set(true);
            return true;
        }
        false
    }

    pub(crate) fn covering_surface(&self, at: Option<Pt>) -> Option<usize> {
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
        let Some(point) = press_point(event) else {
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
        if self.window_owns(point) || popover.owns_press(&self.root, point, anchor) {
            return Ok(false);
        }
        let page = if matches!(
            popover.state.kind(),
            SurfaceKind::Popover {
                choices: Some(_),
                ..
            }
        ) && let Some(at) = picker::pressed_at(event)
        {
            let picked = self.picked(at, None);
            self.routers(None)
                .iter()
                .find_map(|engine| engine.page_at(at, picked, &popover.routes))
        } else {
            None
        };
        let action = (popover.dismiss)();
        self.root.focus_on(None);
        self.push_action(Box::new(action))?;
        if let Some(page) = page {
            self.push_action(Box::new(page))?;
        }
        Ok(true)
    }

    fn dispatch_pointer(&mut self, event: PointerEvent) -> Result<Handled, MasonryRootError> {
        if self.scroll_event(&event, self.scale)? || Node::rejects_pointer(&self.root, &event) {
            return Ok(Handled::Yes);
        }
        if matches!(event, PointerEvent::Cancel(_)) {
            self.cancel_drag();
        }
        let (window_first, picked) = self.prepare_pointer(&event);
        if self.root.pointer_capture_target().is_some() || window_first {
            return self.route_root_pointer(event);
        }
        let menu = self.engines.iter().any(|e| e.item.has_open_picker());
        if !menu && self.dismisses_popover(&event)? {
            return Ok(Handled::Yes);
        }
        self.bank_pointer(&event);
        self.route_pointer(event, picked)
    }

    pub(in crate::masonry) fn focus_viewport(&mut self, at: Pt, picked: WidgetId) {
        let over = self
            .covering_surface(Some(at))
            .map(|index| &self.popovers[index].item);
        self.racks.press(&self.root, at, over, Some(picked));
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
            self.carry_ghost();
        }
        if let Some(dropped) = dropped {
            self.push_action(Box::new(engine.action(dropped)))?;
        }
        Ok(())
    }

    /// Dispatches one pointer event, including origin banking and layer updates.
    ///
    /// # Errors
    /// Returns [`MasonryRootError`] for an incompatible widget action.
    pub fn handle_pointer_event(
        &mut self,
        event: PointerEvent,
    ) -> Result<Handled, MasonryRootError> {
        if self.suspended() {
            return Ok(Handled::No);
        }
        let info = *pointer_info(&event);
        let pressed = matches!(event, PointerEvent::Down(_));
        let press = (pressed && self.contact.is_none()).then(|| event.clone());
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
        self.flush_presses();
        if pressed {
            if let Some(press) = press {
                self.contact = self.capture(info, press);
            }
            self.arrest_scroll_coasts();
        }
        result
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

    fn observe_pointer(&mut self, event: &PointerEvent, owner: Option<WidgetId>) {
        if let Some(window) = &self.window {
            window
                .pointer
                .set(picker::at(event).map(|at| PointerLocation { at, owner }));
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

    pub(super) fn picked(&self, at: Pt, covered: Option<usize>) -> Option<WidgetId> {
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

    fn prepare_pointer(&mut self, event: &PointerEvent) -> (bool, Option<WidgetId>) {
        if self.has_contact() {
            self.observe_pointer(event, None);
            return (false, None);
        }
        let at = picker::at(event);
        let covered = self.covering_surface(at);
        let window_first = press_point(event).is_some_and(|point| self.window_owns(point));
        let press = picker::pressed_at(event);
        let pick = self.window.is_some() || !self.engines.is_empty() || press.is_some();
        let picked = if window_first || !pick {
            None
        } else {
            at.and_then(|point| self.picked(point, covered))
        };
        self.observe_pointer(event, picked);
        if let Some(point) = press {
            let over = covered.map(|index| &self.popovers[index].item);
            self.racks.press(&self.root, point, over, picked);
        }
        (window_first, picked)
    }

    fn reaches(&self, engine: &HostedEngine, covered: Option<usize>) -> bool {
        covered.is_none_or(|index| self.popovers[index].item.controls.contains(&engine.owner()))
    }

    fn releases_contact(&self, event: &PointerEvent) -> bool {
        matches!(event, PointerEvent::Up(_))
            && self
                .contact
                .as_ref()
                .is_some_and(|contact| contact.info.pointer_id == pointer_info(event).pointer_id)
            && self.has_contact()
    }

    pub(in crate::masonry) fn finish_release(&mut self, releasing: bool) {
        if releasing && !self.has_contact() {
            self.contact = None;
        }
    }
}

impl<Action: std::fmt::Debug + Send + 'static> MasonryRoot<Action> {
    /// Routes captured input to its owner and other input in reverse paint order.
    fn route_engines(
        &mut self,
        event: &PointerEvent,
        picked: Option<WidgetId>,
    ) -> Result<bool, MasonryRootError> {
        let Some((input, at)) = picker::pointing(event, &mut self.double_click, self.scale) else {
            return Ok(false);
        };
        let covered = self.covering_surface(at);
        let held = self.has_contact();
        for engine in self.routers(covered) {
            if held && !engine.captures_pointer() {
                continue;
            }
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
            if self.route_engine(&engine, input, target_point, picked, crossing)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn handle_picker_press(
        &mut self,
        pointer: PointerInput,
    ) -> Result<Handled, MasonryRootError> {
        if self.root.pointer_capture_target().is_some() {
            return Ok(Handled::No);
        }
        let covered = self.covering_surface(pointer.at);
        let Some(engine) = self
            .routers(covered)
            .into_iter()
            .next()
            .filter(|engine| engine.has_open_picker())
        else {
            return Ok(Handled::No);
        };
        let captured =
            self.route_engine(&engine, Input::Pointer(pointer), pointer.at, None, None)?;
        self.sync()?;
        Ok(if captured { Handled::Yes } else { Handled::No })
    }

    fn route_engine(
        &mut self,
        engine: &HostedEngine,
        input: Input<'_>,
        at: Option<Pt>,
        picked: Option<WidgetId>,
        crossing: Option<WidgetId>,
    ) -> Result<bool, MasonryRootError> {
        let held = engine.captures_pointer();
        let routed = engine.route(input, at, picked, crossing);
        for node in &routed.repaint {
            self.root.edit_widget(*node, Node::invalidate);
        }
        let pressed = matches!(input, Input::Pointer(p) if p.phase == PointerPhase::Down);
        if pressed {
            self.sync_picker_focus(engine.owner(), routed.focused);
        }
        let captured = routed.outcome.is_captured();
        if let Some(action) = routed.outcome.value() {
            self.push_action(Box::new(action))?;
        }
        if let Some(event) = routed.drag {
            self.follow_drag(engine, &event)?;
        }
        if pressed && (captured || held) {
            self.leave_focus(engine.owner());
        }
        Ok(captured || held)
    }

    fn route_pointer(
        &mut self,
        event: PointerEvent,
        picked: Option<WidgetId>,
    ) -> Result<Handled, MasonryRootError> {
        if self.engines.is_empty() {
            return self.route_root_pointer(event);
        }
        let at = picker::at(&event);
        let releasing = self.releases_contact(&event);
        let handled = if self.route_engines(&event, picked)? {
            self.finish_release(releasing);
            self.sync()?;
            Handled::Yes
        } else {
            self.route_root_pointer(event)?
        };
        if let Some(point) = at
            && !self.has_contact()
        {
            self.show_cursor(point);
        }
        Ok(handled)
    }

    fn route_root_pointer(&mut self, event: PointerEvent) -> Result<Handled, MasonryRootError> {
        let releasing = self.releases_contact(&event);
        let handled = self.root.handle_pointer_event(event);
        self.finish_release(releasing);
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
}

impl<Action: std::fmt::Debug + Send + 'static> MasonryRoot<Action> {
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

    pub(in crate::masonry) fn window_owns(&self, point: Point) -> bool {
        let Some(layer) = self.window.as_ref().and_then(|window| window.layer) else {
            return false;
        };
        self.root
            .get_widget(layer)
            .and_then(|layer| layer.find_widget_under_pointer(point))
            .is_some()
    }
}

fn press_point(event: &PointerEvent) -> Option<Point> {
    let PointerEvent::Down(button) = event else {
        return None;
    };
    let position = button.state.logical_position();
    Some(Point::new(position.x, position.y))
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
