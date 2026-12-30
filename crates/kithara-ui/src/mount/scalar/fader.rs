/// A rail and a cap, dragged along the rail.
#[derive(kithara_derive::Control)]
#[control(size = skin.fader.size)]
pub(crate) struct Fader;

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;

    use crate::{ids::InternId, module::FaderStyle};

    #[derive(Clone, Builder)]
    pub(crate) struct Fader {
        pub(crate) style: FaderStyle,
        pub(crate) curve: Option<(crate::interact::CurvedScalar, crate::module::HitRegion)>,
        pub(crate) label: Option<InternId>,
    }

    use num_traits::cast::AsPrimitive;

    use crate::{
        atoms::{design::fader::Fader as Face, painter::Captioned},
        hosts::controls::{Drag, Draws, Grip, Reading},
        interact::{CursorShape, recognizers::Track},
        render::{ReadValue, Skin},
    };

    impl Fader {
        pub(crate) fn bound(&self, ui: &crate::compile::CompiledUi, path: &str) -> Self {
            Self {
                curve: ui.curve(path).map(|(spec, mask)| (spec, mask.clone())),
                ..self.clone()
            }
        }
    }

    impl Draws for Fader {
        type Painter = Face;

        /// A fader is the fraction it sits at, so one whose endpoint has not
        /// reported a fraction draws nothing rather than a rail at zero.
        fn data(&self, read: Reading<'_>) -> Option<Captioned> {
            let Some(ReadValue::Scalar(value)) = read.value else {
                return None;
            };
            if self.curve.is_some() && !value.is_finite() {
                return None;
            }
            Some(Captioned {
                label: self
                    .label
                    .map(|label| read.ctx.ui.resolve(label).to_owned()),
                value: value.clamp(0.0, 1.0).as_(),
            })
        }

        /// The hand grabs a point on the rail, and the value walks in the steps
        /// the skin names rather than in whole pixels.
        fn grip(&self, skin: &Skin, data: &Captioned) -> Grip {
            Grip::Drag(
                Drag::builder()
                    .cursor(CursorShape::Grab)
                    .track(Track::AbsoluteHorizontal)
                    .maybe_curve(self.curve.as_ref().map(|(spec, _)| (*spec, data.value)))
                    .maybe_step(self.curve.is_none().then_some(skin.fader.step))
                    .build(),
            )
        }

        fn painter(&self, skin: &Skin) -> Face {
            Face::new(self.style, skin).with_curve(self.curve.clone())
        }
    }
}
