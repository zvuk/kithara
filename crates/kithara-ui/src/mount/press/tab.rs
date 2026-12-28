use crate::{
    module::TabSide,
    mount::Control,
    size::{Dim, SizeSpec},
    skin::SkinDoc,
};

/// A tab heading one page of a panel: across a strip, or up a rail.
pub(crate) struct Tab {
    pub(crate) side: TabSide,
}

impl Control for Tab {
    fn composes_size(&self) -> bool {
        self.side == TabSide::Left
    }

    fn size(&self, skin: &SkinDoc) -> SizeSpec {
        match self.side {
            TabSide::Top => SizeSpec::new(Dim::Fill, Dim::Fixed(skin.tab_large.height)),
            TabSide::Left => SizeSpec::new(Dim::Fixed(skin.tab_large.rail.width), Dim::Fill),
        }
    }
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;

    use crate::{ids::InternId, module::TabSide};

    #[derive(Builder)]
    pub(crate) struct Tab {
        pub(crate) label: InternId,
        pub(crate) side: TabSide,
    }

    use crate::{
        atoms::{painter::Labelled, tab::TabLarge},
        hosts::controls::{Draws, Grip, Reading},
        render::{ReadValue, Skin},
    };

    impl Draws for Tab {
        type Painter = TabLarge;

        /// A tab heads a page. If its endpoint reports no active state, it
        /// draws nothing instead of rendering at rest.
        fn data(&self, read: Reading<'_>) -> Option<Labelled> {
            let Some(ReadValue::Bool(active)) = read.value else {
                return None;
            };
            Some(Labelled {
                active: *active,
                label: read.ctx.ui.resolve(self.label).to_owned(),
            })
        }

        fn grip(&self, _skin: &Skin, _data: &Labelled) -> Grip {
            Grip::Press
        }

        fn painter(&self, skin: &Skin) -> TabLarge {
            TabLarge::new(self.side, skin)
        }
    }
}
