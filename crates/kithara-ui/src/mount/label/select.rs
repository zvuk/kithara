/// A labelled picker the document opens.
#[derive(kithara_derive::Control)]
#[control(size = skin.select.size)]
pub(crate) struct Select;

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;

    use crate::ids::InternId;

    #[derive(Builder)]
    pub(crate) struct Select<'a> {
        pub(crate) label: InternId,
        pub(crate) options: &'a [InternId],
    }

    use crate::{
        atoms::design::select::{Select as Face, SelectData},
        hosts::controls::{Draws, Reading},
        render::{ReadValue, Skin},
    };

    impl Draws for Select<'_> {
        type Painter = Face;

        /// A select shows the bound word, or the declared label, or the first
        /// option when that label is empty. The option list rides along so the
        /// box is measured against every option rather than the word on show.
        fn data(&self, read: Reading<'_>) -> Option<SelectData> {
            let declared = read.ctx.ui.resolve(self.label);
            let label = match read.value {
                Some(ReadValue::Text(value)) => (*value).to_owned(),
                _ if !declared.is_empty() => declared.to_owned(),
                _ => self
                    .options
                    .first()
                    .map(|item| read.ctx.ui.resolve(*item).to_owned())
                    .unwrap_or_default(),
            };
            let options = self
                .options
                .iter()
                .map(|item| read.ctx.ui.resolve(*item).to_owned())
                .collect();
            Some(SelectData { label, options })
        }

        fn painter(&self, skin: &Skin) -> Face {
            Face::new(skin)
        }
    }
}
