pub use crate::traits::DecoderMock;

#[cfg(feature = "symphonia")]
pub use symphonia_core::{
    audio::{ChannelLabel, Channels, Position, layouts},
    codecs::audio::{AudioCodecParameters, well_known},
};
