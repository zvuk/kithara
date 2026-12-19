use crate::{
    module::ButtonStyle,
    mount::Control,
    size::{Dim, SizeSpec},
    skin::SkinDoc,
};

/// A pressable button, worded and optionally iconed by the document.
pub(crate) struct Button {
    pub(crate) style: ButtonStyle,
}

impl Control for Button {
    fn size(&self, skin: &SkinDoc) -> SizeSpec {
        match self.style {
            ButtonStyle::VisNav => square(skin.vis.nav_cell_size),
            ButtonStyle::MicroPrimary => square(skin.button.micro_size),
            ButtonStyle::Default | ButtonStyle::Transport | ButtonStyle::TransportPrimary => {
                skin.button.size
            }
        }
    }
}

fn square(side: f32) -> SizeSpec {
    SizeSpec::new(Dim::Fixed(side), Dim::Fixed(side))
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;

    use crate::{ids::InternId, layout::FrameSides};

    #[derive(Builder)]
    pub(crate) struct Button {
        pub(crate) style: ButtonStyle,
        pub(crate) label: InternId,
        pub(crate) active_label: Option<InternId>,
        pub(crate) frame: Option<FrameSides>,
        pub(crate) icon: Option<IconName>,
    }

    use crate::{
        atoms::{
            button::{Button as Face, ButtonConfig, ButtonLabel},
            painter::ButtonData,
        },
        hosts::{
            controls::{Draws, Grip, Reading},
            icons::Mark,
        },
        module::{ButtonStyle, IconName},
        render::{ReadValue, Skin},
    };

    /// The icon a button shows at rest, and the one it swaps in while active.
    /// One style changes its icon along with its word, so both are resolved
    /// together and a button that flips repaints instead of being rebuilt.
    struct Marks {
        active: Option<Mark>,
        idle: Option<Mark>,
    }

    /// What a button draws once its style has had its say about the document's
    /// icon. The style that names its own icon answers differently for each
    /// state; the rest answer the same either way.
    fn mark(style: ButtonStyle, icon: Option<IconName>, active: bool) -> Option<Mark> {
        if style == ButtonStyle::MicroPrimary {
            return if active {
                IconName::Pause
            } else {
                IconName::Play
            }
            .mark();
        }
        icon.and_then(IconName::mark)
    }

    impl Draws for Button {
        type Painter = Face;

        /// A button always draws. Unlike a switch, an unset endpoint renders
        /// at rest instead of empty. Pressing it sets the first value.
        fn data(&self, read: Reading<'_>) -> Option<ButtonData> {
            Some(ButtonData {
                active: matches!(read.value, Some(ReadValue::Bool(true))),
                label: ButtonLabel {
                    active: self
                        .active_label
                        .map(|label| read.ctx.ui.resolve(label).to_owned()),
                    label: read.ctx.ui.resolve(self.label).to_owned(),
                },
            })
        }

        fn grip(&self, _skin: &Skin, _data: &ButtonData) -> Grip {
            Grip::Press
        }

        fn painter(&self, skin: &Skin) -> Face {
            let icon = self.icon;
            let marks = Marks {
                active: mark(self.style, icon, true),
                idle: mark(self.style, icon, false),
            };
            Face::new(
                ButtonConfig::builder()
                    .maybe_frame(self.frame)
                    .maybe_mark(marks.idle)
                    .style(self.style)
                    .build(),
                marks.active,
                skin,
            )
        }
    }

    #[cfg(test)]
    mod tests {
        use kithara_test_utils::kithara;

        use super::{ButtonStyle, IconName, Mark, mark};

        /// The style that names its own icon keeps it. All other styles draw
        /// the authored art directly.
        #[kithara::test]
        fn micro_primary_keeps_its_forced_lucide_icon() {
            assert!(matches!(
                mark(ButtonStyle::MicroPrimary, Some(IconName::PlayReverse), false),
                Some(glyph @ Mark::Glyph(_)) if IconName::Play.mark() == Some(glyph)
            ));
        }

        #[kithara::test]
        fn authored_art_reaches_a_button_as_an_outline() {
            assert!(matches!(
                mark(ButtonStyle::Default, Some(IconName::PlayReverse), false),
                Some(Mark::Outline(_))
            ));
        }
    }
}
