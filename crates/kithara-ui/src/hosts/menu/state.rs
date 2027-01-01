use kithara_ui_menu::{Check, Command, Item, Menu, Radio, Write};
use num_traits::ToPrimitive;

use super::window::{rows, window_of};
use crate::interact::Key;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MenuHit {
    pub(crate) depth: usize,
    pub(super) kind: HitKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HitKind {
    Row(usize),
    Up,
    Down,
    Back,
}

impl MenuHit {
    pub(super) const fn new(depth: usize, kind: HitKind) -> Self {
        Self { depth, kind }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum MenuOutcome {
    Choose(Write),
    Idle,
    Dismiss,
}

#[derive(Default)]
pub(crate) struct MenuState {
    menu: Option<Menu>,
    pub(super) path: Vec<(usize, usize)>,
    pub(super) highlight: Option<usize>,
    pub(super) first: usize,
    pub(super) view_h: f32,
    pub(super) item_h: f32,
    pub(super) in_place: bool,
    held: Option<f32>,
}

impl MenuState {
    pub(crate) fn hover(&mut self, hit: Option<MenuHit>) {
        self.held = None;
        let Some(hit) = hit else { return };
        if matches!(hit.kind, HitKind::Row(index) if self.path.get(hit.depth).is_some_and(|(opened, _)| *opened == index))
        {
            return;
        }
        self.seek(hit.depth);
        match hit.kind {
            HitKind::Row(index) => self.highlight = Some(index),
            HitKind::Back => self.highlight = None,
            HitKind::Up => self.held = Some(-1.0),
            HitKind::Down => self.held = Some(1.0),
        }
    }

    pub(crate) fn press(&mut self, hit: MenuHit) -> MenuOutcome {
        self.held = None;
        self.seek(hit.depth);
        match hit.kind {
            HitKind::Row(index) => self.press_row(index),
            HitKind::Up => {
                self.scroll(-1.0);
                MenuOutcome::Idle
            }
            HitKind::Down => {
                self.scroll(1.0);
                MenuOutcome::Idle
            }
            HitKind::Back => {
                self.back();
                MenuOutcome::Idle
            }
        }
    }

    pub(crate) fn key(&mut self, key: Key<'_>) -> MenuOutcome {
        match key {
            Key::ArrowDown | Key::ArrowUp => {
                self.step(if key == Key::ArrowDown { 1 } else { -1 });
                MenuOutcome::Idle
            }
            Key::ArrowRight => {
                if let Some(index) = self.highlight
                    && matches!(self.item(index), Some(Item::Submenu(sub)) if sub.is_enabled)
                {
                    self.enter(index);
                }
                MenuOutcome::Idle
            }
            Key::ArrowLeft => {
                self.back();
                MenuOutcome::Idle
            }
            Key::Enter if self.in_place && self.highlight.is_none() => {
                self.back();
                MenuOutcome::Idle
            }
            Key::Enter => self
                .highlight
                .map_or(MenuOutcome::Idle, |index| self.press_row(index)),
            Key::Escape => MenuOutcome::Dismiss,
            _ => MenuOutcome::Idle,
        }
    }

    pub(crate) fn scroll(&mut self, rows: f32) -> bool {
        let Some(delta) = rows.round().to_isize().filter(|delta| *delta != 0) else {
            return false;
        };
        let next = self
            .first
            .saturating_add_signed(delta)
            .min(self.slot_count().saturating_sub(1));
        if next == self.first || (delta > 0 && !self.can_scroll_down()) {
            return false;
        }
        self.first = next;
        true
    }

    pub(super) fn bind(&mut self, menu: &Menu, item_h: f32) {
        if self.menu.as_ref() != Some(menu) {
            self.menu = Some(menu.clone());
            self.highlight = first_selectable(self.level());
        }
        self.item_h = item_h;
    }

    pub(crate) fn tick_hold(&mut self) -> bool {
        self.held.is_some_and(|rows| self.scroll(rows))
    }

    pub(super) fn first_on(&self, depth: usize) -> usize {
        self.path.get(depth).map_or(self.first, |(_, first)| *first)
    }

    pub(super) fn level(&self) -> Option<&Menu> {
        let mut menu = self.menu.as_ref()?;
        for &(index, _) in &self.path {
            match menu.items().get(index)? {
                Item::Submenu(submenu) => menu = &submenu.menu,
                Item::Command(_)
                | Item::Check(_)
                | Item::Radio(_)
                | Item::Separator
                | Item::Header(_) => return None,
            }
        }
        Some(menu)
    }

    pub(crate) fn reset(&mut self) {
        self.menu = None;
        self.path.clear();
        self.highlight = None;
        self.first = 0;
        self.in_place = false;
        self.held = None;
    }

    fn press_row(&mut self, index: usize) -> MenuOutcome {
        match self.item(index) {
            Some(
                Item::Command(command)
                | Item::Check(Check { command, .. })
                | Item::Radio(Radio { command, .. }),
            ) if command.is_enabled => MenuOutcome::Choose(command.write.clone()),
            Some(Item::Submenu(submenu)) if submenu.is_enabled => {
                self.enter(index);
                MenuOutcome::Idle
            }
            _ => MenuOutcome::Idle,
        }
    }

    fn enter(&mut self, index: usize) {
        self.path.push((index, self.first));
        self.first = 0;
        self.highlight = first_selectable(self.level());
        self.in_place = false;
    }

    fn back(&mut self) {
        if let Some((index, first)) = self.path.pop() {
            self.highlight = Some(index);
            self.first = first;
        }
        self.in_place = false;
    }

    fn seek(&mut self, depth: usize) {
        while self.path.len() > depth {
            self.back();
        }
    }

    fn step(&mut self, delta: i32) {
        let len = self.level().map_or(0, Menu::len);
        let start = self
            .highlight
            .unwrap_or_else(|| if delta > 0 { len.saturating_sub(1) } else { 0 });
        let next = (1..=len)
            .map(|step| {
                if delta > 0 {
                    (start + step) % len
                } else {
                    (start + len - step) % len
                }
            })
            .find(|index| self.item(*index).is_some_and(reachable));
        if let Some(next) = next {
            self.highlight = Some(next);
            self.reveal();
        }
    }

    fn reveal(&mut self) {
        let Some(index) = self.highlight else {
            return;
        };
        let slot = index + usize::from(self.in_place);
        if slot < self.first {
            self.first = slot;
            return;
        }
        if self.view_h <= 0.0 || self.item_h <= 0.0 {
            return;
        }
        let laid = rows(self.level(), self.in_place, self.item_h);
        while window_of(&laid, self.first, self.view_h).end <= slot && self.first < slot {
            self.first += 1;
        }
    }

    fn can_scroll_down(&self) -> bool {
        let slots = self.slot_count();
        if self.view_h <= 0.0 {
            self.first + 1 < slots
        } else {
            let laid = rows(self.level(), self.in_place, self.item_h);
            window_of(&laid, self.first, self.view_h).end < laid.len()
        }
    }

    fn slot_count(&self) -> usize {
        self.level().map_or(0, Menu::len) + usize::from(self.in_place)
    }

    fn item(&self, index: usize) -> Option<&Item> {
        self.level()?.items().get(index)
    }
}

pub(super) fn command_of(item: &Item) -> Option<&Command> {
    match item {
        Item::Command(command)
        | Item::Check(Check { command, .. })
        | Item::Radio(Radio { command, .. }) => Some(command),
        Item::Submenu(_) | Item::Separator | Item::Header(_) => None,
    }
}

pub(super) fn reachable(item: &Item) -> bool {
    command_of(item).map_or_else(
        || matches!(item, Item::Submenu(submenu) if submenu.is_enabled),
        |command| command.is_enabled,
    )
}

pub(super) fn first_selectable(menu: Option<&Menu>) -> Option<usize> {
    menu?.items().iter().position(reachable)
}
