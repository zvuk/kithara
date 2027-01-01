use crate::{module::VuStereoStyle, mount::Control, size::SizeSpec, skin::SkinDoc};

/// A horizontal pair of level bars. Main adds a volume cap.
pub(crate) struct VuStereo {
    pub(crate) style: VuStereoStyle,
}

impl Control for VuStereo {
    fn size(&self, skin: &SkinDoc) -> SizeSpec {
        match self.style {
            VuStereoStyle::Main => skin.vu_stereo.size,
            VuStereoStyle::Recorder => skin.vu_stereo.recorder_size,
        }
    }
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use crate::{
        atoms::vu::StereoMeter,
        hosts::controls::{Drag, Draws, Grip, Reading},
        interact::{CursorShape, recognizers::Track},
        module::VuStereoStyle,
        render::{Skin, StereoLevels},
    };

    pub(crate) struct VuStereo {
        pub(crate) style: VuStereoStyle,
    }

    impl Draws for VuStereo {
        type Painter = StereoMeter;

        fn data(&self, read: Reading<'_>) -> Option<StereoLevels> {
            super::super::vu_vertical::stereo_levels(read.value)
        }

        fn grip(&self, _skin: &Skin, _data: &StereoLevels) -> Grip {
            match self.style {
                VuStereoStyle::Recorder => Grip::None,
                VuStereoStyle::Main => Grip::Drag(
                    Drag::builder()
                        .cursor(CursorShape::ResizeH)
                        .track(Track::AbsoluteHorizontal)
                        .build(),
                ),
            }
        }

        fn painter(&self, skin: &Skin) -> StereoMeter {
            match self.style {
                VuStereoStyle::Recorder => StereoMeter::recorder(skin),
                VuStereoStyle::Main => StereoMeter::new(skin),
            }
        }
    }
}

#[cfg(test)]
mod tests;
