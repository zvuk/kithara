//! Format-reader adapters shared by software decoding and native MPEG audio.
//! Native decoders use the in-tree MPEG demuxer with their own frame codec;
//! software codec registration and general source probing have separate owners.

pub(crate) mod adapter;
pub(crate) mod adts;
#[cfg(feature = "symphonia")]
mod codec;
pub(crate) mod demuxer;
mod error;
#[cfg(any(feature = "symphonia", android_backend))]
pub(crate) mod layout;
#[cfg(feature = "symphonia")]
mod open;
mod packets;
#[cfg(all(test, feature = "symphonia", not(target_arch = "wasm32")))]
mod tests;
pub(crate) mod track;

#[cfg(all(feature = "symphonia", any(test, feature = "mock")))]
pub(crate) use codec::reversed_stereo;
#[cfg(feature = "symphonia")]
pub use codec::{Admission, PcmFormat};
#[cfg(feature = "symphonia")]
pub(crate) use codec::{SymphoniaCodec, SymphoniaConfig, TypedDecoder};
pub(crate) use demuxer::SymphoniaDemuxer;
#[cfg(feature = "symphonia")]
pub(crate) use open::FileOpen;
