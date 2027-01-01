use kithara_platform::time::Instant;

use super::retained::Component;
use crate::{
    engine::model::{EngineEvent, Kind},
    interact::{
        CursorShape, Hit, Input, Key, Modifiers, Outcome, PointerPhase, recognizers::HeldKeys,
    },
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PickerSnapshot {
    pub(crate) highlighted: Option<usize>,
    pub(crate) open: bool,
}

pub(crate) struct PickerComponent {
    highlighted: Option<usize>,
    selected: Option<usize>,
    held: HeldKeys,
    path: String,
    open: bool,
    item_count: usize,
}

impl PickerComponent {
    pub(super) fn new(path: String, item_count: usize, selected: Option<usize>) -> Self {
        let selected = clamp(selected, item_count);
        Self {
            held: HeldKeys::default(),
            highlighted: selected,
            item_count,
            open: false,
            path,
            selected,
        }
    }

    fn key_pressed(&mut self, key: Key<'_>, _modifiers: Modifiers) -> Outcome<EngineEvent> {
        match key {
            Key::ArrowDown => {
                if !self.open {
                    self.open();
                } else if let Some(last) = self.item_count.checked_sub(1) {
                    self.highlighted =
                        Some(self.highlighted.map_or(0, |index| index + 1).min(last));
                }
                Outcome::captured()
            }
            Key::ArrowUp => {
                if !self.open {
                    self.open();
                } else if let Some(last) = self.item_count.checked_sub(1) {
                    self.highlighted = Some(
                        self.highlighted
                            .map_or(last, |index| index.saturating_sub(1)),
                    );
                }
                Outcome::captured()
            }
            Key::Enter if self.open => self.highlighted.map_or_else(Outcome::captured, |index| {
                self.open = false;
                Outcome::set(EngineEvent::Index(index))
            }),
            Key::Enter => {
                self.open();
                Outcome::captured()
            }
            Key::Space => {
                if self.open {
                    self.open = false;
                } else {
                    self.open();
                }
                Outcome::captured()
            }
            Key::Escape => {
                self.open = false;
                Outcome::captured()
            }
            Key::Backspace | Key::Delete => Outcome::captured(),
            Key::ArrowLeft
            | Key::ArrowRight
            | Key::Character { .. }
            | Key::End
            | Key::Home
            | Key::ContextMenu
            | Key::F10
            | Key::Other
            | Key::PageDown
            | Key::PageUp => Outcome::IGNORED,
        }
    }

    fn open(&mut self) {
        self.open = true;
        if self.highlighted.is_none() {
            self.highlighted = self.selected.or_else(|| (self.item_count > 0).then_some(0));
        }
    }

    /// Open at the live selection after a previous visit to another row.
    pub(super) fn open_selected(&mut self) {
        self.blur();
        self.highlighted = self.selected;
        self.open();
    }

    fn pointer_down(&mut self, hit: &Hit, index: Option<usize>) -> Outcome<EngineEvent> {
        if self.open
            && let Some(index) = index.filter(|index| *index < self.item_count)
            && hit.over()
        {
            self.highlighted = Some(index);
            self.open = false;
            return Outcome::set(EngineEvent::Index(index));
        }
        if index.is_some() {
            return Outcome::IGNORED;
        }
        if hit.over() {
            if self.open {
                self.open = false;
            } else {
                self.open();
            }
            return Outcome::captured();
        }
        if self.open {
            self.open = false;
            return Outcome::captured();
        }
        Outcome::IGNORED
    }

    fn pointer_moved(&mut self, hit: &Hit, index: Option<usize>) -> Outcome<EngineEvent> {
        if !self.open || !hit.over() {
            return Outcome::IGNORED;
        }
        let Some(index) = index.filter(|index| *index < self.item_count) else {
            return Outcome::IGNORED;
        };
        self.highlighted = Some(index);
        Outcome::captured()
    }

    pub(super) fn reconcile(mut self, next: Self) -> Self {
        self.highlighted = clamp(self.highlighted, next.item_count);
        self.item_count = next.item_count;
        self.path = next.path;
        self.selected = next.selected;
        self
    }

    pub(super) const fn snapshot(&self) -> PickerSnapshot {
        PickerSnapshot {
            open: self.open,
            highlighted: self.highlighted,
        }
    }
}

impl Component for PickerComponent {
    fn blur(&mut self) {
        self.held = HeldKeys::default();
    }

    fn captures_pointer(&self) -> bool {
        false
    }

    fn cursor(&self, hit: &Hit) -> CursorShape {
        if hit.over() {
            CursorShape::Pointer
        } else {
            CursorShape::None
        }
    }

    fn focusable(&self) -> bool {
        true
    }

    fn handle(
        &mut self,
        input: Input<'_>,
        hit: &Hit,
        index: Option<usize>,
        _now: Instant,
    ) -> (Outcome<EngineEvent>, Option<&'static str>) {
        let outcome = match input {
            Input::Pointer(pointer)
                if pointer.phase == PointerPhase::Down
                    && (!pointer.is_other_button() || !hit.over()) =>
            {
                self.pointer_down(hit, index)
            }
            Input::Pointer(pointer) if pointer.phase == PointerPhase::Move => {
                self.pointer_moved(hit, index)
            }
            Input::Pointer(_) | Input::Wheel(_) if self.open && hit.over() => Outcome::captured(),
            Input::InputMethod(_)
            | Input::KeyPressed { .. }
            | Input::KeyReleased { .. }
            | Input::ModifiersChanged(_)
            | Input::Pointer(_)
            | Input::Wheel(_) => Outcome::IGNORED,
        };
        (outcome, None)
    }

    fn handle_key(&mut self, input: Input<'_>) -> (Outcome<EngineEvent>, Option<&'static str>) {
        let repeats = self.held.repeats(input);
        let outcome = match input {
            Input::KeyPressed { .. } if repeats => Outcome::captured(),
            Input::KeyPressed { key, modifiers, .. } => self.key_pressed(key, modifiers),
            Input::KeyReleased { key, modifiers } if owns_key(key, modifiers) => {
                Outcome::captured()
            }
            Input::InputMethod(_)
            | Input::KeyReleased { .. }
            | Input::ModifiersChanged(_)
            | Input::Pointer(_)
            | Input::Wheel(_) => Outcome::IGNORED,
        };
        (outcome, None)
    }

    fn kind(&self) -> Kind {
        Kind::Picker
    }

    fn path(&self) -> &str {
        &self.path
    }
}

fn clamp(index: Option<usize>, item_count: usize) -> Option<usize> {
    index.and_then(|index| item_count.checked_sub(1).map(|last| index.min(last)))
}

const fn owns_key(key: Key<'_>, _modifiers: Modifiers) -> bool {
    matches!(
        key,
        Key::ArrowDown
            | Key::ArrowUp
            | Key::Backspace
            | Key::Delete
            | Key::Enter
            | Key::Escape
            | Key::Space
    )
}
