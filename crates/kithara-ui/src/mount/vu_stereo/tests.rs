#![cfg(any(feature = "iced", feature = "masonry"))]

use kithara_test_utils::kithara;

use super::host::VuStereo;
use crate::{
    builtin,
    hosts::controls::{Draws, Grip},
    module::VuStereoStyle,
    render::StereoLevels,
};

fn levels() -> StereoLevels {
    StereoLevels {
        l: 0.5,
        r: 0.25,
        volume: 1.0,
    }
}

#[kithara::test]
fn recorder_face_has_no_drag_grip() {
    let skin = builtin::skin();
    let recorder = VuStereo {
        style: VuStereoStyle::Recorder,
    };
    let main = VuStereo {
        style: VuStereoStyle::Main,
    };

    assert!(matches!(recorder.grip(skin, &levels()), Grip::None));
    assert!(matches!(main.grip(skin, &levels()), Grip::Drag(_)));
}
