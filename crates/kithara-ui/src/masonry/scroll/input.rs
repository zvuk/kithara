use masonry::{
    core::{PointerEvent, Widget, WidgetId, WidgetRef},
    kurbo::Point,
};
use num_traits::cast::AsPrimitive;

use crate::{
    draw::Pt,
    interact::{Input, PointerInput, PointerPhase},
    masonry::retained::{MasonryRoot, MasonryRootError, node::Node, picker},
};

fn slot_contains(widget: WidgetRef<'_, dyn Widget>, target: WidgetId) -> bool {
    if widget.id() == target {
        return true;
    }
    widget.children().into_iter().any(|child| {
        child
            .downcast::<Node>()
            .is_some_and(|node| node.axes().is_none() && !node.accepts_pointer_interaction())
            && slot_contains(child, target)
    })
}

impl<Action> MasonryRoot<Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    fn leave_to_child(&self, index: usize, pointer: PointerInput) -> bool {
        if pointer.presses_primary() {
            return true;
        }
        if matches!(
            pointer.phase,
            PointerPhase::Move | PointerPhase::MoveLongPress
        ) {
            let mut view = self.aligned[index].view.borrow_mut();
            if !self.owns_contact(pointer.id)
                || !view
                    .watched()
                    .is_some_and(|path| self.engines.iter().any(|e| e.item.pending_press(path)))
            {
                view.stop_watching();
                return true;
            }
        }
        false
    }

    fn scroll_at(&self, at: Pt) -> Option<(usize, Option<String>)> {
        let target = self.scroll_target(at)?;
        self.aligned.iter().enumerate().find_map(|(index, item)| {
            if !item.target.shows(at) {
                return None;
            }
            if item.target.node == target {
                return Some((index, None));
            }
            let child = self
                .root
                .get_widget(item.target.node)?
                .find_widget_by_id(target)?;
            let view = item.view.borrow();
            if view.dragging() || self.captured_in(item.target.node) {
                return Some((index, None));
            }
            if child
                .downcast::<Node>()
                .is_some_and(|node| node.axes().is_some())
            {
                return None;
            }
            let anchor = view.slot(|path| {
                item.state.widget_ids(path).into_iter().any(|id| {
                    self.root
                        .get_widget(id)
                        .is_some_and(|widget| slot_contains(widget, target))
                })
            })?;
            Some((index, Some(anchor)))
        })
    }

    pub(in crate::masonry) fn scroll_event(
        &mut self,
        event: &PointerEvent,
        scale: f64,
    ) -> Result<bool, MasonryRootError> {
        if matches!(event, PointerEvent::Scroll(_))
            && let Some(at) = picker::at(event)
            && self
                .engines
                .iter()
                .any(|e| e.within.shown() && e.item.picker_at(at))
        {
            return Ok(true);
        }
        if self.aligned.is_empty() {
            return Ok(false);
        }
        match picker::pointing(event, &mut false, scale) {
            Some((Input::Pointer(pointer), _)) => self.scroll_pointer(pointer),
            Some((input @ Input::Wheel(_), Some(at))) if !self.has_contact() => {
                let Some((index, _)) = self.scroll_at(at) else {
                    return Ok(false);
                };
                let taken = self.scroll_input(index, input, None)?;
                if taken {
                    self.sync()?;
                }
                Ok(taken)
            }
            _ => Ok(false),
        }
    }

    fn scroll_input(
        &mut self,
        index: usize,
        input: Input<'_>,
        slot: Option<String>,
    ) -> Result<bool, MasonryRootError> {
        let item = &self.aligned[index];
        let input = match input {
            Input::Pointer(mut pointer) => {
                if let Some(at) = pointer.at
                    && let Some(viewport) = self.root.get_widget(item.target.node)
                {
                    let local = viewport.ctx().window_transform().inverse()
                        * Point::new(at.x.into(), at.y.into());
                    pointer.at = Some(Pt {
                        x: local.x.as_(),
                        y: local.y.as_(),
                    });
                }
                Input::Pointer(pointer)
            }
            other => other,
        };
        let mut view = item.view.borrow_mut();
        let before = view.position();
        let watching = view.watched().is_some();
        let outcome = match (input, slot) {
            (Input::Pointer(pointer), Some(path))
                if item.state.widget_ids(&path).into_iter().any(|id| {
                    self.engines
                        .iter()
                        .any(|e| e.within.shown() && e.item.timed_slot(&path, id))
                }) =>
            {
                view.watch_child(pointer, path)
            }
            (_, slot) => view.snap_input(input, slot),
        };
        let moved = before != view.position();
        let takeover = watching && view.dragging();
        drop(view);
        let captured = outcome.is_captured();
        if takeover {
            self.cancel_child()?;
        }
        if moved || outcome.has_value() {
            self.scroll_update(index, outcome.value())?;
        }
        Ok(captured)
    }

    pub(in crate::masonry) fn scroll_key(
        &mut self,
        id: WidgetId,
        input: Input<'_>,
    ) -> Result<bool, MasonryRootError> {
        let Some(index) = self.aligned.iter().position(|item| item.target.node == id) else {
            return Ok(false);
        };
        if self.captured_in(id) {
            return Ok(true);
        }
        self.scroll_input(index, input, None)
    }

    pub(super) fn captured_in(&self, id: WidgetId) -> bool {
        self.root
            .pointer_capture_target()
            .or_else(|| self.contact_owner())
            .is_some_and(|owner| {
                self.root
                    .get_widget(id)
                    .is_some_and(|viewport| viewport.find_widget_by_id(owner).is_some())
            })
    }

    pub(crate) fn scroll_pointer(
        &mut self,
        pointer: PointerInput,
    ) -> Result<bool, MasonryRootError> {
        if self.aligned.is_empty() {
            return Ok(false);
        }
        if pointer.id == PointerInput::cancel_every().id {
            return self.cancel_scroll_contacts(pointer);
        }
        let mut hidden = None;
        let owner = self.aligned.iter().enumerate().find_map(|(index, item)| {
            if !item.view.borrow().has_contact(pointer.id) {
                return None;
            }
            if self.scroll_active(item) {
                return Some(index);
            }
            hidden = Some(index);
            None
        });
        if owner.is_none()
            && let Some(index) = hidden
        {
            let cancel = PointerInput {
                id: pointer.id,
                ..PointerInput::cancel_every()
            };
            self.scroll_input(index, Input::Pointer(cancel), None)?;
            self.sync()?;
            if !pointer.presses_primary() {
                return Ok(true);
            }
        }
        self.dispatch_scroll_pointer(pointer, owner)
    }

    fn scroll_target(&self, at: Pt) -> Option<WidgetId> {
        let point = Point::new(at.x.into(), at.y.into());
        if self.window_owns(point) {
            return None;
        }
        let layer = if let Some(index) = self.covering_surface(Some(at)) {
            self.root.get_widget(self.popovers[index].item.layer)?
        } else {
            if self
                .popovers
                .iter()
                .any(|surface| surface.item.state.standing().is_some())
            {
                return None;
            }
            self.root.get_layer_root(0)
        };
        Some(layer.find_widget_under_pointer(point)?.id())
    }

    fn cancel_scroll_contacts(&mut self, pointer: PointerInput) -> Result<bool, MasonryRootError> {
        for index in 0..self.aligned.len() {
            let owner = self.aligned[index].view.borrow().contact();
            if let Some(id) = owner {
                self.scroll_input(index, Input::Pointer(PointerInput { id, ..pointer }), None)?;
            }
        }
        Ok(false)
    }

    fn dispatch_scroll_pointer(
        &mut self,
        pointer: PointerInput,
        owner: Option<usize>,
    ) -> Result<bool, MasonryRootError> {
        let (index, slot) = if let Some(owner) = owner {
            (owner, None)
        } else if pointer.presses_primary()
            && !self.owns_contact(pointer.id)
            && !self.engines.iter().any(|e| e.item.has_open_picker())
            && let Some(at) = pointer.at
            && let Some(index) = self.scroll_at(at)
        {
            let item = &self.aligned[index.0];
            if item.view.borrow().dragging() || self.captured_in(item.target.node) {
                return Ok(true);
            }
            self.focus_viewport(at, item.target.node);
            index
        } else {
            return Ok(false);
        };
        let watching = self.aligned[index].view.borrow().watched().is_some();
        if watching && self.leave_to_child(index, pointer) {
            return Ok(false);
        }
        let taken = self.scroll_input(index, Input::Pointer(pointer), slot)?;
        if taken {
            self.sync()?;
        }
        Ok(taken)
    }
}
