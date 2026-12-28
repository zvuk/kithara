use masonry::{
    core::{Handled, TextEvent, WidgetId},
    ui_events::keyboard::{Key, NamedKey},
};

use super::retained::{MasonryRoot, MasonryRootError, node::Node};
use crate::{
    engine::EngineEvent,
    hosts::{
        drag::DragSession,
        event::{carry_event, control_event},
    },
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
    /// Dispatches one keyboard or input-method event.
    ///
    /// # Errors
    ///
    /// Returns [`MasonryRootError`] when a widget violates the typed action contract.
    pub fn handle_text_event(&mut self, event: TextEvent) -> Result<Handled, MasonryRootError> {
        self.track_keyboard(&event)?;
        let dismiss = matches!(
            &event,
            TextEvent::Keyboard(event)
                if event.state.is_down() && event.key == Key::Named(NamedKey::Escape)
        );
        let kept = !matches!(event, TextEvent::WindowFocusChange(_))
            && !changes_modifiers(&event)
            && self.surface_shuts_out(self.root.focused_widget(), true);
        let rack = self
            .racks
            .holder()
            .filter(|_| matches!(event, TextEvent::Keyboard(_)))
            .map(|id| (id, event.clone()));
        let mut handled = if kept {
            Handled::No
        } else {
            self.root.handle_text_event(event)
        };
        if handled == Handled::No
            && let Some((id, event)) = rack
            && self.viewport_key(id, &event)?
        {
            handled = Handled::Yes;
        }
        self.sync_popovers();
        self.sync()?;
        if handled == Handled::No
            && dismiss
            && let Some(action) = self
                .popovers
                .iter()
                .rev()
                .find(|popover| popover.item.state.standing().is_some())
                .map(|popover| (popover.item.dismiss)())
        {
            self.push_action(Box::new(action))?;
            return Ok(Handled::Yes);
        }
        Ok(if kept { Handled::Yes } else { handled })
    }

    /// Send modifiers to all engines, including those without focus.
    pub(crate) fn tell_modifiers(&mut self, held: Modifiers) {
        if std::mem::replace(&mut self.modifiers, held) != held {
            for engine in &self.engines {
                engine.item.route(Input::ModifiersChanged(held), None);
            }
        }
    }

    fn track_keyboard(&mut self, event: &TextEvent) -> Result<(), MasonryRootError> {
        if let TextEvent::Keyboard(key) = event {
            self.tell_modifiers(portable_modifiers(key.modifiers));
        } else if matches!(event, TextEvent::WindowFocusChange(false)) {
            self.modifiers = Modifiers::default();
            self.drag = DragSession::default();
            let lost = PointerInput::cancel_every();
            self.scroll_pointer(lost)?;
            let cancel = Input::Pointer(lost);
            for engine in &self.engines {
                engine.item.route(cancel, None);
            }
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
        Ok(self.scroll_key(id, key)?
            || self.root.edit_widget(id, |mut widget| {
                Node::take_key(&mut widget.downcast::<Node>(), key)
            }))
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
