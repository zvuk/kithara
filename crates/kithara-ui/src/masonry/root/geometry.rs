use kithara_platform::sync::Arc;
use masonry::{
    accesskit::ActionRequest,
    core::{Handled, PointerEvent, WidgetId, WindowEvent},
    dpi::PhysicalSize,
    kurbo::{Affine, Rect as MasonryRect, Size},
    ui_events::pointer::PointerInfo,
};

use super::{MasonryRoot, MasonryRootError};
use crate::{
    interact::{PointerId, PressState, masonry::masonry_pointer_id},
    layout::{GeometryError, Insets},
    masonry::{
        retained::{MasonryState, node::Node, picker},
        scroll::AlignedWindow,
        widgets::{built::Within, mount::Design},
    },
    module::BoundPress,
    render::presentation::Recording,
};

pub(super) struct Contact {
    pub(super) info: PointerInfo,
    press: PointerEvent,
    owner: WidgetId,
    map: Affine,
    size: Size,
}

impl<Action> MasonryRoot<Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    pub(super) fn anchor_box(&self, anchor: WidgetId) -> Option<MasonryRect> {
        let widget = self.root.get_widget(anchor)?;
        let ctx = widget.ctx();
        (!ctx.is_stashed()).then(|| {
            ctx.window_transform()
                .transform_rect_bbox(ctx.size().to_rect())
        })
    }

    pub(super) fn capture(&self, info: PointerInfo, press: PointerEvent) -> Option<Contact> {
        let owner = self.root.pointer_capture_target().or_else(|| {
            self.engines
                .iter()
                .find_map(|engine| engine.item.captured_node())
        })?;
        let widget = self.root.get_widget(owner)?;
        let ctx = widget.ctx();
        Some(Contact {
            info,
            press,
            owner,
            map: ctx.window_transform(),
            size: ctx.size(),
        })
    }

    pub(in crate::masonry) fn contact_owner(&self) -> Option<WidgetId> {
        self.contact.as_ref().map(|contact| contact.owner)
    }

    pub(crate) fn design(&self) -> Option<Design> {
        self.root
            .get_layer_root(0)
            .downcast::<Node>()?
            .inner()
            .design()
    }

    pub(crate) fn forward_window_event(
        &mut self,
        event: WindowEvent,
    ) -> Result<Handled, MasonryRootError> {
        let handled = self.root.handle_window_event(event);
        self.sync_popovers();
        self.sync()?;
        Ok(handled)
    }

    pub(crate) fn handle_access_event(
        &mut self,
        request: ActionRequest,
    ) -> Result<(), MasonryRootError> {
        if let Some(target) = self.boxes.iter().find(|item| item.node == request.target)
            && !target.shown().is_zero_area()
            && !self.surface_shuts_out(Some(target.node), true)
        {
            self.root.handle_access_event(request);
            self.sync_popovers();
            self.sync()?;
        }
        Ok(())
    }

    /// Dispatches a window event and reflows positioned layers after resize.
    /// Each animation interval starts at the preceding frame. Refresh and
    /// input timestamps inside that interval do not extend it.
    ///
    /// # Errors
    ///
    /// Returns [`MasonryRootError`] when a widget violates the typed action contract.
    pub fn handle_window_event(&mut self, event: WindowEvent) -> Result<Handled, MasonryRootError> {
        if let WindowEvent::AnimFrame(elapsed) = &event {
            self.frame_time = self.frame_time.saturating_add(*elapsed);
            while self.fire_due(self.frame_time, true) {}
            self.scroll_frame(*elapsed, true)?;
        }
        match event {
            WindowEvent::Rescale(scale) => self.resize(self.root.size(), scale),
            WindowEvent::Resize(size) => self.resize(size, self.scale),
            other => self.forward_window_event(other),
        }
    }

    fn handoff(
        &mut self,
        next: &mut Self,
        states: (&MasonryState, &MasonryState),
    ) -> Option<Contact> {
        let c = self.contact.as_ref()?;
        if self.root.pointer_capture_target().is_some() {
            let at = picker::pressed_at(&c.press)?;
            let id = states.0.replacement_id(c.owner, states.1, &next.root)?;
            let widget = next.root.get_widget(id)?;
            if widget.ctx().window_transform() != c.map
                || widget.ctx().size() != c.size
                || next.picked(at, next.covering_surface(Some(at))) != Some(id)
                || !self.root.edit_widget(c.owner, |mut a| {
                    next.root.edit_widget(id, |mut b| {
                        b.downcast::<Node>()
                            .widget
                            .inherit(a.downcast::<Node>().widget)
                    })
                })
            {
                return None;
            }
            next.root.handle_pointer_event(c.press.clone());
        } else if !self.engines.iter().any(|old| {
            old.item.captures_pointer()
                && next.engines.iter().any(|new| {
                    new.within.shown()
                        && picker::inherit_capture(&new.item, &old.item, |held, target| {
                            self.slots(held) == next.slots(target)
                        })
                })
        }) {
            return None;
        }
        next.capture(c.info, c.press.clone())
    }

    pub(in crate::masonry) fn enclosing(
        &self,
        id: WidgetId,
    ) -> impl Iterator<Item = &AlignedWindow> {
        self.aligned.iter().filter(move |w| {
            self.root
                .get_widget(w.target.node)
                .is_some_and(|node| node.find_widget_by_id(id).is_some())
        })
    }

    pub(in crate::masonry) fn has_contact(&self) -> bool {
        self.root.pointer_capture_target().is_some()
            || self
                .engines
                .iter()
                .any(|entry| entry.item.captures_pointer())
    }

    pub(in crate::masonry) fn owns_contact(&self, id: PointerId) -> bool {
        self.contact
            .as_ref()
            .is_some_and(|contact| contact.info.pointer_id == masonry_pointer_id(id))
    }

    fn refit(
        &mut self,
        size: PhysicalSize<u32>,
        scale: f64,
        reserved: Insets,
    ) -> Result<(), MasonryRootError> {
        let Some(mut design) = self.design() else {
            if size != self.root.size() || self.scale != scale {
                self.cancel_contact()?;
            }
            return Ok(());
        };
        let next = design
            .viewport
            .fit_surface((size.width, size.height), scale, reserved)?;
        if design.fit == next && self.scale == scale {
            return Ok(());
        }
        self.cancel_contact()?;
        self.reset_pointers |= design.fit.is_some() && next.is_none();
        design.fit = next;
        self.root.edit_base_layer(|mut base| {
            let mut node = base.downcast::<Node>();
            node.widget.set_design(design);
            node.ctx.request_layout();
        });
        Ok(())
    }

    pub(crate) fn replace_with(
        &mut self,
        mut next: Self,
        transition: Option<(&MasonryState, &MasonryState)>,
    ) -> Result<(), MasonryRootError> {
        type TapOwner = (Vec<(String, u64)>, String, Option<Recording>);
        next.set_insets(self.reserved, Insets::default())?;
        let mut taps: Vec<(TapOwner, BoundPress, PressState)> = Vec::new();
        picker::visit_taps(&self.engines, true, |target, timer| {
            let path = target.plan.path().to_owned();
            let owner = (self.slots(target), path, target.recording.clone());
            let state = std::mem::take(&mut timer.state);
            taps.push((owner, Arc::clone(&timer.policy), state));
        });
        for index in 0..self.aligned.len() {
            let old = &self.aligned[index];
            let Some(id) = old.view.borrow().contact() else {
                continue;
            };
            if transition.is_none()
                || !next.aligned.iter().any(|new| {
                    new.path == old.path
                        && next.scroll_active(new)
                        && new.view.borrow_mut().inherit_contact(&old.view.borrow())
                })
            {
                self.scroll_pointer(crate::interact::PointerInput {
                    id,
                    ..crate::interact::PointerInput::cancel_every()
                })?;
                if self.owns_contact(id) {
                    self.cancel_owner()?;
                }
            }
        }
        next.contact = transition.and_then(|states| self.handoff(&mut next, states));
        self.retire_presses();
        if next.contact.is_none() {
            self.cancel_owner()?;
        }
        if !taps.is_empty() {
            picker::visit_taps(&next.engines, false, |target, timer| {
                if let Some(i) = taps.iter().position(|((slots, path, layer), policy, _)| {
                    Arc::ptr_eq(policy, &timer.policy)
                        && path == target.plan.path()
                        && *slots == next.slots(target)
                        && Recording::same_owner(layer.as_ref(), target.recording.as_ref())
                }) {
                    timer.state = taps.swap_remove(i).2;
                }
            });
        }
        next.cancelled = self.cancelled;
        next.reset_pointers |= self.reset_pointers;
        next.actions.append(&mut self.actions);
        next.tell_modifiers(self.modifiers());
        *self = next;
        Ok(())
    }

    pub(crate) fn resize(
        &mut self,
        size: PhysicalSize<u32>,
        scale: f64,
    ) -> Result<Handled, MasonryRootError> {
        GeometryError::scale(scale)?;
        self.refit(size, scale, self.reserved)?;
        if self.scale != scale {
            self.scale = scale;
            self.root.handle_window_event(WindowEvent::Rescale(scale));
        }
        self.forward_window_event(WindowEvent::Resize(size))
    }

    fn rows_moved(&self, contact: &Contact, map: Affine) -> bool {
        let before = contact.map.as_coeffs();
        let after = map.as_coeffs();
        before[..5] == after[..5]
            && self.boxes.iter().any(|area| {
                self.root.get_widget(area.node).is_some_and(|widget| {
                    widget
                        .downcast::<Node>()
                        .is_some_and(|node| node.is_section_rows())
                        && widget.find_widget_by_id(contact.owner).is_some()
                })
            })
    }

    /// Updates host occlusion in logical points.
    ///
    /// # Errors
    /// Reports invalid insets or an invalid action during cancellation.
    pub fn set_insets(
        &mut self,
        safe_area: Insets,
        keyboard: Insets,
    ) -> Result<(), MasonryRootError> {
        let reserved = safe_area.reserved(keyboard)?;
        self.refit(self.root.size(), self.scale, reserved)?;
        self.reserved = reserved;
        self.sync_popovers();
        self.sync()
    }

    fn slots(&self, target: &picker::EngineTarget) -> Vec<(String, u64)> {
        self.enclosing(target.stood.node)
            .filter_map(|w| w.view.borrow().slot_identity(target.plan.path()))
            .collect()
    }

    pub(crate) fn suspended(&self) -> bool {
        self.design().is_some_and(|design| design.fit.is_none())
    }

    /// Refreshes engine bounds after Masonry moves a subtree without a widget callback.
    pub(super) fn sync_boxes(&mut self) {
        if self.contact.is_some() && !self.has_contact() {
            self.contact = None;
            self.reset_pointers = true;
        }
        if self.contact.as_ref().is_some_and(|contact| {
            self.root.get_widget(contact.owner).is_none_or(|widget| {
                let ctx = widget.ctx();
                ctx.is_stashed()
                    || ctx.size() != contact.size
                    || (ctx.window_transform() != contact.map
                        && !self.rows_moved(contact, ctx.window_transform()))
            })
        }) {
            self.cancel_for_layout();
        }
        let focused = self.root.focused_widget();
        let mut pair = None;
        let mut visibility = false;
        let mut changed = false;
        for stood in &self.boxes {
            let Some(widget) = self
                .root
                .get_widget(stood.node)
                .filter(|widget| !widget.ctx().is_stashed())
            else {
                visibility |= stood.area.replace(MasonryRect::ZERO) != MasonryRect::ZERO;
                stood.local.set(MasonryRect::ZERO);
                continue;
            };
            let ctx = widget.ctx();
            let map = ctx.window_transform();
            let local = ctx.size().to_rect();
            changed |= stood.map.replace(map) != map;
            changed |= stood.local.replace(local) != local;
            let area = map.transform_rect_bbox(local);
            visibility |=
                (stood.area.replace(area) == MasonryRect::ZERO) != (area == MasonryRect::ZERO);
            if focused == Some(stood.node)
                && let Some(node) = widget.downcast::<Node>()
                && node.axes().is_some()
            {
                pair = Some(stood);
            }
        }
        if pair.is_some_and(|pad| pad.shown().is_zero_area()) {
            self.root.focus_on(None);
        }
        if visibility {
            self.stand_engines();
        }
        if changed
            && let Some(owner) = self.root.focused_widget()
            && self.editing_text()
        {
            self.root
                .edit_widget(owner, |mut widget| widget.ctx.request_compose());
        }
    }

    /// Hangs every surface on where its anchor stands now. A surface whose
    /// anchor moved, for example in a rack that scrolled, is placed again.
    pub(in crate::masonry) fn sync_popovers(&mut self) {
        let mut opened = false;
        for Within { item: surface, .. } in &self.popovers {
            let was_visible = surface.state.standing().is_some();
            let moved = surface.state.set_anchor(self.anchor_box(surface.anchor));
            let visible = surface.state.standing().is_some();
            opened |= !was_visible && visible;
            if moved && self.root.has_widget(surface.layer) {
                self.root.edit_widget(surface.layer, |mut layer| {
                    if was_visible != visible {
                        layer.ctx.request_layout();
                    } else {
                        layer.ctx.request_compose();
                    }
                });
            }
        }
        if opened {
            self.sync_surface_input(opened);
        }
    }
}
