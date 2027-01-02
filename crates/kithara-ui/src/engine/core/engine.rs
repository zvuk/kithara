use kithara_platform::time::{Duration, Instant};

use super::super::{
    component::{PickerSnapshot, RetainedComponent, TextInputSnapshot, Timed},
    model::{Descriptor, Emission, Kind, Target},
    router::Router,
};
#[cfg(feature = "masonry")]
use crate::atoms::scroll_thumb::ThumbUse;
use crate::{
    draw::Rect,
    interact::{CursorShape, Input, InputMethodRequest, PressEvent},
};

#[derive(Default)]
pub(crate) struct Engine {
    retired: Vec<(String, PressEvent)>,
    now: Duration,
    pub(crate) router: Router,
    pub(crate) components: Vec<RetainedComponent>,
}

impl Engine {
    pub(crate) fn active_hit<'a>(&self, targets: &[Target<'a>]) -> Option<Target<'a>> {
        let active = |path| self.components.iter().any(|c| c.path() == path);
        targets
            .iter()
            .rev()
            .copied()
            .find(|t| t.delegated || (t.hit.over() && (t.native || active(t.path))))
    }

    #[cfg(feature = "iced")]
    pub(crate) fn cancel_pending_press(&mut self) {
        if let Some((_, t)) = self.timers().find(|(_, t)| t.state.can_yield_to_scroll()) {
            t.state.cancel(t.now, |event| t.events.push(event));
        }
    }

    pub(crate) fn captures(&self, path: &str) -> bool {
        self.components
            .iter()
            .any(|component| component.path() == path && component.captures_pointer())
    }

    pub(crate) fn captures_pointer(&self) -> bool {
        self.components
            .iter()
            .any(RetainedComponent::captures_pointer)
    }

    fn collect(component: &mut RetainedComponent, events: &mut Vec<(String, PressEvent)>) {
        if let Some((path, t)) = component.timed_mut() {
            events.extend(t.events.drain(..).map(|event| (path.to_owned(), event)));
        }
    }

    pub(crate) fn cursor(&self, targets: &[Target<'_>]) -> CursorShape {
        Router::cursor(&self.components, targets)
    }

    pub(crate) fn deadline(&self) -> Option<(Duration, &str)> {
        self.components
            .iter()
            .filter_map(|c| Some((c.timed()?.state.next_deadline()?, c.path())))
            .min()
    }

    pub(crate) fn fire_press(&mut self, path: &str) {
        if let Some((_, timed)) = self.timers().find(|(key, _)| *key == path) {
            timed.fire();
        }
    }

    pub(crate) fn focus_choices(&mut self, selected: &str, count: usize) -> bool {
        let rows = &self.components;
        if rows.len() != count
            || !rows
                .iter()
                .all(|row| row.kind() == Kind::Activation && row.focusable())
            || !rows.iter().any(|row| row.path() == selected)
        {
            return false;
        }
        self.router.focus_choices(selected, count);
        true
    }

    pub(crate) fn handle(
        &mut self,
        input: Input<'_>,
        targets: &[Target<'_>],
        now: Instant,
    ) -> Option<Emission> {
        self.router
            .handle(&mut self.components, input, targets, now)
    }

    pub(crate) fn input_method<'a>(
        &'a self,
        targets: &[Target<'_>],
    ) -> Option<InputMethodRequest<'a>> {
        let path = self.router.focused_path()?;
        let component = self
            .components
            .iter()
            .find(|component| component.path() == path && component.kind() == Kind::TextInput)?;
        let area = targets
            .iter()
            .find(|target| target.path == path)?
            .hit
            .area();
        component.input_method(area)
    }

    pub(crate) fn item_pressed(&self, path: &str) -> Option<Option<usize>> {
        self.components
            .iter()
            .find(|component| component.kind() == Kind::Item && component.event_path() == path)
            .map(RetainedComponent::pressed_item_index)
    }

    pub(crate) fn focus_path(&mut self, path: Option<&str>) -> bool {
        self.router.clear_focus(&mut self.components);
        if let Some(path) = path {
            if !self
                .components
                .iter()
                .any(|c| c.path() == path && c.focusable())
            {
                return false;
            }
            self.router.focus(path);
        }
        true
    }

    #[cfg(feature = "iced")]
    pub(crate) fn focus_paths(&self) -> impl Iterator<Item = &str> {
        self.components
            .iter()
            .filter(|c| c.focusable())
            .map(RetainedComponent::path)
    }

    /// Focuses the text input at `path` with its whole text selected.
    pub(crate) fn open_text_input(&mut self, path: &str) {
        if let Some(component) = self
            .components
            .iter_mut()
            .find(|component| component.path() == path && component.kind() == Kind::TextInput)
        {
            component.select_all();
            self.router.focus(path);
        }
    }

    pub(crate) fn outlined_path(&self) -> Option<&str> {
        let path = self.router.keyed_path()?;
        self.components
            .iter()
            .any(|component| {
                component.path() == path
                    && matches!(
                        component.kind(),
                        Kind::Activation | Kind::Knob | Kind::Route
                    )
            })
            .then_some(path)
    }

    pub(crate) fn pending_press(&self) -> Option<&str> {
        self.components.iter().find_map(|c| {
            let t = c.timed()?;
            t.state.can_yield_to_scroll().then(|| c.path())
        })
    }

    pub(crate) fn picker_snapshot(&self, path: &str) -> Option<PickerSnapshot> {
        self.components
            .iter()
            .find(|component| component.path() == path)
            .and_then(RetainedComponent::picker_snapshot)
    }

    pub(crate) fn reconcile(&mut self, descriptors: impl IntoIterator<Item = Descriptor>) {
        let mut retained = std::mem::take(&mut self.components);
        self.components = descriptors
            .into_iter()
            .map(|descriptor| {
                let retained_index = retained
                    .iter()
                    .position(|component| component.continues(&descriptor));
                match retained_index {
                    Some(index) => retained.remove(index).reconcile(descriptor),
                    None => descriptor.into(),
                }
            })
            .collect();
        if retained
            .iter()
            .any(|old| old.focusable() && Some(old.path()) == self.focused_path())
        {
            self.router.clear_focus(&mut retained);
        }
        for old in &mut retained {
            if let Some((_, timed)) = old.timed_mut() {
                timed.retire();
            }
            Self::collect(old, &mut self.retired);
        }
        self.set_press_time(self.now);
        self.router.reconcile(&self.components);
    }

    pub(crate) fn retain_visible_input(&mut self, targets: &[Target<'_>]) {
        let missing = |path: &str| !targets.iter().any(|target| target.path == path);
        if self.focused_path().is_some_and(missing) {
            self.router.clear_focus(&mut self.components);
        }
        for component in &mut self.components {
            if targets.is_empty()
                || ((component.captures_pointer() || component.timed().is_some())
                    && missing(component.path()))
            {
                component.cancel_pointer();
            }
        }
    }

    pub(crate) fn retire_presses(&mut self) {
        for (_, timed) in self.timers() {
            timed.retire();
        }
    }

    pub(crate) fn scroll_offset(&self, path: &str) -> Option<f32> {
        self.components
            .iter()
            .find(|component| component.path() == path && component.kind() == Kind::Scroll)
            .and_then(RetainedComponent::scroll_offset)
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn scroll_thumb(&self, path: &str, over: bool, now: Instant) -> Option<ThumbUse> {
        self.components
            .iter()
            .find(|component| component.path() == path && component.kind() == Kind::Scroll)
            .and_then(|component| component.scroll_thumb(over, now))
    }

    pub(crate) fn set_press_time(&mut self, now: Duration) {
        let now = self.now.max(now);
        self.now = now;
        for (_, timed) in self.timers() {
            timed.now = now;
        }
    }

    pub(crate) fn set_scroll_viewport(&mut self, path: &str, area: Rect) {
        if let Some(component) = self
            .components
            .iter_mut()
            .find(|component| component.path() == path && component.kind() == Kind::Scroll)
        {
            component.set_scroll_viewport(area);
        }
    }

    pub(crate) fn take_presses(&mut self) -> Vec<(String, PressEvent)> {
        let mut events = std::mem::take(&mut self.retired);
        for component in &mut self.components {
            Self::collect(component, &mut events);
        }
        events
    }

    pub(crate) fn text_input_snapshot(&self, path: &str) -> Option<TextInputSnapshot> {
        let focused = self.router.focused_path() == Some(path);
        self.components
            .iter()
            .find(|component| component.path() == path && component.kind() == Kind::TextInput)
            .and_then(|component| component.text_input_snapshot(focused))
    }

    pub(crate) fn timed_press(&self, path: &str) -> bool {
        self.components
            .iter()
            .any(|c| c.path() == path && c.timed().is_some())
    }

    pub(crate) fn timers(&mut self) -> impl Iterator<Item = (&str, &mut Timed)> {
        self.components
            .iter_mut()
            .filter_map(RetainedComponent::timed_mut)
    }

    delegate::delegate! {
        to self.router {
            pub(crate) fn focused_path(&self) -> Option<&str>;
        }
    }
}
