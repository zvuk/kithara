use masonry::vello::Scene;

use crate::{
    backends::VelloBackend,
    consts,
    draw::{DrawListBuilder, Pt, Rect, Transform, replay},
    render::Skin,
    shaping::TextContext,
};

pub(super) fn hint_pill(skin: &Skin, label: &str, anchor: Rect, viewport: Rect) -> Rect {
    let mut text = TextContext::from(skin.text_resources.as_ref());
    let cased = skin.nav.text.cased(label);
    let run = text.shape(&cased, skin.nav.text, None);
    let w = (run.width() + consts::HINT_PAD_X * 2.0).ceil();
    let h = (run.height() + consts::HINT_PAD_Y * 2.0).ceil();
    let max_x = (viewport.w - w).max(0.0);
    let max_y = (viewport.h - h).max(0.0);
    let x = (anchor.x + anchor.w + consts::HINT_GAP)
        .clamp(0.0, max_x)
        .round();
    let y = (anchor.y + (anchor.h - h) / 2.0).clamp(0.0, max_y).round();
    Rect { x, y, w, h }
}

pub(super) fn paint_hint(scene: &mut Scene, skin: &Skin, label: &str, pill: Rect) {
    let mut text = TextContext::from(skin.text_resources.as_ref());
    let cased = skin.nav.text.cased(label);
    let run = text.shape(&cased, skin.nav.text, None);
    let pop = skin.pop;
    let border_width = pop.frame.border_width;
    let inset = border_width / 2.0;
    let mut list = DrawListBuilder::default();
    list.fill_rounded_rect(pill, pop.frame.radius, skin.rgba(pop.background));
    list.stroke_rounded_rect(
        Rect {
            x: pill.x + inset,
            y: pill.y + inset,
            w: (pill.w - border_width).max(0.0),
            h: (pill.h - border_width).max(0.0),
        },
        pop.frame.radius,
        skin.rgba(pop.frame.border),
        border_width,
    );
    list.text(
        &run,
        &cased,
        Transform::translate(Pt {
            x: pill.x + consts::HINT_PAD_X,
            y: pill.y + (pill.h - run.height()) / 2.0,
        }),
        skin.rgba(skin.nav.text.color),
    );
    replay(&list.finish(), &mut VelloBackend::new(scene));
}
