use kithara_config::Config;
use kithara_stream::{AudioCodec, ContainerFormat};

use crate::{EncodeError, EncodeResult};

/// Default bit rate in bits per second for continuous MP3 sessions.
pub const DEFAULT_MP3_BIT_RATE: u64 = 128_000;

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
    /// Target bit rate in bits per second for lossy codecs (defaults to 128 kbps for MP3).
    pub bit_rate: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionProfile {
    PcmWav,
    Mp3 { bit_rate: u64 },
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

    pub(crate) fn validate_session(&self) -> EncodeResult<SessionProfile> {
        self.validate_audio()?;
        if self.bit_rate == Some(0) {
            return Err(EncodeError::InvalidInput(
                "bit_rate must be > 0, got 0".to_owned(),
            ));
        }
        match (self.codec, self.container) {
            (AudioCodec::Pcm, ContainerFormat::Wav) => Ok(SessionProfile::PcmWav),
            (AudioCodec::Mp3, ContainerFormat::MpegAudio) => {
                if !matches!(self.channels, 1..=2) {
                    return Err(EncodeError::InvalidInput(format!(
                        "MP3 requires 1 or 2 channels, got {}",
                        self.channels
                    )));
                }
                if !matches!(
                    self.sample_rate,
                    8_000 | 11_025 | 12_000 | 16_000 | 22_050 | 24_000 | 32_000 | 44_100 | 48_000
                ) {
                    return Err(EncodeError::InvalidInput(format!(
                        "unsupported MP3 sample_rate {}",
                        self.sample_rate
                    )));
                }
                Ok(SessionProfile::Mp3 {
                    bit_rate: self.bit_rate.unwrap_or(DEFAULT_MP3_BIT_RATE),
                })
            }
            (AudioCodec::Pcm | AudioCodec::Mp3, other) => {
                Err(EncodeError::UnsupportedContainer(other))
            }
            (other, _) => Err(EncodeError::UnsupportedCodec(other)),
        }
    }
}
