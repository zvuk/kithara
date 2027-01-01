use kithara_ui_menu::{Check, Item, Menu, Radio};

use super::{
    consts::{ARROW, CHEVRON, MARK, PAD},
    ink::arrow,
    state::{HitKind, MenuHit, MenuState, reachable},
    window::{Slot, rows, window_of},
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
            bounds: rect(pt(origin.x, origin.y), Size::new(root.width, root.height)),
            in_place: false,
            first: self.state.first_on(0),
            highlight: highlight_on(self.state, 0),
            depth: 0,
        }];
        let mut menu = self.menu;
        for (depth, &(index, _)) in self.state.path.iter().enumerate() {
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
                    pt(placed.x, placed.y),
                    Size::new(size.width.min(viewport.w), size.height.min(viewport.h)),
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
            width = width.max(label_width(text, self.skin, "Back", false));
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
        let local = rect(pt(0.0, 0.0), Size::new(bounds.w, bounds.h));
        let mut list = DrawListBuilder::default();
        let frame = self.skin.tree.scope_menu_frame;
        let fill = self.skin.rgba(self.skin.tree.scope_menu_background);
        list.fill_rounded_rect(local, frame.radius, fill);
        let laid = rows(Some(surface.menu), surface.in_place, self.state.item_h);
        let window = window_of(&laid, surface.first, bounds.h);
        let mut hits = Vec::<LayerHit<MenuHit>>::new();
        if window.start > 0 {
            hits.push(arrow(&mut list, self.skin, bounds, surface.depth, true));
        }
        let mut y = if window.start > 0 { ARROW } else { 0.0 };
        for (slot, height) in laid.iter().copied().take(window.end).skip(window.start) {
            self.paint_slot(
                text,
                &mut list,
                surface,
                slot,
                rect(pt(0.0, y), Size::new(bounds.w, height)),
            );
            if let Some(hit) = hit_of(surface.menu, slot, surface.depth) {
                hits.push(LayerHit::new(
                    rect(pt(bounds.x, bounds.y + y), Size::new(bounds.w, height)),
                    CursorShape::Pointer,
                    hit,
                ));
            }
            y += height;
        }
        if window.end < laid.len() {
            hits.push(arrow(&mut list, self.skin, bounds, surface.depth, false));
        }
        let border = self.skin.rgba(frame.border);
        list.stroke_rounded_rect(local, frame.radius, border, frame.border_width);
        HostLayer::new(bounds, list.finish(), hits)
    }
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
    state
        .path
        .get(depth)
        .map_or(state.highlight, |(index, _)| Some(*index))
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

fn label_width(text: &mut TextContext, skin: &Skin, word: &str, trail: bool) -> f32 {
    let extra = if trail { CHEVRON + PAD } else { 0.0 };
    PAD + MARK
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
            let mut width = label_width(text, skin, &command.title, false);
            if let Some(shortcut) = &command.shortcut {
                width += skin.dual_ring_knob.menu_gap
                    + text
                        .shape(&shortcut.0, skin.dual_ring_knob.menu_text, None)
                        .width();
            }
            width
        }
        Item::Submenu(submenu) => label_width(text, skin, &submenu.title, true),
    }
}

fn parent_row(parent: &Surface, index: usize, item_h: f32) -> Rect {
    let laid = rows(Some(parent.menu), parent.in_place, item_h);
    let window = window_of(&laid, parent.first, parent.bounds.h);
    let mut y = if window.start > 0 { ARROW } else { 0.0 };
    for (slot, height) in laid.iter().copied().take(window.end).skip(window.start) {
        if slot == Slot::Item(index) {
            return rect(
                pt(parent.bounds.x, parent.bounds.y + y),
                Size::new(parent.bounds.w, height),
            );
        }
        y += height;
    }
    rect(
        pt(parent.bounds.x, parent.bounds.y),
        Size::new(parent.bounds.w, item_h),
    )
}

fn place_in(point: Pt, size: Size, viewport: Rect) -> Pt {
    let placed = place_context_menu(
        pt(point.x - viewport.x, point.y - viewport.y),
        size,
        Size::new(viewport.w, viewport.h),
    );
    pt(placed.x + viewport.x, placed.y + viewport.y)
}

pub(super) fn rect(at: Pt, size: Size) -> Rect {
    Rect {
        x: at.x,
        y: at.y,
        w: size.width,
        h: size.height,
    }
}

pub(super) fn pt(x: f32, y: f32) -> Pt {
    Pt { x, y }
}
