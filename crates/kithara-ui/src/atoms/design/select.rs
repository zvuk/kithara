use crate::{
    atoms::design::quad::{center_y, quad},
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform},
    render::Skin,
    shaping::TextContext,
    skin::{SelectSkin, TextRoleSkin},
};

mod consts {
    /// The chevron a select shows on its closing edge.
    pub(super) const CHEVRON: &str = "\u{2304}";
}

/// A framed box with a word on one edge and a chevron on the other.
#[derive(Clone, PartialEq)]
pub(crate) struct Select {
    background: Rgba,
    chevron: Rgba,
    stroke: Rgba,
    text: Rgba,
    metrics: SelectSkin,
    chevron_role: TextRoleSkin,
    role: TextRoleSkin,
}

/// What a select is handed each frame: the shown label and the full option list
/// used to keep its box wide enough for the longest option.
#[derive(Clone, PartialEq)]
pub(crate) struct SelectData {
    pub(crate) label: String,
    pub(crate) options: Vec<String>,
}

impl Select {
    pub(crate) fn new(skin: &Skin) -> Self {
        let metrics = skin.select;
        Self {
            background: skin.rgba(metrics.background),
            chevron: skin.rgba(metrics.chevron_color),
            chevron_role: TextRoleSkin {
                size: metrics.chevron_size,
                ..metrics.text
            },
            metrics,
            role: metrics.text,
            stroke: skin.rgba(metrics.frame.border),
            text: skin.rgba(metrics.text.color),
        }
    }

    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        label: &str,
        bounds: Rect,
    ) {
        quad(
            list,
            bounds,
            self.metrics.frame,
            self.background,
            self.stroke,
        );
        let run = text.shape(label, self.role, None);
        list.text(
            &run,
            label,
            Transform::translate(Pt {
                x: bounds.x + self.metrics.padding_x,
                y: center_y(bounds, &run),
            }),
            self.text,
        );
        let chevron = text.shape(consts::CHEVRON, self.chevron_role, None);
        list.text(
            &chevron,
            consts::CHEVRON,
            Transform::translate(Pt {
                x: bounds.x + bounds.w - self.metrics.padding_x - chevron.width(),
                y: center_y(bounds, &chevron),
            }),
            self.chevron,
        );
    }

    /// How wide the box has to be to hold any of these options: the longest
    /// label, padding on both edges, and the chevron with its own gap.
    pub(crate) fn width<'a>(
        &self,
        text: &mut TextContext,
        items: impl IntoIterator<Item = &'a str>,
    ) -> f32 {
        let label = items
            .into_iter()
            .map(|item| text.shape(item, self.role, None).width())
            .fold(0.0_f32, f32::max);
        let chevron = text.shape(consts::CHEVRON, self.chevron_role, None).width();
        label + self.metrics.padding_x * 3.0 + chevron
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{DrawListBuilder, Rect, Select, SelectData, TextContext, consts::CHEVRON};
    use crate::{atoms::painter::ControlPainter, builtin, draw::DrawCmd};

    mod consts {
        use super::*;

        pub(super) const BOUNDS: Rect = Rect {
            h: 26.0,
            w: 160.0,
            x: 4.0,
            y: 6.0,
        };
    }

    /// The word starts inside the padding on the opening edge and the chevron
    /// ends inside it on the closing one, so a long word cannot push the
    /// chevron out of the box.
    #[kithara::test]
    fn the_word_and_the_chevron_each_clear_the_padding_on_their_own_edge() {
        let skin = builtin::skin();
        let mut text = TextContext::from(skin.text_resources.as_ref());
        let mut list = DrawListBuilder::default();
        Select::new(skin).paint(&mut list, &mut text, "PRESET", consts::BOUNDS);
        let list = list.finish();

        let [_, _, word, chevron] = list.commands() else {
            panic!("a select must draw its box, its frame, its word and its chevron");
        };
        assert!(matches!(
            word,
            DrawCmd::Text { content, transform, .. }
                if content == "PRESET" && transform.dx == consts::BOUNDS.x + skin.select.padding_x
        ));
        assert!(matches!(
            chevron,
            DrawCmd::Text { content, transform, .. }
                if content == CHEVRON
                    && transform.dx < consts::BOUNDS.x + consts::BOUNDS.w - skin.select.padding_x
        ));
    }

    #[kithara::test]
    fn width_follows_the_longest_option_regardless_of_active_value() {
        let skin = builtin::skin();
        let mut text = TextContext::from(skin.text_resources.as_ref());
        let select = Select::new(skin);
        let longest = select.width(&mut text, ["Scarlett 4i4 USB"]);
        let options = ["A", "Mid", "Scarlett 4i4 USB"];

        assert_eq!(select.width(&mut text, options), longest);
        assert_eq!(select.width(&mut text, ["Scarlett 4i4 USB", "A"]), longest);
        assert!(select.width(&mut text, ["A"]) < longest);

        let owned: Vec<String> = options.iter().map(|item| (*item).to_owned()).collect();
        let short_active = select.measure(
            &mut text,
            &SelectData {
                label: "A".to_owned(),
                options: owned.clone(),
            },
        );
        let long_active = select.measure(
            &mut text,
            &SelectData {
                label: "Scarlett 4i4 USB".to_owned(),
                options: owned.clone(),
            },
        );
        let wider = SelectData {
            label: "Built-in Audio Output (Aggregate)".to_owned(),
            options: owned,
        };
        assert_eq!(short_active.width, longest);
        assert_eq!(long_active.width, longest);
        assert_eq!(
            select.measure(&mut text, &wider).width,
            select.width(&mut text, [wider.label.as_str()])
        );
    }
}
