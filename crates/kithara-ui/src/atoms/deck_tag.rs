use crate::{
    atoms::{button::VisualState, painter::ControlPainter},
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform},
    hosts::solve::Size,
    module::Deck,
    render::Skin,
    shaping::{GlyphRun, TextContext},
    skin::{ColorRole, TextRoleSkin},
};

mod consts {
    /// How far the square sits inside the role's size.
    pub(super) const SQUARE_INSET: f32 = 3.0;
    /// The gap between the square and the letter.
    pub(super) const LETTER_GAP: f32 = 3.0;
}

/// The letter of one deck, beside the square painted in that deck's hue.
#[derive(Clone, PartialEq)]
pub(crate) struct DeckTag {
    deck: Deck,
    role: TextRoleSkin,
    accent: Rgba,
    hue: Rgba,
    muted: Rgba,
    text: Rgba,
}

/// What a tag paints: gold letter for the tempo master, dimmed when the deck does not sound.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct DeckTagData {
    pub(crate) master: bool,
    pub(crate) active: bool,
}

/// The square and the letter, measured as one row.
struct Content {
    run: GlyphRun,
    side: f32,
    size: Size,
}

impl DeckTag {
    pub(crate) fn new(deck: Deck, skin: &Skin) -> Self {
        let role = skin.deck_tag.text;
        Self {
            deck,
            role,
            accent: skin.rgba(ColorRole::Accent),
            hue: skin.rgba(deck.hue()),
            muted: skin.rgba(ColorRole::Muted),
            text: skin.rgba(role.color),
        }
    }

    fn content(&self, text: &mut TextContext) -> Content {
        let run = text.shape(self.deck.letter(), self.role, None);
        let side = self.role.size - consts::SQUARE_INSET;
        let size = Size::new(side + consts::LETTER_GAP + run.width(), self.role.size);
        Content { run, side, size }
    }

    fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: DeckTagData,
        bounds: Rect,
    ) {
        let content = self.content(text);
        let origin_x = bounds.x + (bounds.w - content.size.width) / 2.0;
        let origin_y = bounds.y + (bounds.h - content.size.height) / 2.0;
        let square = Rect {
            h: content.side,
            w: content.side,
            x: origin_x,
            y: origin_y + (content.size.height - content.side) / 2.0,
        };
        list.fill_rounded_rect(square, 0.0, self.hue);
        list.text(
            &content.run,
            self.deck.letter(),
            Transform::translate(Pt {
                x: square.x + square.w + consts::LETTER_GAP,
                y: origin_y + (content.size.height - content.run.height()) / 2.0,
            }),
            match (data.active, data.master) {
                (false, _) => self.muted,
                (true, true) => self.accent,
                (true, false) => self.text,
            },
        );
    }
}

impl ControlPainter for DeckTag {
    type Data = DeckTagData;

    fn draw(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &DeckTagData,
        bounds: Rect,
        _state: VisualState,
    ) {
        self.paint(list, text, *data, bounds);
    }

    fn measure(&self, text: &mut TextContext, _data: &DeckTagData) -> Size {
        self.content(text).size
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        draw::{DrawCmd, DrawListBuilder, Geom, Paint, Rect},
        shaping::TextContext,
    };

    fn bounds() -> Rect {
        Rect {
            h: 24.0,
            w: 40.0,
            x: 4.0,
            y: 8.0,
        }
    }

    fn commands(deck: Deck, data: DeckTagData) -> Vec<DrawCmd> {
        let skin = builtin::skin();
        let mut text = TextContext::from(skin.text_resources.as_ref());
        let mut builder = DrawListBuilder::default();
        DeckTag::new(deck, skin).draw(&mut builder, &mut text, &data, bounds(), VisualState::Idle);
        builder.finish().commands().to_vec()
    }

    fn measured(deck: Deck, data: DeckTagData) -> Size {
        let skin = builtin::skin();
        let mut text = TextContext::from(skin.text_resources.as_ref());
        DeckTag::new(deck, skin).measure(&mut text, &data)
    }

