use std::mem::size_of;

use kithara_stream::ContainerFormat;

use super::CodecTiming;
use crate::{
    EncodeConfig, EncodeError, EncodeResult, EncodedAccessUnit,
    config::SessionProfile,
    wav::{WAV_HEADER_BYTES, pcm_f32_wav_header},
};

/// One container write at an absolute byte offset.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerWrite {
    /// Bytes to write at `offset`.
    pub bytes: Vec<u8>,
    /// Absolute byte offset in the output resource.
    pub offset: u64,
}

/// Final writes and length for a completed container.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerFinish {
    /// Final writes produced after the payload length is known.
    pub writes: Vec<ContainerWrite>,
    /// Complete container length in bytes.
    pub final_len: u64,
}

/// Continuous container writer for encoded access units.
#[derive(Debug)]
pub struct ContainerSession {
    inner: ContainerInner,
}

#[derive(Debug)]
enum ContainerInner {
    Wav(WavContainer),
    MpegAudio(super::mpeg_audio::MpegAudioContainer),
}

#[derive(Debug)]
struct WavContainer {
    block_align: u16,
    config: EncodeConfig,
    data_bytes: u64,
    next_frame: u64,
}

impl ContainerSession {
    /// Open the container selected by `config`.
    ///
    /// # Errors
    ///
    /// Returns typed unsupported-profile errors or rejects arithmetic that
    /// cannot be represented by the selected container.
    pub fn new(config: &EncodeConfig) -> EncodeResult<Self> {
        match config.validate_session()? {
            SessionProfile::PcmWav => Ok(Self {
                inner: ContainerInner::Wav(WavContainer::new(config)?),
            }),
            SessionProfile::Mp3 { bit_rate } => Ok(Self {
                inner: ContainerInner::MpegAudio(super::mpeg_audio::MpegAudioContainer::new(
                    config.sample_rate,
                    config.channels,
                    bit_rate,
                )?),
            }),
        }
    }

    /// Place one access unit in the container.
    ///
    /// # Errors
    ///
    /// Rejects discontinuous timestamps, malformed access units, and data
    /// that cannot fit in the selected container.
    pub fn push(&mut self, unit: EncodedAccessUnit) -> EncodeResult<Vec<ContainerWrite>> {
        match &mut self.inner {
            ContainerInner::Wav(wav) => wav.push(unit),
            ContainerInner::MpegAudio(mpeg) => mpeg.push(unit),
        }
    }

    /// Finish the container and return the complete byte length.
    ///
    /// MPEG audio containers require [`Self::finish_with_timing`] so encoder
    /// delay and trailing padding are never silently dropped.
    ///
    /// # Errors
    ///
    /// Returns an error when the final container fields cannot be represented
    /// or when called on an MPEG audio container without timing.
    pub fn finish(self) -> EncodeResult<ContainerFinish> {
        match self.inner {
            ContainerInner::Wav(wav) => wav.finish(CodecTiming::default()),
            ContainerInner::MpegAudio(_) => Err(EncodeError::InvalidInput(
                "MPEG audio container requires finish_with_timing(timing)".to_owned(),
            )),
        }
    }

    /// Finish the container using codec timing for delay and padding tags.
    ///
    /// # Errors
    ///
    /// Returns an error when the final container fields cannot be represented.
    pub fn finish_with_timing(self, timing: CodecTiming) -> EncodeResult<ContainerFinish> {
        match self.inner {
            ContainerInner::Wav(wav) => wav.finish(timing),
            ContainerInner::MpegAudio(mpeg) => mpeg.finish(timing),
        }
    }

    /// Maximum complete frames this container can represent.
    #[must_use]
    pub fn max_frames(&self) -> u64 {
        match &self.inner {
            ContainerInner::Wav(wav) => wav.max_frames(),
            ContainerInner::MpegAudio(mpeg) => mpeg.max_frames(),
        }
    }

    /// Check a known final frame count before encoding starts.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::ContainerLimitExceeded`] when the corresponding
    /// payload cannot fit in the selected container.
    pub fn validate_frame_count(&self, frames: u64) -> EncodeResult<()> {
        match &self.inner {
            ContainerInner::Wav(wav) => wav.validate_frame_count(frames),
            ContainerInner::MpegAudio(mpeg) => mpeg.validate_frame_count(frames),
        }
    }
}

