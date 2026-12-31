/// A rail and a cap, dragged along the rail.
#[derive(kithara_derive::Control)]
#[control(size = skin.fader.size)]
pub(crate) struct Fader;

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;
    use kithara_platform::sync::Arc;
    use num_traits::cast::AsPrimitive;

    use crate::{
        atoms::{design::fader::Fader as Face, painter::Captioned},
        hosts::controls::{Drag, Draws, Grip, Reading},
        ids::InternId,
        interact::{CursorShape, CurvedScalar, recognizers::Track},
        module::{FaderStyle, HitRegion},
        render::{ReadValue, Skin},
    };

    #[derive(Clone, Builder)]
    pub(crate) struct Fader {
        pub(crate) style: FaderStyle,
        pub(crate) curve: Option<(CurvedScalar, Arc<HitRegion>)>,
        pub(crate) label: Option<InternId>,
    }

    pub(crate) fn sample(value: Option<&ReadValue<'_>>) -> Option<f32> {
        match value? {
            ReadValue::Scalar(v) if v.is_finite() => Some(v.clamp(0., 1.).as_()),
            _ => None,
        }
    }

    impl Fader {
        pub(crate) fn bound(&self, ui: &crate::compile::CompiledUi, path: &str) -> Self {
            Self {
                curve: ui.curve(path).map(|(spec, mask)| (spec, Arc::clone(mask))),
                ..self.clone()
            }
        }
    }

    impl Draws for Fader {
        type Painter = Face;

        /// A fader is the fraction it sits at, so one whose endpoint has not
        /// reported a fraction draws nothing rather than a rail at zero.
        fn data(&self, read: Reading<'_>) -> Option<Captioned> {
            Some(Captioned {
                label: self
                    .label
                    .map(|label| read.ctx.ui.resolve(label).to_owned()),
                value: sample(read.value),
            })
        }

        /// The hand grabs a point on the rail, and the value walks in the steps
        /// the skin names rather than in whole pixels.
        fn grip(&self, skin: &Skin, data: &Captioned) -> Grip {
            let Some(value) = data.value else {
                return Grip::None;
            };
            Grip::Drag(
                Drag::builder()
                    .cursor(CursorShape::Grab)
                    .track(Track::AbsoluteHorizontal)
                    .maybe_curve(self.curve.as_ref().map(|(spec, _)| (*spec, value)))
                    .maybe_step(self.curve.is_none().then_some(skin.fader.step))
                    .build(),
            )
        }

        fn painter(&self, skin: &Skin) -> Face {
            Face::new(self.style, skin).with_curve(self.curve.clone())
        }
    }
}
