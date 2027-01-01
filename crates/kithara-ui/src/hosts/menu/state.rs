use kithara_ui_menu::{Check, Command, Item, Menu, Radio, Write};
use num_traits::ToPrimitive;

use super::consts::ARROW;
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

#[derive(Clone, Copy)]
struct Held {
    highlight: Option<usize>,
    first: usize,
}

#[derive(Default)]
pub(crate) struct MenuState {
    pub(super) open: bool,
    menu: Option<Menu>,
    pub(super) path: Vec<usize>,
    stack: Vec<Held>,
    pub(super) highlight: Option<usize>,
    pub(super) first: usize,
    pub(super) view_h: f32,
    pub(super) item_h: f32,
    pub(super) in_place: bool,
    held: Option<f32>,
}

impl MenuState {
    pub(crate) fn open(&mut self) {
        self.open = true;
        self.reset_view();
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
        self.menu = None;
        self.reset_view();
    }

    pub(crate) fn hover(&mut self, hit: Option<MenuHit>) -> bool {
        let Some(hit) = hit else {
            self.held = None;
            return false;
        };
        self.seek_hover(hit);
        match hit.kind {
            HitKind::Row(index) => {
                self.held = None;
                self.rest(Some(index))
            }
            HitKind::Back if self.in_place => {
                self.held = None;
                self.rest(None)
            }
            HitKind::Up => self.hold(-1.0),
            HitKind::Down => self.hold(1.0),
            HitKind::Back => {
                self.held = None;
                false
            }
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
            Key::ArrowDown => {
                self.step(1);
                MenuOutcome::Idle
            }
            Key::ArrowUp => {
                self.step(-1);
                MenuOutcome::Idle
            }
            Key::ArrowRight => {
                if let Some(index) = self.highlight
                    && matches!(self.item(index), Some(Item::Submenu(sub)) if sub.enabled)
                {
                    self.enter(index);
                }
                MenuOutcome::Idle
            }
            Key::ArrowLeft => {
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
        let Some(delta) = rows.round().to_i32() else {
            return false;
        };
        if delta == 0 {
            return false;
        }
        let slots = self.slot_count();
        if slots == 0 {
            return false;
        }
        let Some(step) = delta.unsigned_abs().to_usize() else {
            return false;
        };
        let next = if delta > 0 {
            self.first.saturating_add(step)
        } else {
            self.first.saturating_sub(step)
        }
        .min(slots.saturating_sub(1));
        if next == self.first || (delta > 0 && !self.can_scroll_down()) {
            return false;
        }
        self.first = next;
        true
    }

    pub(super) fn bind(&mut self, menu: &Menu, item_h: f32) {
        if self.menu.as_ref() != Some(menu) {
            self.menu = Some(menu.clone());
        }
        self.item_h = item_h;
        if self.open && self.highlight.is_none() {
            self.highlight = first_selectable(self.level());
        }
    }

    pub(crate) fn tick_hold(&mut self) -> bool {
        self.held.is_some_and(|rows| self.scroll(rows))
    }

    pub(super) fn first_on(&self, depth: usize) -> usize {
        if depth == self.path.len() {
            self.first
        } else {
            self.stack.get(depth).map_or(0, |held| held.first)
        }
    }

    pub(super) fn level(&self) -> Option<&Menu> {
        let mut menu = self.menu.as_ref()?;
        for &index in &self.path {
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

    fn reset_view(&mut self) {
        self.path.clear();
        self.stack.clear();
        self.highlight = None;
        self.first = 0;
        self.in_place = false;
        self.held = None;
    }

    fn rest(&mut self, index: Option<usize>) -> bool {
        if self.highlight == index {
            false
        } else {
            self.highlight = index;
            true
        }
    }

    fn hold(&mut self, rows: f32) -> bool {
        let entered = self.held != Some(rows);
        self.held = Some(rows);
        entered
            || if rows < 0.0 {
                self.first > 0
            } else {
                self.can_scroll_down()
            }
    }

    fn press_row(&mut self, index: usize) -> MenuOutcome {
        match self.item(index) {
            Some(
                Item::Command(command)
                | Item::Check(Check { command, .. })
                | Item::Radio(Radio { command, .. }),
            ) if command.enabled => MenuOutcome::Choose(command.write.clone()),
            Some(Item::Submenu(submenu)) if submenu.enabled => {
                self.enter(index);
                MenuOutcome::Idle
            }
            _ => MenuOutcome::Idle,
        }
    }

    fn enter(&mut self, index: usize) {
        self.stack.push(Held {
            highlight: self.highlight,
            first: self.first,
        });
        self.path.push(index);
        self.first = 0;
        self.highlight = first_selectable(self.level());
        self.in_place = false;
    }

    fn back(&mut self) {
        if self.path.pop().is_none() {
            return;
        }
        if let Some(held) = self.stack.pop() {
            self.highlight = held.highlight;
            self.first = held.first;
        } else {
            self.highlight = first_selectable(self.level());
            self.first = 0;
        }
        self.in_place = false;
    }

    fn seek(&mut self, depth: usize) {
        while self.path.len() > depth {
            self.back();
        }
    }

    fn seek_hover(&mut self, hit: MenuHit) {
        if hit.depth < self.path.len() && self.path.get(hit.depth) == row_index(hit).as_ref() {
            return;
        }
        self.seek(hit.depth);
    }

    fn step(&mut self, delta: i32) {
        let Some(next) = self.neighbour(delta) else {
            return;
        };
        self.highlight = Some(next);
        self.reveal();
    }

    fn neighbour(&self, delta: i32) -> Option<usize> {
        let menu = self.level()?;
        let len = menu.len();
        if len == 0 {
            return None;
        }
        let mut index = self.highlight.unwrap_or(0);
        for _ in 0..len {
            index = if delta > 0 {
                (index + 1) % len
            } else if index == 0 {
                len - 1
            } else {
                index - 1
            };
            if reachable(menu.items().get(index)?) {
                return Some(index);
            }
        }
        None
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
        let slots = self.slot_count();
        while visible_end(slots, self.first, self.view_h, self.item_h) <= slot && self.first < slot
        {
            self.first += 1;
        }
    }

    fn can_scroll_down(&self) -> bool {
        let slots = self.slot_count();
        if self.view_h <= 0.0 {
            self.first + 1 < slots
        } else {
            visible_end(slots, self.first, self.view_h, self.item_h) < slots
        }
    }

    fn slot_count(&self) -> usize {
        self.level().map_or(0, Menu::len) + usize::from(self.in_place)
    }

    fn item(&self, index: usize) -> Option<&Item> {
        self.level()?.items().get(index)
    }
}

fn row_index(hit: MenuHit) -> Option<usize> {
    match hit.kind {
        HitKind::Row(index) => Some(index),
        HitKind::Up | HitKind::Down | HitKind::Back => None,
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
        || matches!(item, Item::Submenu(submenu) if submenu.enabled),
        |command| command.enabled,
    )
}

pub(super) fn first_selectable(menu: Option<&Menu>) -> Option<usize> {
    menu?.items().iter().position(reachable)
}

fn visible_end(slots: usize, first: usize, view_h: f32, item_h: f32) -> usize {
    if item_h <= 0.0 {
        return slots;
    }
    let arrows = if first > 0 { ARROW } else { 0.0 };
    let body = (view_h - arrows).max(item_h);
    let fit = (body / item_h).floor().to_usize().unwrap_or(1).max(1);
    (first + fit).min(slots)
}
