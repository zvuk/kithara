use std::ops::Range;

use kithara_platform::time::Instant;
use unicode_segmentation::UnicodeSegmentation;

use super::retained::Component;
use crate::{
    draw::Rect,
    engine::model::{EngineEvent, Kind},
    interact::{
        CursorShape, Hit, Input, InputMethod, InputMethodRequest, Key, Modifiers, Outcome,
        PointerPhase, PreeditRef, TextInputLayout,
    },
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PreeditSnapshot {
    pub(crate) selection: Option<Range<usize>>,
    pub(crate) content: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TextInputSnapshot {
    pub(crate) preedit: Option<PreeditSnapshot>,
    pub(crate) selection: Option<Range<usize>>,
    pub(crate) focused: bool,
    pub(crate) caret: usize,
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    anchor: usize,
    focus: usize,
}

impl Cursor {
    fn clamp(&mut self, layout: &TextInputLayout) {
        self.anchor = layout.clamp(self.anchor);
        self.focus = layout.clamp(self.focus);
    }

    fn collapse(&mut self, index: usize) {
        self.anchor = index;
        self.focus = index;
    }

    fn left(&mut self, query: &str, select: bool) {
        self.step(query, select, false);
    }

    fn move_to(&mut self, index: usize, select: bool) {
        if !select {
            self.anchor = index;
        }
        self.focus = index;
    }

    fn right(&mut self, query: &str, select: bool) {
        self.step(query, select, true);
    }

    fn selection(self) -> Option<Range<usize>> {
        (self.anchor != self.focus)
            .then(|| self.anchor.min(self.focus)..self.anchor.max(self.focus))
    }

    fn step(&mut self, query: &str, select: bool, forward: bool) {
        let index = if select || self.anchor == self.focus {
            if forward {
                next_grapheme(query, self.focus)
            } else {
                previous_grapheme(query, self.focus)
            }
        } else if forward {
            self.anchor.max(self.focus)
        } else {
            self.anchor.min(self.focus)
        };
        self.move_to(index, select);
    }
}

fn grapheme_boundaries(query: &str) -> impl Iterator<Item = usize> + '_ {
    query
        .grapheme_indices(true)
        .map(|(index, _)| index)
        .chain(std::iter::once(query.len()))
}

fn grapheme_boundary_at_or_after(query: &str, index: usize) -> usize {
    grapheme_boundaries(query)
        .find(|candidate| *candidate >= index)
        .unwrap_or_else(|| query.len())
}

fn next_grapheme(query: &str, index: usize) -> usize {
    grapheme_boundary_at_or_after(query, index.saturating_add(1))
}

fn previous_grapheme(query: &str, index: usize) -> usize {
    grapheme_boundaries(query)
        .take_while(|candidate| *candidate < index)
        .last()
        .unwrap_or(0)
}

pub(crate) struct TextInputComponent {
    cursor: Cursor,
    modifiers: Modifiers,
    preedit: Option<PreeditSnapshot>,
    path: String,
    query: String,
    layout: TextInputLayout,
    dragging: bool,
}

impl TextInputComponent {
    pub(super) fn new(path: String, query: String, layout: TextInputLayout) -> Self {
        Self {
            layout,
            path,
            query,
            cursor: Cursor::default(),
            dragging: false,
            modifiers: Modifiers::default(),
            preedit: None,
        }
    }

    fn backspace(&mut self) -> Outcome<EngineEvent> {
        if self.cursor.selection().is_none() {
            self.cursor.anchor = previous_grapheme(&self.query, self.cursor.focus);
        }
        self.edit("")
    }

    fn delete(&mut self) -> Outcome<EngineEvent> {
        if self.cursor.selection().is_none() {
            self.cursor.anchor = next_grapheme(&self.query, self.cursor.focus);
        }
        self.edit("")
    }

    fn edit(&mut self, inserted: &str) -> Outcome<EngineEvent> {
        let range = self
            .cursor
            .selection()
            .unwrap_or(self.cursor.focus..self.cursor.focus);
        let mut query = self.query.clone();
        query.replace_range(range.clone(), inserted);
        self.cursor.collapse(grapheme_boundary_at_or_after(
            &query,
            range.start + inserted.len(),
        ));
        self.query.clone_from(&query);
        Outcome::set(EngineEvent::Text(query))
    }

    pub(super) fn input_method(&self, area: Rect) -> InputMethodRequest<'_> {
        let caret = self
            .cursor
            .selection()
            .map_or(self.cursor.focus, |selection| selection.start);
        InputMethodRequest {
            caret: self.layout.caret(caret, area),
            preedit: self.preedit.as_ref().map(|preedit| PreeditRef {
                content: &preedit.content,
                selection: preedit.selection.clone(),
            }),
            text_size: self.layout.text_size(),
        }
    }

    fn input_method_event(&mut self, event: InputMethod<'_>) -> Outcome<EngineEvent> {
        match event {
            InputMethod::Opened => {
                self.preedit = Some(PreeditSnapshot {
                    content: String::new(),
                    selection: None,
                });
                Outcome::captured()
            }
            InputMethod::Preedit { content, selection } => {
                self.preedit = Some(PreeditSnapshot {
                    content: content.to_owned(),
                    selection: selection.map(|(start, end)| start..end),
                });
                Outcome::captured()
            }
            InputMethod::Commit(content) => {
                self.preedit = None;
                self.edit(content)
            }
            InputMethod::Closed => {
                self.preedit = None;
                Outcome::captured()
            }
        }
    }

    fn key_pressed(
        &mut self,
        key: Key<'_>,
        modifiers: Modifiers,
        text: Option<&str>,
    ) -> Outcome<EngineEvent> {
        if let Some(text) = text
            && !(modifiers.control() && !modifiers.alt())
            && !modifiers.logo()
            && !text.is_empty()
            && text.chars().all(|character| !character.is_control())
        {
            return self.edit(text);
        }
        match key {
            Key::ArrowLeft => {
                self.cursor.left(&self.query, modifiers.shift());
                Outcome::captured()
            }
            Key::ArrowRight => {
                self.cursor.right(&self.query, modifiers.shift());
                Outcome::captured()
            }
            Key::Home => {
                self.cursor.move_to(0, modifiers.shift());
                Outcome::captured()
            }
            Key::End => {
                self.cursor.move_to(self.query.len(), modifiers.shift());
                Outcome::captured()
            }
            Key::Backspace => self.backspace(),
            Key::Delete => self.delete(),
            Key::ArrowDown
            | Key::ArrowUp
            | Key::Character { .. }
            | Key::Enter
            | Key::Escape
            | Key::ContextMenu
            | Key::F10
            | Key::Other
            | Key::PageDown
            | Key::PageUp
            | Key::Space => Outcome::IGNORED,
        }
    }

    pub(super) fn reconcile(mut self, next: Self) -> Self {
        if self.query != next.query {
            self.preedit = None;
        }
        self.layout = next.layout;
        self.path = next.path;
        self.query = next.query;
        self.cursor.clamp(&self.layout);
        self
    }

    pub(super) fn select_all(&mut self) {
        self.cursor.anchor = 0;
        self.cursor.focus = self.query.len();
    }

    pub(super) fn snapshot(&self, focused: bool) -> TextInputSnapshot {
        TextInputSnapshot {
            focused,
            caret: self.cursor.focus,
            preedit: self.preedit.clone(),
            selection: self.cursor.selection(),
        }
    }
}

