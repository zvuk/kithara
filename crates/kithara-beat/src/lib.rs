mod detector;
#[cfg(feature = "dsp")]
mod dsp;
mod grid;
mod mark;
#[cfg(feature = "nn")]
mod nn;

#[cfg(feature = "mock")]
pub use detector::BeatDetectorMock;
pub use detector::{BeatDetectError, BeatDetector};
#[cfg(feature = "dsp")]
pub use dsp::{SpectralBeats, Tempo, TempoError, TempoPatch, TempoPatchError};
pub use grid::{
    BeatGridError, BeatGridModel, BeatGridState, GridBeat, RawBeatGrid, SCHEMA_VERSION,
};
#[cfg(all(test, any(feature = "nn", feature = "dsp")))]
pub(crate) use kithara_test_utils::bufpool as test_pools;
pub use mark::{BeatMark, RawBeats};
#[cfg(feature = "embed-model")]
pub use nn::{BEAT_MODEL_BYTES, BEAT_MODEL_TAG, MEL_MODEL_BYTES};
#[cfg(feature = "nn")]
pub use nn::{
    BeatBackend, BeatConfig, BeatConfigPatch, BeatError, BeatThis, PreparedMelLayout,
    PreparedMelWindow,
};
#[cfg(feature = "cuda")]
pub use ort;
mod consts;

#[cfg(all(doctest, feature = "dsp"))]
#[doc = include_str!("../README.md")]
mod readme {}
