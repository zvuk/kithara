use masonry::{app::RenderRoot, core::WidgetId};

use super::{custom::HostAction, picker::HostedEngine};

impl HostedEngine {
    pub(crate) fn pending_press(&self, path: &str) -> bool {
        self.engine.borrow().pending_press() == Some(path)
    }

    pub(crate) fn press_actions(&self, root: &mut RenderRoot) -> Vec<HostAction> {
        let events = self.engine.borrow_mut().take_presses();
        let mut actions: Vec<HostAction> = Vec::new();
        for (key, event) in events {
            if event.kind == crate::interact::PressKind::Cancel {
                for target in self.all().filter(|t| t.plan.path() == key) {
                    if target.plan.project_press(&self.engine.borrow()).is_some() {
                        root.edit_widget(target.stood.node, |mut w| w.ctx.request_paint_only());
                    }
                }
            }
            crate::hosts::event::press_events(key, event, |e| actions.push(self.action(e)));
        }
        actions
    }

    pub(crate) fn timed_slot(&self, path: &str, id: WidgetId) -> bool {
        self.standing()
            .any(|t| t.stood.node == id && t.plan.path() == path)
            && self.engine.borrow().timed_press(path)
    }
}
