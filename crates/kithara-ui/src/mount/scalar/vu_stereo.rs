/// A horizontal pair of level bars with a volume cap.
#[derive(kithara_derive::Control)]
#[control(size = skin.vu_stereo.size)]
pub(crate) struct VuStereo;

#[cfg(any(feature = "iced", feature = "masonry"))]
mod host {
    use super::{super::vu_vertical::stereo_levels, VuStereo};
    use crate::{
        atoms::vu::StereoMeter,
        hosts::controls::{Drag, Draws, Grip, Reading},
        interact::{CursorShape, recognizers::Track},
        render::{Skin, StereoLevels},
    };

    impl Draws for VuStereo {
        type Painter = StereoMeter;

        fn data(&self, read: Reading<'_>) -> Option<StereoLevels> {
            stereo_levels(read.value)
        }

        fn grip(&self, _skin: &Skin, _data: &StereoLevels) -> Grip {
            Grip::Drag(
                Drag::builder()
                    .cursor(CursorShape::ResizeH)
                    .track(Track::AbsoluteHorizontal)
                    .build(),
            )
        }

        fn painter(&self, skin: &Skin) -> StereoMeter {
            StereoMeter::new(skin)
        }
    }
}
