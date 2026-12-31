use std::rc::Rc;

use num_traits::{ToPrimitive, cast::AsPrimitive};

use crate::{
    atoms::design::picker::Picker,
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform},
    engine::Target,
    hosts::{
        layer::{HostLayer, LayerHit, place_popover},
        solve::Size,
    },
    interact::{CursorShape, Hit},
    module::PopoverAlign,
    render::{ReadValue, Skin},
    shaping::TextContext,
    skin::TextRoleSkin,
};

/// Where a list stands against the face that opens it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MenuShape {
    /// The row over the options.
    head: f32,
    item_height: f32,
    /// A list of this width keeps inside the window. A list without one hangs
    /// from its face and is as wide.
    width: Option<f32>,
}

impl MenuShape {
    pub(crate) fn bounds(self, anchor: Rect, items: usize, room: Option<Rect>) -> Rect {
        let h = self.height(items);
        let below = Rect {
            h,
            w: self.width.unwrap_or(anchor.w),
            x: anchor.x,
            y: anchor.y + anchor.h,
        };
        let (Some(w), Some(room)) = (self.width, room) else {
            return below;
        };
        let scale = (room.w / w).min(room.h / h).min(1.0);
        let size = Size::new(w * scale, h * scale);
        let at = place_popover(
            Rect {
                x: anchor.x - room.x,
                y: anchor.y - room.y,
                ..anchor
            },
            None,
            size,
            Size::new(room.w, room.h),
            PopoverAlign::Start,
        );
        Rect {
            x: at.x + room.x,
            y: at.y + room.y,
            w: size.width,
            h: size.height,
        }
    }

    const fn hanging(item_height: f32) -> Self {
        Self {
            item_height,
            head: 0.0,
            width: None,
        }
    }

    fn height(self, items: usize) -> f32 {
        self.head + self.item_height * AsPrimitive::<f32>::as_(items)
    }

    pub(crate) fn hits(self, menu: Rect, items: usize) -> Vec<LayerHit<usize>> {
        (0..items)
            .map(|index| LayerHit::new(self.option(menu, index), CursorShape::Pointer, index))
            .collect()
    }

    pub(crate) const fn item_height(self) -> f32 {
        self.item_height
    }

    fn option(self, menu: Rect, index: usize) -> Rect {
        let scale = self.scale(menu.w);
        Rect {
            h: self.item_height * scale,
            y: menu.y + self.height(index) * scale,
            ..menu
        }
    }

    fn scale(self, width: f32) -> f32 {
        self.width.map_or(1.0, |natural| width / natural)
    }
}

/// A list that a control can open.
#[derive(Clone, Copy)]
pub(crate) struct Menu<'a> {
    pub(crate) items: &'a [String],
    pub(crate) look: &'a Rc<PickerMenu>,
    pub(crate) path: &'a str,
    #[cfg(feature = "masonry")]
    pub(crate) selected: Option<usize>,
}

/// Raise the list and its anchor so an outside press closes the list first.
pub(crate) fn raise_menu<'a>(
    targets: &mut Vec<Target<'a>>,
    menu: Menu<'a>,
    point: Option<Pt>,
    room: Option<Rect>,
) {
    let Some(position) = targets
        .iter()
        .position(|target| target.path == menu.path && target.index.is_none())
    else {
        return;
    };
    let face = targets.remove(position);
    let shape = menu.look.shape;
    let bounds = shape.bounds(face.hit.area(), menu.items.len(), room);
    targets.push(face);
    targets.extend(
        shape
            .hits(bounds, menu.items.len())
            .into_iter()
            .map(|option| {
                Target::item(menu.path, Hit::new(point, option.area()), *option.action())
            }),
    );
}

/// How a list writes its options.
#[derive(Clone)]
enum Options {
    /// The way the face writes the picked one.
    Plain(Picker),
    /// With a mark before each, lit for the selected one.
    Marked {
        title: Option<String>,
        title_role: TextRoleSkin,
        title_color: Rgba,
        role: TextRoleSkin,
        rule: Rgba,
        mark: Rgba,
        mark_on: Rgba,
        gap: f32,
        padding: f32,
        side: f32,
    },
}

