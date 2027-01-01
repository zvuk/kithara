use kithara_ui_menu::{Check, Item, Menu, Radio};

use super::{
    consts::{ARROW, CHEVRON, HEADER, MARK, PAD, RULE},
    ink::arrow,
    state::{HitKind, MenuHit, MenuState, reachable},
};
use crate::{
    draw::{DrawListBuilder, Pt, Rect},
    hosts::{
        layer::{
            HostLayer, LayerHit,
            place::{clamp_menu, place_beside, place_context_menu},
        },
        solve::Size,
    },
    interact::CursorShape,
    render::Skin,
    shaping::TextContext,
};

/// One drawn context menu.
pub(crate) struct MenuPresenter<'document> {
    pub(super) menu: &'document Menu,
    pub(super) skin: &'document Skin,
    pub(super) state: &'document mut MenuState,
}

impl<'document> MenuPresenter<'document> {
    /// Builds the presenter for one open menu.
    pub(crate) fn new(
        menu: &'document Menu,
        skin: &'document Skin,
        state: &'document mut MenuState,
    ) -> Self {
        state.bind(menu, skin.dual_ring_knob.menu_item_height);
        Self { menu, skin, state }
    }

    /// Draws every surface this menu shows and gives each one its hits.
    ///
    /// `at` is the gesture point the root menu opens at. `viewport` is the
    /// window the menu must stay inside.
    pub(crate) fn layer(
        &mut self,
        text: &mut TextContext,
        at: Pt,
        viewport: Rect,
    ) -> Vec<HostLayer<MenuHit>> {
        self.state.view_h = viewport.h;
        self.state.item_h = self.skin.dual_ring_knob.menu_item_height;
        if !self.state.open {
            return Vec::<HostLayer<MenuHit>>::new();
        }
        let surfaces = self.plan(text, at, viewport);
        if let Some(last) = surfaces.last() {
            self.state.in_place = last.in_place;
            self.state.first = last.first;
        }
        surfaces
            .iter()
            .map(|surface| self.paint(text, surface))
            .collect()
    }

    fn plan(&self, text: &mut TextContext, at: Pt, viewport: Rect) -> Vec<Surface<'document>> {
        let item_h = self.state.item_h;
        let root = self.measure(text, self.menu, false, viewport);
        let origin = place_in(at, root, viewport);
        let mut surfaces = vec![Surface {
            menu: self.menu,
            bounds: rect(origin.x, origin.y, root.width, root.height),
            in_place: false,
            first: self.state.first_on(0),
            highlight: highlight_on(self.state, 0),
            depth: 0,
        }];
        let mut menu = self.menu;
        for (depth, &index) in self.state.path.iter().enumerate() {
            let Some(Item::Submenu(submenu)) = menu.items().get(index) else {
                break;
            };
            let Some(parent) = surfaces.last() else { break };
            let child = self.measure(text, &submenu.menu, false, viewport);
            let row = parent_row(parent, index, item_h);
            let view = Size::new(viewport.w, viewport.h);
            let left = parent.bounds.x - viewport.x;
            let right = parent.bounds.x + parent.bounds.w - viewport.x;
            let (origin, size, in_place) =
                match place_beside(left, right, row.y - viewport.y, child, view) {
                    Some(at) => (at, child, false),
                    None => {
                        let size = self.measure(text, &submenu.menu, true, viewport);
                        let origin = pt(parent.bounds.x - viewport.x, parent.bounds.y - viewport.y);
                        (clamp_menu(origin, size, view), size, true)
                    }
                };
            let placed = pt(origin.x + viewport.x, origin.y + viewport.y);
            if in_place {
                surfaces.pop();
            }
            surfaces.push(Surface {
                menu: &submenu.menu,
                bounds: rect(
                    placed.x,
                    placed.y,
                    size.width.min(viewport.w),
                    size.height.min(viewport.h),
                ),
                in_place,
                first: self.state.first_on(depth + 1),
                highlight: highlight_on(self.state, depth + 1),
                depth: depth + 1,
            });
            menu = &submenu.menu;
        }
        surfaces
    }

    fn measure(&self, text: &mut TextContext, menu: &Menu, in_place: bool, viewport: Rect) -> Size {
        let item_h = self.state.item_h;
        let mut width = self.skin.dual_ring_knob.menu_width;
        let mut height = if in_place { item_h } else { 0.0 };
        if in_place {
            width = width.max(label_width(text, self.skin, "Back", true, false));
        }
        for item in menu.items() {
            height += item_height(item, item_h);
            width = width.max(item_width(text, self.skin, item));
        }
        Size::new(
            width.min(viewport.w.max(0.0)),
            height.min(viewport.h.max(0.0)),
        )
    }

    fn paint(&self, text: &mut TextContext, surface: &Surface) -> HostLayer<MenuHit> {
        let bounds = surface.bounds;
        let local = rect(0.0, 0.0, bounds.w, bounds.h);
        let mut list = DrawListBuilder::default();
        let frame = self.skin.tree.scope_menu_frame;
        let fill = self.skin.rgba(self.skin.tree.scope_menu_background);
        list.fill_rounded_rect(local, frame.radius, fill);
        let laid = rows(Some(surface.menu), surface.in_place, self.state.item_h);
        let window = window_of(&laid, surface.first, bounds.h);
        let mut hits = Vec::<LayerHit<MenuHit>>::new();
        if window.up {
            hits.push(arrow(&mut list, self.skin, bounds, surface.depth, true));
        }
        let mut y = window.body_y;
        for (slot, height) in laid.iter().copied().take(window.end).skip(window.start) {
            self.paint_slot(
                text,
                &mut list,
                surface,
                slot,
                rect(0.0, y, bounds.w, height),
            );
            if let Some(hit) = hit_of(surface.menu, slot, surface.depth) {
                hits.push(LayerHit::new(
                    rect(bounds.x, bounds.y + y, bounds.w, height),
                    CursorShape::Pointer,
                    hit,
                ));
            }
            y += height;
        }
        if window.down {
            hits.push(arrow(&mut list, self.skin, bounds, surface.depth, false));
        }
        let border = self.skin.rgba(frame.border);
        list.stroke_rounded_rect(local, frame.radius, border, frame.border_width);
        HostLayer::new(bounds, list.finish(), hits)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Slot {
    Back,
    Item(usize),
}

struct Window {
    up: bool,
    down: bool,
    start: usize,
    end: usize,
    body_y: f32,
}

pub(super) struct Surface<'document> {
    pub(super) menu: &'document Menu,
    pub(super) bounds: Rect,
    pub(super) in_place: bool,
    pub(super) first: usize,
    pub(super) highlight: Option<usize>,
    pub(super) depth: usize,
}

