use masonry::core::WidgetId;

use super::{custom::HostAction, picker::HostedEngine};

impl HostedEngine {
    pub(crate) fn bubbles_press(&self) -> bool {
        self.activation().is_some() || self.all().any(|target| target.parent.is_some())
    }

    pub(crate) fn pending_press(&self, path: &str) -> bool {
        self.engine.borrow().pending_press() == Some(path)
    }

    pub(crate) fn press_actions(&self) -> Vec<HostAction> {
        let events = self.engine.borrow_mut().take_presses();
        let mut actions: Vec<HostAction> = Vec::new();
        for (key, event) in events {
            crate::hosts::event::press_events(key, event, |e| actions.push(self.action(e)));
        }
        actions
    }

    pub(super) fn press_target(&self, child: WidgetId) -> WidgetId {
        if self.activation().is_some() {
            self.owner()
        } else {
            child
        }
    }

    pub(crate) fn timed_slot(&self, path: &str, id: WidgetId) -> bool {
        self.standing()
            .any(|t| t.stood.node == id && t.plan.path() == path)
            && self.engine.borrow().timed_press(path)
    }
}
