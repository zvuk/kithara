use std::{cell::RefCell, rc::Rc};

use kithara_platform::time::Duration;
use masonry::app::RenderRootSignal;

use crate::{
    hosts::scroll::Window,
    masonry::{
        retained::{MasonryRoot, MasonryRootError, MasonryState, custom::HostAction},
        widgets::built::NodeBox,
    },
    render::{Published, Reads, ScrollPosition, document::Ctx},
};

pub(in crate::masonry) struct AlignedWindow {
    pub(in crate::masonry) state: MasonryState,
    pub(in crate::masonry) path: String,
    pub(in crate::masonry) target: Rc<NodeBox>,
    pub(in crate::masonry) view: Rc<RefCell<Window>>,
    pub(in crate::masonry) map: Rc<dyn Fn(Published) -> HostAction>,
}

impl<Action> MasonryRoot<Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    pub(in crate::masonry) fn refresh_scrolls(&mut self, ctx: Ctx<'_, '_>) -> bool {
        let owner = self.contact_owner();
        let mut cancel = false;
        let mut retired_press = false;
        for item in &self.aligned {
            let view = item.view.borrow();
            let old = view.binding();
            let next = ctx.scroll(&item.path);
            let paths = old.into_iter().flat_map(|snap| snap.slots.keys()).chain(
                next.into_iter()
                    .flat_map(|snap| snap.slots.keys())
                    .filter(|path| !old.is_some_and(|snap| snap.slots.contains_key(*path))),
            );
            for path in paths {
                if old.and_then(|snap| snap.slot_key(path))
                    == next.and_then(|snap| snap.slot_key(path))
                {
                    continue;
                }
                for id in item.state.widget_ids(path) {
                    if !self
                        .root
                        .get_widget(item.target.node)
                        .is_some_and(|node| node.find_widget_by_id(id).is_some())
                    {
                        continue;
                    }
                    cancel |= owner == Some(id);
                    let owners = self.engines.iter().filter(|e| e.item.timed_slot(path, id));
                    for engine in owners {
                        engine.item.retire_press_path(path);
                        retired_press = true;
                    }
                }
            }
        }
        if retired_press {
            self.flush_presses();
        }
        if cancel {
            self.cancel_for_layout();
        }
        let mut rebound = false;
        for item in &self.aligned {
            let (changed, retired) = item
                .view
                .borrow_mut()
                .bind(&item.path, ctx.scroll(&item.path));
            if let Some(event) = retired {
                let action = (item.map)(event);
                self.signals
                    .borrow_mut()
                    .push_back(RenderRootSignal::Action(Box::new(action), item.target.node));
            }
            if changed {
                rebound = true;
                self.root
                    .edit_widget(item.target.node, |mut widget| widget.ctx.request_layout());
            }
        }
        rebound
    }

    pub(super) fn scroll_active(&self, item: &AlignedWindow) -> bool {
        self.root
            .get_widget(item.target.node)
            .is_some_and(|widget| !widget.ctx().is_stashed())
    }

    pub(in crate::masonry) fn arrest_scroll_coasts(&self) {
        for item in &self.aligned {
            if self.scroll_active(item) && self.captured_in(item.target.node) {
                item.view.borrow_mut().arrest_coast();
            }
        }
    }

    pub(crate) fn scroll_frame(
        &mut self,
        elapsed: Duration,
        inclusive: bool,
    ) -> Result<(), MasonryRootError> {
        for index in 0..self.aligned.len() {
            let item = &self.aligned[index];
            if !self.scroll_active(item)
                || (item.view.borrow().coasting() && self.captured_in(item.target.node))
            {
                continue;
            }
            let event = self.aligned[index]
                .view
                .borrow_mut()
                .advance(elapsed, inclusive);
            if let Some(event) = event {
                self.scroll_update(index, Some(event))?;
            }
        }
        Ok(())
    }

    /// Returns the position of a visible, nonempty keyed Scroll.
    #[must_use]
    pub fn scroll_position(&self, path: &str) -> Option<ScrollPosition> {
        self.aligned
            .iter()
            .find(|item| item.path == path && !item.target.shown().is_zero_area())?
            .view
            .borrow()
            .position()
    }

    pub(super) fn scroll_update(
        &mut self,
        index: usize,
        event: Option<Published>,
    ) -> Result<(), MasonryRootError> {
        let item = &self.aligned[index];
        self.root
            .edit_widget(item.target.node, |mut widget| widget.ctx.request_layout());
        if let Some(event) = event {
            let action = (item.map)(event);
            self.push_action(Box::new(action))?;
        }
        Ok(())
    }

    pub(in crate::masonry) fn scrolling(&self) -> bool {
        self.aligned.iter().any(|item| {
            let window = item.view.borrow();
            window.needs_tick()
                && self.scroll_active(item)
                && !(window.coasting() && self.captured_in(item.target.node))
        })
    }
}
