use masonry::{
    core::{Handled, TextEvent, WidgetId},
    ui_events::keyboard::{Key, NamedKey},
};

use super::retained::{MasonryRoot, MasonryRootError, node::Node, popover::SurfaceKind};
use crate::{
    engine::EngineEvent,
    hosts::event::{carry_event, control_event},
    interact::{
        Input, Modifiers, PointerInput,
        masonry::{changes_modifiers, portable_modifiers, portable_text_input},
        recognizers::DragEvent,
    },
    render::{Carry, ControlAction, Published},
};

impl<Action> MasonryRoot<Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    fn dismiss_top_surface(&mut self) -> Result<bool, MasonryRootError> {
        let Some(surface) = self
            .popovers
            .iter()
            .rev()
            .find(|popover| popover.item.state.standing().is_some())
        else {
            return Ok(false);
        };
        let action = (surface.item.dismiss)();
        self.push_action(Box::new(action))?;
        Ok(true)
    }

    fn dispatch_text(&mut self, event: TextEvent, kept: bool) -> Result<Handled, MasonryRootError> {
        let rack = self
            .racks
            .holder()
            .filter(|_| matches!(event, TextEvent::Keyboard(_)))
            .map(|id| (id, event.clone()));
        let handled = if kept {
            Handled::No
        } else {
            self.root.handle_text_event(event)
        };
        if handled == Handled::No
            && let Some((id, event)) = rack
            && self.viewport_key(id, &event)?
        {
            return Ok(Handled::Yes);
        }
        Ok(handled)
    }

    fn focus_choices(&mut self) {
        if let Some(top) = self
            .popovers
            .iter()
            .rev()
            .find(|p| p.item.state.standing().is_some())
            && let SurfaceKind::Popover {
                choices: Some(count),
                ..
            } = top.item.state.kind()
            && let [owner] = top.item.controls.as_slice()
            && let Some(engine) = self.engines.iter().find(|e| e.item.owner() == *owner)
            && engine.item.focus_choices(&self.root, *count)
            && self.root.focused_widget() != Some(*owner)
        {
            self.root.focus_on(Some(*owner));
        }
    }

    /// Dispatches one keyboard or input-method event.
    ///
    /// # Errors
    ///
    /// Returns [`MasonryRootError`] when a widget violates the typed action contract.
    pub fn handle_text_event(&mut self, event: TextEvent) -> Result<Handled, MasonryRootError> {
        self.track_keyboard(&event)?;
        if self.suspended() {
            return Ok(Handled::No);
        }
        if matches!(&event, TextEvent::Keyboard(key) if key.state.is_down()) {
            self.focus_choices();
        }
        let dismiss = matches!(
            &event,
            TextEvent::Keyboard(event)
                if event.state.is_down() && event.key == Key::Named(NamedKey::Escape)
        );
        let kept = !matches!(event, TextEvent::WindowFocusChange(_))
            && !changes_modifiers(&event)
            && self.surface_shuts_out(self.root.focused_widget(), true);
        let engine_held = matches!(event, TextEvent::Keyboard(_))
            && self
                .engines
                .iter()
                .any(|entry| entry.item.captures_pointer());
        let handled = self.dispatch_text(event, kept)?;
        self.finish_release(engine_held);
        self.sync_popovers();
        self.sync()?;
        if handled == Handled::No && dismiss && self.dismiss_top_surface()? {
            return Ok(Handled::Yes);
        }
        Ok(if kept { Handled::Yes } else { handled })
    }

    /// Send modifiers to all engines, including those without focus.
    pub(crate) fn tell_modifiers(&mut self, held: Modifiers) {
        if std::mem::replace(&mut self.modifiers, held) != held {
            for engine in &self.engines {
                engine
                    .item
                    .route(Input::ModifiersChanged(held), None, None, None);
            }
        }
    }

    fn track_keyboard(&mut self, event: &TextEvent) -> Result<(), MasonryRootError> {
        if let TextEvent::Keyboard(key) = event {
            self.tell_modifiers(portable_modifiers(key.modifiers));
        } else if matches!(event, TextEvent::WindowFocusChange(false)) {
            self.modifiers = Modifiers::default();
            self.cancel_drag();
            let lost = PointerInput::cancel_every();
            self.scroll_pointer(lost)?;
            let cancel = Input::Pointer(lost);
            for index in 0..self.engines.len() {
                let routed = self.engines[index].item.route(cancel, None, None, None);
                if let Some(action) = routed.outcome.value() {
                    self.push_action(Box::new(action))?;
                }
            }
            self.flush_presses();
        }
        Ok(())
    }

    fn viewport_key(&mut self, id: WidgetId, event: &TextEvent) -> Result<bool, MasonryRootError> {
        let Some(key @ Input::KeyPressed { .. }) = portable_text_input(event) else {
            return Ok(false);
        };
        if self.surface_shuts_out(Some(id), false) {
            return Ok(false);
        }
        if self.scroll_key(id, key)? {
            return Ok(true);
        }
        let outcome = self.root.edit_widget(id, |mut widget| {
            Node::take_key(&mut widget.downcast::<Node>(), key)
        });
        if outcome.has_value() {
            if let Some(owner) = self.contact_owner()
                && owner != id
                && self
                    .root
                    .get_widget(id)
                    .is_some_and(|widget| widget.find_widget_by_id(owner).is_some())
            {
                self.cancel_for_layout();
            }
            self.root
                .edit_widget(id, |mut widget| widget.ctx.request_layout());
        }
        Ok(outcome.is_captured())
    }
}

pub(crate) fn engine_value(path: &str, child: Option<&str>, event: EngineEvent) -> Published {
    match event {
        EngineEvent::Scalar(value) => {
            let path = child.map_or_else(|| path.to_owned(), |child| format!("{path}/{child}"));
            control_event(&path, ControlAction::SetScalar(value))
        }
        EngineEvent::Activate => control_event(path, ControlAction::Activate),
        EngineEvent::SecondaryActivate => control_event(path, ControlAction::SecondaryActivate),
        EngineEvent::DoubleActivate => control_event(path, ControlAction::DoubleActivate),
        EngineEvent::Crossing(over) => carry_event(path, Carry::Over(over)),
        EngineEvent::Index(selected) => control_event(path, ControlAction::SelectIndex(selected)),
        EngineEvent::Drag { event, index } => carry_event(
            path,
            match event {
                DragEvent::Started => Carry::Start(index),
                DragEvent::Dropped => Carry::Drop,
            },
        ),
        EngineEvent::Text(query) => control_event(path, ControlAction::Text(query)),
    }
}
