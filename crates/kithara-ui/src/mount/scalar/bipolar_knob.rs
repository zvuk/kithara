use crate::{mount::Control, size::SizeSpec, skin::SkinDoc};

/// A rotary control with a detent in the middle of its two directions.
pub(crate) struct BipolarKnob {
    pub(crate) labelled: bool,
}

impl Control for BipolarKnob {
    fn size(&self, skin: &SkinDoc) -> SizeSpec {
        if self.labelled {
            skin.bipolar_knob.labelled_size
        } else {
            skin.bipolar_knob.size
        }
    }
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;

    use crate::{
        atoms::knob::{BipolarKnob as Face, BipolarKnobData, reported},
        expand::Binding,
        hosts::controls::{Draws, Reading},
        ids::InternId,
        render::{ReadValue, Skin},
    };

    #[derive(Builder)]
    pub(crate) struct BipolarKnob<'a> {
        pub(crate) codes: Option<&'a [InternId; 3]>,
        pub(crate) disabled: Option<&'a Binding>,
        pub(crate) dot: bool,
        pub(crate) label: Option<InternId>,
    }

    /// The position the dial shows, or nothing for a read that is missing or
    /// off the travel.
    pub(crate) fn position(value: Option<&ReadValue<'_>>) -> Option<f32> {
        match value? {
            ReadValue::Scalar(value) => reported(*value),
            _ => None,
        }
    }

    impl Draws for BipolarKnob<'_> {
        type Painter = Face;

        fn data(&self, read: Reading<'_>) -> Option<BipolarKnobData> {
            let text = |id: InternId| read.ctx.ui.resolve(id).to_owned();
            Some(BipolarKnobData {
                codes: self.codes.map(|codes| codes.map(text)),
                disabled: read.ctx.flag(self.disabled),
                dot: self.dot,
                label: self.label.map(text),
                position: position(read.value),
            })
        }

        fn painter(&self, skin: &Skin) -> Face {
            Face::new(skin)
        }
    }
}
