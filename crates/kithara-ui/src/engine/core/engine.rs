use kithara_platform::time::Instant;

use super::super::{
    component::{PickerSnapshot, RetainedComponent, TextInputSnapshot},
    model::{Descriptor, Emission, Kind, Target},
    router::Router,
};
#[cfg(feature = "masonry")]
use crate::atoms::scroll_thumb::ThumbUse;
use crate::{
    draw::Rect,
    interact::{CursorShape, Input, InputMethodRequest},
};

#[derive(Default)]
pub(crate) struct Engine {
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
            .find(|t| t.hit.over() && (t.native || active(t.path)))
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

    pub(crate) fn cursor(&self, targets: &[Target<'_>]) -> CursorShape {
        Router::cursor(&self.components, targets)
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
        self.router.reconcile(&self.components);
    }

    pub(crate) fn retain_visible_input(&mut self, targets: &[Target<'_>]) {
        let missing = |path: &str| !targets.iter().any(|target| target.path == path);
        if self.focused_path().is_some_and(missing) {
            self.router.clear_focus(&mut self.components);
        }
        for component in &mut self.components {
            if targets.is_empty() || (component.captures_pointer() && missing(component.path())) {
                component.cancel_pointer();
            }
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

    pub(crate) fn set_scroll_viewport(&mut self, path: &str, area: Rect) {
        if let Some(component) = self
            .components
            .iter_mut()
            .find(|component| component.path() == path && component.kind() == Kind::Scroll)
        {
            component.set_scroll_viewport(area);
        }
    }

    pub(crate) fn text_input_snapshot(&self, path: &str) -> Option<TextInputSnapshot> {
        let focused = self.router.focused_path() == Some(path);
        self.components
            .iter()
            .find(|component| component.path() == path && component.kind() == Kind::TextInput)
            .and_then(|component| component.text_input_snapshot(focused))
    }

    delegate::delegate! {
        to self.router {
            pub(crate) fn focused_path(&self) -> Option<&str>;
        }
    }
}
