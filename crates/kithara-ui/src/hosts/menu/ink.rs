use kithara_ui_menu::{IconId, Item};

use super::{
    consts::{
        ARROW, ARROW_TIP, CHECK_END, CHECK_STEP, CHEVRON, CHEVRON_HALF, HAIR, MARK, PAD, PEN,
    },
    paint::{MenuPresenter, Surface, pt, rect},
    state::{HitKind, MenuHit, command_of},
    window::Slot,
};
use crate::{
    atoms::icon::mark::Marked,
    doc::artwork::Vector,
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform},
    hosts::{layer::LayerHit, solve::Size},
    interact::CursorShape,
    module::IconName,
    render::Skin,
    shaping::TextContext,
    skin::{ColorRole, TextRoleSkin},
};

#[derive(Clone, Copy, PartialEq)]
enum Lead {
    None,
    Check,
    Dot,
    Next,
    Prev,
}

struct RowInk<'item> {
    title: &'item str,
    shortcut: Option<&'item str>,
    icon: Option<&'item IconId>,
    lead: Lead,
    lit: bool,
    is_enabled: bool,
}

impl MenuPresenter<'_> {
    pub(super) fn paint_slot(
        &self,
        text: &mut TextContext,
        list: &mut DrawListBuilder,
        surface: &Surface,
        slot: Slot,
        row: Rect,
    ) {
        match slot {
            Slot::Back => {
                let lit = surface.highlight.is_none()
                    && surface.in_place
                    && surface.depth == self.state.path.len();
                paint_ink(
                    self.skin,
                    text,
                    list,
                    row,
                    &RowInk {
                        title: "Back",
                        shortcut: None,
                        icon: None,
                        lead: Lead::Prev,
                        lit,
                        is_enabled: true,
                    },
                );
            }
            Slot::Item(index) => {
                let Some(item) = surface.menu.items().get(index) else {
                    return;
                };
                let lit = surface.highlight == Some(index);
                if let Some(command) = command_of(item) {
                    let lead = match item {
                        Item::Check(check) if check.is_checked => Lead::Check,
                        Item::Radio(radio) if radio.is_selected => Lead::Dot,
                        _ => Lead::None,
                    };
                    let hint = command.shortcut.as_ref().map(|value| value.0.as_str());
                    paint_ink(
                        self.skin,
                        text,
                        list,
                        row,
                        &RowInk {
                            title: &command.title,
                            shortcut: hint,
                            icon: command.icon.as_ref(),
                            lead,
                            lit,
                            is_enabled: command.is_enabled,
                        },
                    );
                    return;
                }
                match item {
                    Item::Header(title) => {
                        let role = self.skin.dual_ring_knob.menu_title_text;
                        written(
                            (list, text),
                            (title, role),
                            self.skin.rgba(role.color),
                            (row.x + PAD, row),
                        );
                    }
                    Item::Separator => list.fill_rect(
                        rect(
                            pt(row.x + PAD, row.y + (row.h - HAIR) / 2.0),
                            Size::new((row.w - 2.0 * PAD).max(0.0), HAIR),
                        ),
                        self.skin.rgba(self.skin.dual_ring_knob.menu_rule),
                    ),
                    Item::Submenu(submenu) => paint_ink(
                        self.skin,
                        text,
                        list,
                        row,
                        &RowInk {
                            title: &submenu.title,
                            shortcut: None,
                            icon: submenu.icon.as_ref(),
                            lead: Lead::Next,
                            lit,
                            is_enabled: submenu.is_enabled,
                        },
                    ),
                    Item::Command(_) | Item::Check(_) | Item::Radio(_) => {}
                }
            }
        }
    }
}

fn paint_ink(
    skin: &Skin,
    text: &mut TextContext,
    list: &mut DrawListBuilder,
    row: Rect,
    ink: &RowInk<'_>,
) {
    if ink.lit {
        list.fill_rect(row, skin.rgba(skin.tree.scope_selected_background));
    }
    let role_color = match (ink.is_enabled, ink.lit) {
        (false, _) => ColorRole::Disabled,
        (true, true) => skin.tree.scope_selected_text,
        (true, false) => skin.dual_ring_knob.menu_text.color,
    };
    let color = skin.rgba(role_color);
    if matches!(ink.lead, Lead::None | Lead::Next)
        && let Some(icon) = ink.icon
    {
        paint_icon(skin, text, list, row, icon, color);
    }
    match ink.lead {
        Lead::Check => mark_check(list, row, color),
        Lead::Dot => list.fill_circle(
            pt(row.x + PAD + MARK / 2.0, row.y + row.h / 2.0),
            skin.dual_ring_knob.mark_size / 2.0,
            color,
        ),
        Lead::Next => chevron(list, row, color, false),
        Lead::Prev => chevron(list, row, color, true),
        Lead::None => {}
    }
    let role = skin.dual_ring_knob.menu_text;
    written(
        (list, text),
        (ink.title, role),
        color,
        (row.x + PAD + MARK, row),
    );
    if let Some(shortcut) = ink.shortcut {
        let run = text.shape(shortcut, role, None);
        let trail = if ink.lead == Lead::Next {
            CHEVRON + PAD
        } else {
            0.0
        };
        written(
            (list, text),
            (shortcut, role),
            color,
            (row.x + row.w - PAD - trail - run.width(), row),
        );
    }
}

