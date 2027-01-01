use std::ops::Range;

use kithara_ui_menu::{Item, Menu};

use super::consts::{ARROW, HEADER, RULE};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Slot {
    Back,
    Item(usize),
}

pub(super) fn rows(menu: Option<&Menu>, in_place: bool, item_h: f32) -> Vec<(Slot, f32)> {
    in_place
        .then_some((Slot::Back, item_h))
        .into_iter()
        .chain(
            menu.into_iter()
                .flat_map(Menu::items)
                .enumerate()
                .map(|(index, item)| {
                    let height = match item {
                        Item::Header(_) => HEADER,
                        Item::Separator => RULE,
                        _ => item_h,
                    };
                    (Slot::Item(index), height)
                }),
        )
        .collect()
}

pub(super) fn window_of(rows: &[(Slot, f32)], first: usize, height: f32) -> Range<usize> {
    let natural: f32 = rows.iter().map(|(_, height)| *height).sum();
    let start = if natural <= height {
        0
    } else {
        first.min(rows.len().saturating_sub(1))
    };
    let up = start > 0;
    let body_y = if up { ARROW } else { 0.0 };
    let remaining: f32 = rows.iter().skip(start).map(|(_, h)| *h).sum();
    let down = remaining > height - body_y;
    let avail = (height - body_y - if down { ARROW } else { 0.0 }).max(0.0);
    let mut used = 0.0;
    let count = rows
        .iter()
        .skip(start)
        .take_while(|(_, h)| {
            used += *h;
            used <= avail
        })
        .count();
    start..(start + count.max(1)).min(rows.len())
}