impl Component for TextInputComponent {
    fn blur(&mut self) {
        self.dragging = false;
        self.preedit = None;
    }

    fn cancel_pointer(&mut self) {
        self.dragging = false;
    }

    fn captures_pointer(&self) -> bool {
        self.dragging
    }

    fn cursor(&self, hit: &Hit) -> CursorShape {
        if hit.over() {
            CursorShape::Text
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
        _index: Option<usize>,
        _now: Instant,
    ) -> (Outcome<EngineEvent>, Option<&'static str>) {
        let outcome = match input {
            Input::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers;
                Outcome::IGNORED
            }
            Input::Pointer(pointer) if pointer.phase == PointerPhase::Down && hit.over() => {
                self.cursor
                    .move_to(self.layout.index_at(*hit), self.modifiers.shift());
                self.dragging = true;
                Outcome::captured()
            }
            Input::Pointer(pointer) if pointer.phase == PointerPhase::Move && self.dragging => {
                self.cursor.move_to(self.layout.index_at(*hit), true);
                Outcome::captured()
            }
            Input::Pointer(pointer) if pointer.phase == PointerPhase::Up && self.dragging => {
                self.dragging = false;
                Outcome::captured()
            }
            Input::InputMethod(_)
            | Input::KeyPressed { .. }
            | Input::KeyReleased { .. }
            | Input::Pointer(_)
            | Input::Wheel(_) => Outcome::IGNORED,
        };
        (outcome, None)
    }

    fn handle_key(&mut self, input: Input<'_>) -> (Outcome<EngineEvent>, Option<&'static str>) {
        let outcome = match input {
            _ if input.shortcut('a') => {
                self.select_all();
                Outcome::captured()
            }
            Input::KeyPressed {
                key,
                modifiers,
                text,
            } => self.key_pressed(key, modifiers, text),
            Input::InputMethod(event) => self.input_method_event(event),
            Input::KeyReleased { .. }
            | Input::ModifiersChanged(_)
            | Input::Pointer(_)
            | Input::Wheel(_) => Outcome::IGNORED,
        };
        (outcome, None)
    }

    fn kind(&self) -> Kind {
        Kind::TextInput
    }

    fn path(&self) -> &str {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{grapheme_boundary_at_or_after, next_grapheme, previous_grapheme};

    #[kithara::test]
    fn grapheme_helpers_step_across_clusters() {
        assert_eq!(previous_grapheme("ab", 1), 0);
        assert_eq!(next_grapheme("ab", 0), 1);
        assert_eq!(grapheme_boundary_at_or_after("ab", 1), 1);
        assert_eq!(previous_grapheme("ab", 2), 1);
        assert_eq!(next_grapheme("ab", 1), 2);
    }
}