/// The open menu, drawn from the skin alone.
///
/// Both hosts raise this layer directly: iced uses an overlay, and Masonry uses
/// a layer above the tree. The menu keeps one shared painter. It copies what it
/// needs from the skin because layers outlive the walk borrow.
pub(crate) struct PickerMenu {
    options: Options,
    pub(crate) shape: MenuShape,
    background: Rgba,
    border: Rgba,
    selected_background: Rgba,
    selected_text: Rgba,
    text: Rgba,
    border_width: f32,
    radius: f32,
}

impl PickerMenu {
    pub(crate) fn new(skin: &Skin) -> Self {
        let metrics = &skin.tree;
        Self {
            background: skin.rgba(metrics.scope_menu_background),
            border: skin.rgba(metrics.scope_menu_frame.border),
            border_width: metrics.scope_menu_frame.border_width,
            options: Options::Plain(Picker::new(skin)),
            radius: metrics.scope_menu_frame.radius,
            selected_background: skin.rgba(metrics.scope_selected_background),
            selected_text: skin.rgba(metrics.scope_selected_text),
            shape: MenuShape::hanging(metrics.scope_item_height),
            text: skin.rgba(metrics.scope_menu_text),
        }
    }

    fn head(&self, list: &mut DrawListBuilder, text: &mut TextContext, bounds: Rect) {
        let Options::Marked {
            title: Some(title),
            title_role,
            title_color,
            rule,
            padding,
            ..
        } = &self.options
        else {
            return;
        };
        let row = Rect {
            h: self.shape.head - self.border_width,
            ..bounds
        };
        let x = row.x + padding;
        written((list, text), (title, *title_role), *title_color, (x, row));
        list.fill_rect(
            Rect {
                h: self.border_width,
                y: row.y + row.h,
                ..bounds
            },
            *rule,
        );
    }

    /// Draw the menu and give each option its hit area in the window.
    pub(crate) fn layer<'a>(
        &self,
        text: &mut TextContext,
        area: Rect,
        items: impl ExactSizeIterator<Item = &'a str>,
        (highlighted, selected): (Option<usize>, Option<usize>),
    ) -> HostLayer<usize> {
        let count = items.len();
        let bounds = Rect {
            h: self.shape.height(count),
            w: self.shape.width.unwrap_or(area.w),
            x: 0.0,
            y: 0.0,
        };
        let mut list = DrawListBuilder::default();
        let scale = self.shape.scale(area.w);
        list.transformed(Transform::scale(Pt { x: scale, y: scale }), |list| {
            list.fill_rounded_rect(bounds, self.radius, self.background);
            self.head(list, text, bounds);
            for (index, label) in items.enumerate() {
                let row = self.shape.option(bounds, index);
                let lit = (highlighted == Some(index), selected == Some(index));
                if lit.0 || (lit.1 && matches!(self.options, Options::Marked { .. })) {
                    list.fill_rect(row, self.selected_background);
                }
                self.option(list, text, label, row, lit);
            }
            list.stroke_rounded_rect(bounds, self.radius, self.border, self.border_width);
        });
        HostLayer::new(area, list.finish(), self.shape.hits(area, count))
    }

    /// The list of a dial that selects a mode.
    pub(crate) fn marked(skin: &Skin, title: Option<String>) -> Self {
        let metrics = &skin.dual_ring_knob;
        Self {
            shape: MenuShape {
                head: title.as_ref().map_or(0.0, |title| {
                    let mut text = TextContext::from(skin.text_resources.as_ref());
                    let line = text.shape(title, metrics.menu_title_text, None);
                    line.height()
                        + 2.0 * metrics.menu_title_padding
                        + skin.tree.scope_menu_frame.border_width
                }),
                item_height: metrics.menu_item_height,
                width: Some(metrics.menu_width),
            },
            options: Options::Marked {
                title,
                gap: metrics.menu_gap,
                mark: skin.rgba(metrics.mark_color),
                mark_on: skin.rgba(metrics.mark_on_color),
                padding: metrics.menu_padding,
                role: metrics.menu_text,
                rule: skin.rgba(metrics.menu_rule),
                side: skin.status_dot.dot_size,
                title_color: skin.rgba(metrics.menu_title_text.color),
                title_role: metrics.menu_title_text,
            },
            ..Self::new(skin)
        }
    }

    /// Writes one option of a list at `index` of its rows.
    fn option(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        label: &str,
        row: Rect,
        (highlighted, selected): (bool, bool),
    ) {
        let tone = |lit| if lit { self.selected_text } else { self.text };
        match &self.options {
            Options::Plain(face) => face.label(list, text, label, row, tone(highlighted)),
            Options::Marked {
                role,
                mark,
                mark_on,
                gap,
                padding,
                side,
                ..
            } => {
                let dot = Rect {
                    h: *side,
                    w: *side,
                    x: row.x + padding,
                    y: row.y + (row.h - side) / 2.0,
                };
                list.fill_rect(dot, if selected { *mark_on } else { *mark });
                let x = dot.x + side + gap;
                written((list, text), (label, *role), tone(selected), (x, row));
            }
        }
    }
}

