/// The square in a deck's hue and the deck's letter.
#[derive(kithara_derive::Control)]
#[control(size = skin.deck_tag.size)]
pub(crate) struct DeckTag;

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;

    use crate::{
        atoms::deck_tag::{DeckTag as Face, DeckTagData},
        expand::Binding,
        hosts::controls::{Draws, Reading},
        module::Deck,
        render::Skin,
    };

    #[derive(Builder)]
    pub(crate) struct DeckTag<'a> {
        pub(crate) deck: Deck,
        pub(crate) master: Option<&'a Binding>,
        pub(crate) active: Option<&'a Binding>,
    }

    impl Draws for DeckTag<'_> {
        type Painter = Face;

        fn data(&self, read: Reading<'_>) -> Option<DeckTagData> {
            Some(DeckTagData {
                master: read.ctx.flag(self.master),
                active: self
                    .active
                    .is_none_or(|binding| read.ctx.flag(Some(binding))),
            })
        }

        fn painter(&self, skin: &Skin) -> Face {
            Face::new(self.deck, skin)
        }
    }
}
