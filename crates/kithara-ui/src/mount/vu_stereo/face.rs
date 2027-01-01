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
