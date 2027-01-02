#[cfg(all(
    not(target_arch = "wasm32"),
    feature = "beat-nn",
    any(feature = "beat-cuda", all(test, feature = "beat-nn-small"))
))]
mod batch;
mod build;
#[cfg(feature = "beat-dsp")]
mod dsp;
mod kind;
#[cfg(feature = "beat-nn")]
mod nn;

pub(crate) use build::build_detector;
pub(crate) use kind::{BeatDetectorKind, consts::SELECTED_DETECTOR};