fn highlight_on(state: &MenuState, depth: usize) -> Option<usize> {
    if depth == state.path.len() {
        state.highlight
    } else {
        state.path.get(depth).copied()
    }
}

fn item_height(item: &Item, item_h: f32) -> f32 {
    match item {
        Item::Header(_) => HEADER,
        Item::Separator => RULE,
        _ => item_h,
    }
}

fn rows(menu: Option<&Menu>, in_place: bool, item_h: f32) -> Vec<(Slot, f32)> {
    let mut laid = Vec::<(Slot, f32)>::new();
    if in_place {
        laid.push((Slot::Back, item_h));
    }
    if let Some(menu) = menu {
        laid.extend(
            menu.items()
                .iter()
                .enumerate()
                .map(|(index, item)| (Slot::Item(index), item_height(item, item_h))),
        );
    }
    laid
}

fn window_of(rows: &[(Slot, f32)], first: usize, height: f32) -> Window {
    let natural: f32 = rows.iter().map(|(_, height)| *height).sum();
    if natural <= height || rows.is_empty() {
        return Window {
            up: false,
            down: false,
            start: 0,
            end: rows.len(),
            body_y: 0.0,
        };
    }
    let start = first.min(rows.len().saturating_sub(1));
    let up = start > 0;
    let mut avail = height - if up { ARROW } else { 0.0 };
    if start + fit_count(rows, start, avail) >= rows.len() {
        return Window {
            up,
            down: false,
            start,
            end: rows.len(),
            body_y: if up { ARROW } else { 0.0 },
        };
    }
    avail -= ARROW;
    let fit = fit_count(rows, start, avail.max(0.0)).max(1);
    Window {
        up,
        down: true,
        start,
        end: (start + fit).min(rows.len()),
        body_y: if up { ARROW } else { 0.0 },
    }
}

fn fit_count(rows: &[(Slot, f32)], start: usize, avail: f32) -> usize {
    rows.iter()
        .skip(start)
        .scan(0.0, |used, (_, height)| {
            *used += height;
            Some(*used)
        })
        .take_while(|used| *used <= avail)
        .count()
}

fn hit_of(menu: &Menu, slot: Slot, depth: usize) -> Option<MenuHit> {
    match slot {
        Slot::Back => Some(MenuHit::new(depth, HitKind::Back)),
        Slot::Item(index) => menu
            .items()
            .get(index)
            .filter(|item| reachable(item))
            .map(|_| MenuHit::new(depth, HitKind::Row(index))),
    }
}

fn label_width(text: &mut TextContext, skin: &Skin, word: &str, marked: bool, trail: bool) -> f32 {
    let mark = if marked { MARK } else { 0.0 };
    let extra = if trail { CHEVRON + PAD } else { 0.0 };
    PAD + mark
        + text
            .shape(word, skin.dual_ring_knob.menu_text, None)
            .width()
        + extra
        + PAD
}

fn item_width(text: &mut TextContext, skin: &Skin, item: &Item) -> f32 {
    match item {
        Item::Header(title) => {
            PAD + text
                .shape(title, skin.dual_ring_knob.menu_title_text, None)
                .width()
                + PAD
        }
        Item::Separator => skin.dual_ring_knob.menu_width,
        Item::Command(command)
        | Item::Check(Check { command, .. })
        | Item::Radio(Radio { command, .. }) => {
            let mut width = label_width(text, skin, &command.title, true, false);
            if let Some(shortcut) = &command.shortcut {
                width += skin.dual_ring_knob.menu_gap
                    + text
                        .shape(&shortcut.0, skin.dual_ring_knob.menu_text, None)
                        .width();
            }
            width
        }
        Item::Submenu(submenu) => label_width(text, skin, &submenu.title, true, true),
    }
}

fn parent_row(parent: &Surface, index: usize, item_h: f32) -> Rect {
    let laid = rows(Some(parent.menu), parent.in_place, item_h);
    let window = window_of(&laid, parent.first, parent.bounds.h);
    let mut y = window.body_y;
    for (slot, height) in laid.iter().copied().take(window.end).skip(window.start) {
        if slot == Slot::Item(index) {
            return rect(
                parent.bounds.x,
                parent.bounds.y + y,
                parent.bounds.w,
                height,
            );
        }
        y += height;
    }
    rect(parent.bounds.x, parent.bounds.y, parent.bounds.w, item_h)
}

fn place_in(point: Pt, size: Size, viewport: Rect) -> Pt {
    let placed = place_context_menu(
        pt(point.x - viewport.x, point.y - viewport.y),
        size,
        Size::new(viewport.w, viewport.h),
    );
    pt(placed.x + viewport.x, placed.y + viewport.y)
}

pub(super) fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect { x, y, w, h }
}

pub(super) fn pt(x: f32, y: f32) -> Pt {
    Pt { x, y }
}
