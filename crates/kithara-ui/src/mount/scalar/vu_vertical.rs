use crate::{module::VuVerticalStyle, mount::Control, size::SizeSpec, skin::SkinDoc};

/// A vertical pair of level bars with a volume cap.
pub(crate) struct VuVertical {
    pub(crate) style: VuVerticalStyle,
}

impl Control for VuVertical {
    fn size(&self, skin: &SkinDoc) -> SizeSpec {
        match self.style {
            VuVerticalStyle::Standalone => skin.vu_vertical.size,
            VuVerticalStyle::Layout => skin.vu_vertical.layout_size,
        }
    }
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(super) fn stereo_levels(
    value: Option<&crate::render::ReadValue<'_>>,
) -> Option<crate::render::StereoLevels> {
    match value {
        Some(crate::render::ReadValue::Stereo(levels)) => Some(*levels),
        _ => None,
    }
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;

    #[derive(Builder)]
    pub(crate) struct VuVertical {
        pub(crate) ticks: bool,
    }

    use crate::{
        atoms::vu::VerticalVu,
        hosts::controls::{Drag, Draws, Grip, Reading},
        interact::{CursorShape, recognizers::Track},
        render::{Skin, StereoLevels},
    };

    impl Draws for VuVertical {
        type Painter = VerticalVu;

        fn data(&self, read: Reading<'_>) -> Option<StereoLevels> {
            super::stereo_levels(read.value)
        }

        fn grip(&self, _skin: &Skin, _data: &StereoLevels) -> Grip {
            Grip::Drag(
                Drag::builder()
                    .cursor(CursorShape::ResizeV)
                    .track(Track::AbsoluteVertical)
                    .build(),
            )
        }

        fn painter(&self, skin: &Skin) -> VerticalVu {
            VerticalVu::new(self.ticks, skin)
        }
    }
}

#[cfg(all(test, any(feature = "iced", feature = "masonry")))]
mod tests {
    use kithara_test_utils::kithara;

    use super::stereo_levels;
    use crate::render::{ReadValue, StereoLevels};

    #[kithara::test]
    fn stereo_levels_reads_only_stereo_values() {
        let levels = StereoLevels {
            l: 0.25,
            r: 0.5,
            volume: 0.75,
        };
        assert_eq!(
            stereo_levels(Some(&ReadValue::Stereo(levels))),
            Some(levels)
        );
        assert_eq!(stereo_levels(None), None);
        assert_eq!(stereo_levels(Some(&ReadValue::Bool(true))), None);
    }
}