/// Writes a word from this point on, in the middle of a row.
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
        Transform::translate(Pt {
            x,
            y: row.y + (row.h - run.height()) / 2.0,
        }),
        color,
    );
}

pub(crate) fn picker_selected_index(
    value: Option<&ReadValue<'_>>,
    item_count: usize,
) -> Option<usize> {
    let last = item_count.checked_sub(1)?;
    let ReadValue::Scalar(value) = value? else {
        return None;
    };
    value.round().to_usize().map(|index| index.min(last))
}

/// The options of a list that hangs from its face.
pub(crate) fn picker_hits(
    anchor: Rect,
    item_height: f32,
    item_count: usize,
) -> Vec<LayerHit<usize>> {
    let shape = MenuShape::hanging(item_height);
    shape.hits(shape.bounds(anchor, item_count, None), item_count)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::draw::{DrawCmd, Geom};

    #[kithara::test]
    fn option_hit_rectangles_start_below_the_anchor() {
        let anchor = Rect {
            h: 22.0,
            w: 72.0,
            x: 14.0,
            y: 18.0,
        };
        assert_eq!(
            picker_hits(anchor, 20.0, 2)[1].area(),
            Rect {
                h: 20.0,
                w: 72.0,
                x: 14.0,
                y: 60.0,
            }
        );
    }

    #[kithara::test]
    fn routing_menu_uses_the_title_line_and_stays_inside_the_viewport() {
        let skin = crate::builtin::skin();
        let metrics = skin.dual_ring_knob;
        let mut text = TextContext::from(skin.text_resources.as_ref());
        let title = text.shape("ROUTE", metrics.menu_title_text, None);
        let menu = PickerMenu::marked(skin, Some("ROUTE".to_owned()));
        assert_eq!(menu.shape.head, title.height() + 12.0 + 1.0);
        let Options::Marked { side, .. } = menu.options else {
            panic!("marked menu")
        };
        assert_eq!(side, 6.0);
        for (x, y, w, h) in [
            (7.0, 12.0, 200.0, 200.0),
            (160.0, 157.0, 200.0, 200.0),
            (7.0, 12.0, 70.0, 200.0),
            (7.0, 12.0, 200.0, 70.0),
        ] {
            let room = Rect {
                w,
                h,
                x: 7.0,
                y: 12.0,
            };
            let anchor = Rect {
                x,
                y,
                w: 42.0,
                h: 42.0,
            };
            let area = menu.shape.bounds(anchor, 3, Some(room));
            assert!(area.x >= room.x && area.x + area.w <= room.x + room.w);
            assert!(area.y >= room.y && area.y + area.h <= room.y + room.h);
            let items = ["OFF", "SND", "INS"].into_iter();
            let layer = menu.layer(&mut text, area, items, (None, Some(2)));
            let hits = layer.hits();
            let last = hits[2].area();
            assert!(layer.draw().commands().iter().any(|cmd| {
                matches!(cmd, DrawCmd::Fill { geom: Geom::Rect(row), .. }
                    if (area.y + row.y - last.y).abs() < 1e-4
                        && (row.h - last.h).abs() < 1e-4
                        && (row.w - last.w).abs() < 1e-4)
            }));
            if w == 200.0 && h == 200.0 {
                assert_eq!(area.w, 110.0);
                assert_eq!(hits[0].area().y, area.y + menu.shape.head);
                assert_eq!(hits[2].area().h, 26.0);
            }
            for (index, hit) in hits.iter().enumerate() {
                let row = hit.area();
                assert_eq!(*hit.action(), index);
                assert!(row.h > 0.0 && row.y >= area.y && row.y + row.h <= area.y + area.h + 1e-4);
            }
        }
    }
}
