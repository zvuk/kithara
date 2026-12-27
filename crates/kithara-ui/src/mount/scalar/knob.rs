use crate::{module::KnobStyle, mount::Control, size::SizeSpec, skin::SkinDoc};

/// A rotary control dragged along the vertical axis.
pub(crate) struct Knob {
    pub(crate) style: KnobStyle,
}

impl Control for Knob {
    fn size(&self, skin: &SkinDoc) -> SizeSpec {
        match self.style {
            KnobStyle::Small => skin.knob.small_size,
            KnobStyle::Default => skin.knob.size,
            KnobStyle::Medium => skin.knob.medium_size,
            KnobStyle::Large => skin.knob.large_size,
        }
    }
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;
    use num_traits::cast::AsPrimitive;

    use crate::{
        atoms::knob::{Knob as Face, KnobData},
        expand::Binding,
        hosts::controls::{Draws, Reading},
        ids::InternId,
        module::{KnobOrigin, KnobStyle},
        render::{ReadValue, Skin},
    };

    #[derive(Builder)]
    pub(crate) struct Knob<'a> {
        pub(crate) disabled: Option<&'a Binding>,
        pub(crate) label: Option<InternId>,
        pub(crate) origin: KnobOrigin,
        pub(crate) style: KnobStyle,
    }

    pub(crate) fn sample(value: Option<&ReadValue<'_>>) -> Option<f32> {
        match value? {
            ReadValue::Scalar(value) => Some(value.clamp(0.0, 1.0).as_()),
            _ => None,
        }
    }

    impl Draws for Knob<'_> {
        type Painter = Face;

        /// A knob is the fraction it points at, so one whose endpoint has not
        /// reported a fraction draws nothing rather than a dial at rest.
        fn data(&self, read: Reading<'_>) -> Option<KnobData> {
            Some(KnobData {
                disabled: read.ctx.flag(self.disabled),
                label: self
                    .label
                    .map(|label| read.ctx.ui.resolve(label).to_owned()),
                value: sample(read.value),
            })
        }

        fn painter(&self, skin: &Skin) -> Face {
            Face::new(self.style, self.origin, skin)
        }
    }
}
