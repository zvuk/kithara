#![forbid(unsafe_code)]

//! Build-time generated audio test assets.
//!
//! Asset declarations live in `kithara-fixture-gen`, compile only into this
//! crate's build script, and never enter the library. Fixture providers read prepared inputs
//! for test parameters; signal primitives also support assertions and their own
//! tests.

/// Native fixture generation is opt-in through `native-fixtures`: every native
/// accessor reads its prepared entry from the host store, which the browser
/// cannot reach. Portable signals and prepared inputs compile without it;
/// the wasm lane reaches encoded fixtures through `SignalAsset` over HTTP.
#[cfg(all(feature = "native-fixtures", not(target_arch = "wasm32")))]
pub mod asset;
#[cfg(all(feature = "native-fixtures", not(target_arch = "wasm32")))]
pub mod assets;
#[cfg(all(feature = "native-fixtures", not(target_arch = "wasm32")))]
pub mod fixtures;
#[cfg(all(feature = "native-fixtures", not(target_arch = "wasm32")))]
pub mod hls;
#[cfg(all(feature = "native-fixtures", not(target_arch = "wasm32")))]
pub mod reference;
#[cfg(all(feature = "native-fixtures", not(target_arch = "wasm32")))]
use kithara_fixture_media::hls_manifest;
/// The two shapes an MP3 fixture takes: as encoded, and with its Xing/Info
/// frame dropped so the byte length is the only record of duration.
pub mod mp3;
pub mod portable;
#[cfg(all(feature = "native-fixtures", not(target_arch = "wasm32")))]
pub mod seeds;
pub mod signal_asset;
#[cfg(all(feature = "native-fixtures", not(target_arch = "wasm32")))]
pub mod store;

#[cfg(all(feature = "hls-inputs", not(target_arch = "wasm32")))]
pub use fixtures::hls as hls_fixtures;
#[cfg(all(feature = "native-fixtures", not(target_arch = "wasm32")))]
pub use fixtures::{
    analysis as analysis_fixtures, beat as analysis_beat_fixtures,
    integration as integration_fixtures, mock as mock_fixtures, play as play_fixtures,
    stretch as stretch_fixtures, unit as unit_fixtures,
};
#[cfg(all(feature = "hls-inputs", not(target_arch = "wasm32")))]
pub use kithara_fixture_media::variant_input;
/// The gapless request shape and the signals are shared with wasm; the
/// native-only fMP4 muxer is gated inside the module with the encoder types it
/// consumes.
pub use kithara_fixture_media::{fmp4, signal};
pub use mp3::{Mp3Shape, headerless_bitrate_change, without_xing_frame};
pub use signal_asset::SignalAsset;
mod consts;

#[cfg(all(doctest, feature = "encoded"))]
#[doc = include_str!("../README.md")]
mod readme {}