fn paint_icon(
    skin: &Skin,
    text: &mut TextContext,
    list: &mut DrawListBuilder,
    row: Rect,
    icon: &IconId,
    color: Rgba,
) {
    let size = skin.menu.icon_size.min(MARK);
    let box_ = rect(
        pt(row.x + PAD, row.y + (row.h - size) / 2.0),
        Size::new(size, size),
    );
    if let Some(vector) = skin_icon(skin, &icon.0) {
        vector.draw(list, box_);
        return;
    }
    if let Some(mark) = named_icon(&icon.0) {
        Marked::new(mark, size).paint(list, text, box_.x, row, color);
    }
}

fn skin_icon<'a>(skin: &'a Skin, id: &str) -> Option<&'a Vector> {
    skin.document()
        .resolved
        .0
        .as_ref()?
        .outlines
        .get(id)
        .map(|(_, vector)| vector.as_ref())
}

fn named_icon(id: &str) -> Option<crate::hosts::icons::Mark> {
    IconName::ALL
        .iter()
        .copied()
        .find(|name| format!("{name:?}").eq_ignore_ascii_case(id))
        .and_then(IconName::mark)
}

fn mark_check(list: &mut DrawListBuilder, row: Rect, color: Rgba) {
    let (x, y) = (row.x + PAD, row.y + row.h / 2.0);
    stroke(list, pt(x, y), pt(x + CHECK_STEP, y + CHECK_STEP), color);
    stroke(
        list,
        pt(x + CHECK_STEP, y + CHECK_STEP),
        pt(x + CHECK_END, y - CHECK_STEP),
        color,
    );
}

fn chevron(list: &mut DrawListBuilder, row: Rect, color: Rgba, back: bool) {
    let y = row.y + row.h / 2.0;
    let (tip, tail) = if back {
        (row.x + PAD, row.x + PAD + CHEVRON)
    } else {
        (row.x + row.w - PAD, row.x + row.w - PAD - CHEVRON)
    };
    stroke(list, pt(tail, y - CHEVRON_HALF), pt(tip, y), color);
    stroke(list, pt(tip, y), pt(tail, y + CHEVRON_HALF), color);
}

pub(super) fn arrow(
    list: &mut DrawListBuilder,
    skin: &Skin,
    bounds: Rect,
    depth: usize,
    up: bool,
) -> LayerHit<MenuHit> {
    let y = if up { 0.0 } else { bounds.h - ARROW };
    let color = skin.rgba(skin.dual_ring_knob.menu_text.color);
    let (cx, cy) = (bounds.w / 2.0, y + ARROW / 2.0);
    let (near, far) = if up {
        (cy + ARROW_TIP, cy - ARROW_TIP)
    } else {
        (cy - ARROW_TIP, cy + ARROW_TIP)
    };
    stroke(list, pt(cx - CHEVRON_HALF, near), pt(cx, far), color);
    stroke(list, pt(cx, far), pt(cx + CHEVRON_HALF, near), color);
    LayerHit::new(
        rect(pt(bounds.x, bounds.y + y), Size::new(bounds.w, ARROW)),
        CursorShape::Pointer,
        MenuHit::new(depth, if up { HitKind::Up } else { HitKind::Down }),
    )
}

fn stroke(list: &mut DrawListBuilder, from: Pt, to: Pt, color: Rgba) {
    list.stroke_line(from, to, color, PEN);
}

fn written(
    (list, text): (&mut DrawListBuilder, &mut TextContext),
    (word, role): (&str, TextRoleSkin),
    color: Rgba,
    (x, row): (f32, Rect),
) {
    let run = text.shape(word, role, None);
    list.text(
        &run,
        word,
        Transform::translate(pt(x, row.y + (row.h - run.height()) / 2.0)),
        color,
    );
}