impl WavContainer {
    const MAX_DATA_BYTES: u64 = Self::RIFF_MAX_BYTES - Self::RIFF_OVERHEAD_BYTES;
    const RIFF_MAX_BYTES: u64 = 4_294_967_295;
    const RIFF_OVERHEAD_BYTES: u64 = 36;

    fn new(config: &EncodeConfig) -> EncodeResult<Self> {
        let bytes_per_sample = u16::try_from(size_of::<f32>())
            .map_err(|_| EncodeError::InvalidInput("f32 byte size overflow".to_owned()))?;
        let block_align = config
            .channels
            .checked_mul(bytes_per_sample)
            .ok_or_else(|| EncodeError::InvalidInput("WAV block alignment overflow".to_owned()))?;
        config
            .sample_rate
            .checked_mul(u32::from(block_align))
            .ok_or_else(|| EncodeError::InvalidInput("WAV byte rate overflow".to_owned()))?;

        Ok(Self {
            block_align,
            config: config.clone(),
            data_bytes: 0,
            next_frame: 0,
        })
    }

    fn finish(self, _timing: CodecTiming) -> EncodeResult<ContainerFinish> {
        let data_bytes = u32::try_from(self.data_bytes).map_err(|_| {
            EncodeError::InvalidInput("WAV data size does not fit into u32".to_owned())
        })?;
        let header = pcm_f32_wav_header(self.config.channels, self.config.sample_rate, data_bytes)
            .ok_or_else(|| EncodeError::InvalidInput("WAV RIFF size overflow".to_owned()))?;

        let header_bytes = u64::try_from(WAV_HEADER_BYTES)
            .map_err(|_| EncodeError::InvalidInput("WAV header size overflow".to_owned()))?;

        Ok(ContainerFinish {
            writes: vec![ContainerWrite {
                offset: 0,
                bytes: header.into(),
            }],
            final_len: header_bytes + self.data_bytes,
        })
    }

    fn max_frames(&self) -> u64 {
        Self::MAX_DATA_BYTES / u64::from(self.block_align)
    }

    fn push(&mut self, unit: EncodedAccessUnit) -> EncodeResult<Vec<ContainerWrite>> {
        if unit.pts != self.next_frame || unit.dts != unit.pts {
            return Err(EncodeError::InvalidInput(format!(
                "PCM access unit starts at {}, expected {}",
                unit.pts, self.next_frame
            )));
        }
        let frame_bytes = usize::from(self.block_align);
        if !unit.bytes.len().is_multiple_of(frame_bytes) {
            return Err(EncodeError::InvalidInput(format!(
                "PCM access unit has {} bytes for a {frame_bytes}-byte frame",
                unit.bytes.len()
            )));
        }
        let frames = unit.bytes.len() / frame_bytes;
        if usize::try_from(unit.duration).ok() != Some(frames) {
            return Err(EncodeError::InvalidInput(format!(
                "PCM access unit duration {} does not describe {frames} frames",
                unit.duration
            )));
        }

        let bytes = u64::try_from(unit.bytes.len())
            .map_err(|_| EncodeError::InvalidInput("PCM byte count overflow".to_owned()))?;
        let next_frame = self
            .next_frame
            .checked_add(u64::from(unit.duration))
            .ok_or_else(|| EncodeError::InvalidInput("PCM stream timestamp overflow".to_owned()))?;
        self.validate_frame_count(next_frame)?;
        let next_data_bytes = self
            .data_bytes
            .checked_add(bytes)
            .ok_or_else(|| EncodeError::InvalidInput("PCM byte count overflow".to_owned()))?;

        let header_bytes = u64::try_from(WAV_HEADER_BYTES)
            .map_err(|_| EncodeError::InvalidInput("WAV header size overflow".to_owned()))?;
        let offset = header_bytes + self.data_bytes;
        self.data_bytes = next_data_bytes;
        self.next_frame = next_frame;
        Ok(vec![ContainerWrite {
            offset,
            bytes: unit.bytes,
        }])
    }

    fn validate_frame_count(&self, frames: u64) -> EncodeResult<()> {
        if frames <= self.max_frames() {
            return Ok(());
        }
        Err(EncodeError::ContainerLimitExceeded {
            container: ContainerFormat::Wav,
            attempted_bytes: frames.saturating_mul(u64::from(self.block_align)),
            max_bytes: Self::MAX_DATA_BYTES,
        })
    }
}