    #[kithara::test]
    fn deck_tag_paints_the_square_in_its_deck_hue_and_the_letter_beside_it() {
        let skin = builtin::skin();
        let role = skin.deck_tag.text;
        let side = role.size - 3.0;
        let data = DeckTagData {
            master: false,
            active: true,
        };
        for deck in [Deck::A, Deck::B, Deck::C, Deck::D] {
            let painted = commands(deck, data);
            let [fill, letter] = painted.as_slice() else {
                panic!("a deck tag paints its square and then its letter: {painted:?}");
            };
            let DrawCmd::Fill {
                geom: Geom::Rect(square),
                paint: Paint::Solid(color),
            } = fill
            else {
                panic!("the first command is the square fill: {fill:?}");
            };
            assert_eq!(square.w, side);
            assert_eq!(square.h, side);
            assert_eq!(*color, skin.rgba(deck.hue()));
            let DrawCmd::Text {
                content,
                color,
                transform,
                ..
            } = letter
            else {
                panic!("the second command is the letter: {letter:?}");
            };
            assert!(content == deck.letter());
            assert_eq!(*color, skin.rgba(role.color));
            assert!(transform.dx >= square.x + square.w + 3.0);
        }
    }

    #[kithara::test]
    fn deck_tag_hues_differ_from_each_other_and_from_the_active_colour() {
        let skin = builtin::skin();
        let data = DeckTagData {
            master: false,
            active: true,
        };
        let mut hues = Vec::new();
        for deck in [Deck::A, Deck::B, Deck::C, Deck::D] {
            let painted = commands(deck, data);
            let [fill, _] = painted.as_slice() else {
                panic!("a deck tag paints its square and then its letter: {painted:?}");
            };
            let DrawCmd::Fill {
                paint: Paint::Solid(color),
                ..
            } = fill
            else {
                panic!("the first command is the square fill: {fill:?}");
            };
            hues.push(*color);
        }
        let accent = skin.rgba(ColorRole::Accent);
        for (index, hue) in hues.iter().enumerate() {
            assert_ne!(*hue, accent);
            for other in &hues[index + 1..] {
                assert_ne!(hue, other);
            }
        }
    }

    #[kithara::test]
    fn deck_tag_master_letter_is_gold_and_its_square_is_not() {
        let skin = builtin::skin();
        let deck = Deck::A;
        let painted = commands(
            deck,
            DeckTagData {
                master: true,
                active: true,
            },
        );
        let [fill, letter] = painted.as_slice() else {
            panic!("a deck tag paints its square and then its letter: {painted:?}");
        };
        let DrawCmd::Fill {
            paint: Paint::Solid(square),
            ..
        } = fill
        else {
            panic!("the first command is the square fill: {fill:?}");
        };
        let DrawCmd::Text { color, .. } = letter else {
            panic!("the second command is the letter: {letter:?}");
        };
        let gold = skin.rgba(ColorRole::Accent);
        let hue = skin.rgba(deck.hue());
        assert_eq!(*color, gold);
        assert_eq!(*square, hue);
        assert_ne!(*square, gold);
    }

    #[kithara::test]
    fn deck_tag_dimmed_keeps_its_size_and_hue() {
        let skin = builtin::skin();
        let deck = Deck::B;
        let full = DeckTagData {
            master: true,
            active: true,
        };
        let dimmed = DeckTagData {
            master: true,
            active: false,
        };
        assert_eq!(measured(deck, dimmed), measured(deck, full));

        let sounding = commands(deck, full);
        let quiet = commands(deck, dimmed);
        let [full_fill, _] = sounding.as_slice() else {
            panic!("a deck tag paints its square and then its letter: {sounding:?}");
        };
        let [dim_fill, dim_letter] = quiet.as_slice() else {
            panic!("a deck tag paints its square and then its letter: {quiet:?}");
        };
        let DrawCmd::Fill {
            geom: Geom::Rect(full_square),
            paint: Paint::Solid(full_color),
        } = full_fill
        else {
            panic!("the first command is the square fill: {full_fill:?}");
        };
        let DrawCmd::Fill {
            geom: Geom::Rect(dim_square),
            paint: Paint::Solid(dim_color),
        } = dim_fill
        else {
            panic!("the first command is the square fill: {dim_fill:?}");
        };
        assert_eq!(dim_square, full_square);
        assert_eq!(dim_color, full_color);
        assert_eq!(*dim_color, skin.rgba(deck.hue()));
        let DrawCmd::Text { color, .. } = dim_letter else {
            panic!("the second command is the letter: {dim_letter:?}");
        };
        assert_eq!(*color, skin.rgba(ColorRole::Muted));
    }

    #[kithara::test]
    fn deck_tag_letters_take_the_same_room() {
        let data = DeckTagData::default();
        assert_eq!(measured(Deck::A, data), measured(Deck::D, data));
    }
}
