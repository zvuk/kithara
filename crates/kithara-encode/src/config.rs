use kithara_config::Config;
use kithara_stream::{AudioCodec, ContainerFormat};

use crate::{EncodeError, EncodeResult};

/// Audio format and packetization for one continuous encoding session.
#[derive(Clone, Debug, Config)]
#[config(fields(value))]
#[non_exhaustive]
pub struct EncodeConfig {
    /// Codec written by the encoder session.
    #[config(builder(default = AudioCodec::Pcm))]
    pub codec: AudioCodec,
    /// Container written by the container session.
    #[config(builder(default = ContainerFormat::Wav))]
    pub container: ContainerFormat,
    /// Number of interleaved source channels.
    pub channels: u16,
    /// Source sample rate in Hz.
    pub sample_rate: u32,
    /// PCM frames carried by each portable access unit.
    #[config(builder(default = 1_024))]
    pub packet_frames: usize,
}

pub(crate) fn validate_sample_rate_and_channels(
    sample_rate: u32,
    channels: u16,
) -> EncodeResult<()> {
    if sample_rate == 0 {
        return Err(EncodeError::InvalidInput(
            "sample_rate must be > 0, got 0".to_owned(),
        ));
    }
    if channels == 0 {
        return Err(EncodeError::InvalidInput(
            "channels must be > 0, got 0".to_owned(),
        ));
    }
    Ok(())
}

impl EncodeConfig {
    pub(crate) fn validate_audio(&self) -> EncodeResult<()> {
        validate_sample_rate_and_channels(self.sample_rate, self.channels)?;
        if self.packet_frames == 0 {
            return Err(EncodeError::InvalidInput(
                "packet_frames must be > 0, got 0".to_owned(),
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_pcm_wav(&self) -> EncodeResult<()> {
        self.validate_audio()?;
        if self.codec != AudioCodec::Pcm {
            return Err(EncodeError::UnsupportedCodec(self.codec));
        }
        if self.container != ContainerFormat::Wav {
            return Err(EncodeError::UnsupportedContainer(self.container));
        }
        Ok(())
    }
}
