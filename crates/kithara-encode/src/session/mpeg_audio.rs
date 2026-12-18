//! Streaming MPEG Layer III container with a reserved Xing/Info header frame.

use kithara_stream::ContainerFormat;

use super::{CodecTiming, ContainerFinish, ContainerWrite};
use crate::{EncodeError, EncodeResult, EncodedAccessUnit};

const MPEG_HEADER_LEN: usize = 4;
const XING_PREFIX_LEN: usize = 16;
const XING_FRAMES_ONLY_LEN: usize = 12;
const LAME_EXT_LEN: usize = 36;
const XING_FLAG_FRAMES: u32 = 0x0000_0001;
const XING_FLAG_BYTES: u32 = 0x0000_0002;
const MPEG1_LAYER3_KBPS: [u32; 15] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];
const MPEG2_LAYER3_KBPS: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

/// MPEG version parameters needed to size the reserved Info header frame.
struct MpegLayout {
    bitrates_kbps: &'static [u32; 15],
    samples_per_frame: u16,
    min_header_kbps: u32,
    sample_rate_index: u32,
    slot_factor: u32,
    version_bits: u32,
    side_info_len_mono: usize,
    side_info_len_stereo: usize,
}

/// Streaming MPEG Layer III writer.
///
/// Audio frames are appended after a reserved Xing/Info + LAME header frame at
/// offset 0. [`Self::finish`] rewrites that header once the frame count and
/// byte length are known.
#[derive(Debug)]
pub(crate) struct MpegAudioContainer {
    samples_per_frame: u16,
    header_word: u32,
    mpeg_frames: u32,
    data_bytes: u64,
    next_frame: u64,
    info_frame_len: usize,
    side_info_len: usize,
}

impl MpegAudioContainer {
    /// Decoder delay LAME subtracts from the encoder delay and adds to padding.
    const LAME_DECODER_DELAY: u32 = 529;

    /// Open a container for `sample_rate`, `channels`, and `bit_rate`.
    ///
    /// The reserved Info frame uses the lowest MPEG bitrate index whose rate is
    /// at least `max(bit_rate / 1000, min_header_kbps)`, so the Xing/LAME tag
    /// always fits. Index 14 is used when the request exceeds the table.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] for an unsupported sample rate,
    /// a channel count other than 1 or 2, or a header frame that cannot hold
    /// the Xing/LAME tag.
    pub(crate) fn new(sample_rate: u32, channels: u16, bit_rate: u64) -> EncodeResult<Self> {
        let layout = mpeg_layout(sample_rate)?;
        let channel_mode = mpeg_channel_mode(channels)?;
        let side_info_len = if channels == 1 {
            layout.side_info_len_mono
        } else {
            layout.side_info_len_stereo
        };
        let bitrate_index = bitrate_index(layout.bitrates_kbps, layout.min_header_kbps, bit_rate);
        let bitrate_index_u32 = u32::try_from(bitrate_index)
            .map_err(|_| EncodeError::InvalidInput("MPEG bitrate index overflow".to_owned()))?;
        let header_word = mpeg_header_word(
            layout.version_bits,
            bitrate_index_u32,
            layout.sample_rate_index,
            channel_mode,
        );
        let header_bitrate_bps = header_bitrate_bps(layout.bitrates_kbps, bitrate_index)?;
        let info_frame_len =
            mpeg_info_frame_len(layout.slot_factor, header_bitrate_bps, sample_rate)?;
        let tag_len = xing_tag_len(side_info_len)
            .ok_or_else(|| EncodeError::InvalidInput("MPEG Xing tag length overflow".to_owned()))?;
        if info_frame_len < tag_len {
            return Err(EncodeError::InvalidInput(format!(
                "MPEG info frame length {info_frame_len} is shorter than the Xing/LAME tag {tag_len}"
            )));
        }

        Ok(Self {
            samples_per_frame: layout.samples_per_frame,
            header_word,
            mpeg_frames: 0,
            data_bytes: 0,
            next_frame: 0,
            info_frame_len,
            side_info_len,
        })
    }

    /// Largest sample-frame count the Xing header can describe.
    #[must_use]
    pub(crate) fn max_frames(&self) -> u64 {
        u64::from(u32::MAX) * u64::from(self.samples_per_frame)
    }

    /// Reject a known final sample-frame count that the Xing header cannot store.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::ContainerLimitExceeded`] when `frames` exceeds
    /// [`Self::max_frames`].
    pub(crate) fn validate_frame_count(&self, frames: u64) -> EncodeResult<()> {
        let max_frames = self.max_frames();
        if frames <= max_frames {
            return Ok(());
        }
        Err(EncodeError::ContainerLimitExceeded {
            container: ContainerFormat::MpegAudio,
            attempted_bytes: frames,
            max_bytes: max_frames,
        })
    }

    /// Append one MPEG audio frame after the reserved Info header.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] when the access unit is not the
    /// next continuous frame, has no duration, lacks an MPEG sync word, or
    /// grows the stream past a `u32` frame count or a `u64` byte length.
    pub(crate) fn push(&mut self, unit: EncodedAccessUnit) -> EncodeResult<Vec<ContainerWrite>> {
        if unit.pts != self.next_frame || unit.dts != unit.pts {
            return Err(EncodeError::InvalidInput(format!(
                "MPEG access unit pts {} dts {} does not continue at {}",
                unit.pts, unit.dts, self.next_frame
            )));
        }
        if unit.duration == 0 {
            return Err(EncodeError::InvalidInput(
                "MPEG access unit duration must be > 0".to_owned(),
            ));
        }
        if !is_mpeg_sync(&unit.bytes) {
            return Err(EncodeError::InvalidInput(
                "MPEG access unit is not an MPEG audio frame".to_owned(),
            ));
        }

        let next_frame = self
            .next_frame
            .checked_add(u64::from(unit.duration))
            .ok_or_else(|| {
                EncodeError::InvalidInput("MPEG stream timestamp overflow".to_owned())
            })?;
        let next_mpeg_frames = self.mpeg_frames.checked_add(1).ok_or_else(|| {
            EncodeError::InvalidInput("MPEG frame count does not fit into u32".to_owned())
        })?;
        let added_bytes = u64::try_from(unit.bytes.len()).map_err(|_| {
            EncodeError::InvalidInput("MPEG access unit length does not fit into u64".to_owned())
        })?;
        let next_data_bytes = self.data_bytes.checked_add(added_bytes).ok_or_else(|| {
            EncodeError::InvalidInput("MPEG payload byte count overflow".to_owned())
        })?;
        let offset = u64::try_from(self.info_frame_len)
            .ok()
            .and_then(|info_len| info_len.checked_add(self.data_bytes))
            .ok_or_else(|| EncodeError::InvalidInput("MPEG payload offset overflow".to_owned()))?;

        self.data_bytes = next_data_bytes;
        self.mpeg_frames = next_mpeg_frames;
        self.next_frame = next_frame;
        Ok(vec![ContainerWrite {
            offset,
            bytes: unit.bytes,
        }])
    }

    /// Write the Xing/Info + LAME header at offset 0.
    ///
    /// An empty stream produces no bytes. When `total_bytes > u32::MAX`, the
    /// Xing `BYTES` flag and field are omitted rather than clamped so decoders
    /// retain the valid frame count and LAME delay/padding extension.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] when `timing.encoded_frames` does
    /// not match the container's physical MPEG frame count or when the finished
    /// length or Info tag cannot be represented.
    pub(crate) fn finish(self, timing: CodecTiming) -> EncodeResult<ContainerFinish> {
        if self.mpeg_frames == 0 {
            return Ok(ContainerFinish {
                writes: Vec::new(),
                final_len: 0,
            });
        }
        let expected_encoded = u64::from(self.mpeg_frames)
            .checked_mul(u64::from(self.samples_per_frame))
            .ok_or_else(|| {
                EncodeError::InvalidInput("MPEG physical frame count overflow".to_owned())
            })?;
        if timing.encoded_frames != expected_encoded {
            return Err(EncodeError::InvalidInput(format!(
                "MPEG timing encoded_frames {} does not match physical frames {expected_encoded}",
                timing.encoded_frames
            )));
        }
        let total_bytes = self.total_bytes()?;
        let frame = self.info_frame(timing, total_bytes)?;
        Ok(ContainerFinish {
            writes: vec![ContainerWrite {
                offset: 0,
                bytes: frame,
            }],
            final_len: total_bytes,
        })
    }

    fn total_bytes(&self) -> EncodeResult<u64> {
        u64::try_from(self.info_frame_len)
            .ok()
            .and_then(|info_len| info_len.checked_add(self.data_bytes))
            .ok_or_else(|| EncodeError::InvalidInput("MPEG container size overflow".to_owned()))
    }

    fn info_frame(&self, timing: CodecTiming, total_bytes: u64) -> EncodeResult<Vec<u8>> {
        let mut frame = vec![0_u8; self.info_frame_len];
        let pos = MPEG_HEADER_LEN + self.side_info_len;
        let xing_len = self.write_xing(&mut frame, pos, total_bytes)?;
        write_lame(&mut frame, pos + xing_len, timing, Self::LAME_DECODER_DELAY)?;
        Ok(frame)
    }

    fn write_xing(&self, frame: &mut [u8], pos: usize, total_bytes: u64) -> EncodeResult<usize> {
        let total_bytes_u32 = u32::try_from(total_bytes).ok();
        let xing_len = if total_bytes_u32.is_some() {
            XING_PREFIX_LEN
        } else {
            XING_FRAMES_ONLY_LEN
        };
        let end = pos
            .checked_add(xing_len)
            .ok_or_else(|| EncodeError::InvalidInput("MPEG Xing tag offset overflow".to_owned()))?;
        if end > frame.len() {
            return Err(EncodeError::InvalidInput(
                "MPEG info frame is shorter than the Xing tag".to_owned(),
            ));
        }
        let flags = if total_bytes_u32.is_some() {
            XING_FLAG_FRAMES | XING_FLAG_BYTES
        } else {
            XING_FLAG_FRAMES
        };
        frame[..MPEG_HEADER_LEN].copy_from_slice(&self.header_word.to_be_bytes());
        frame[pos..pos + 4].copy_from_slice(b"Info");
        frame[pos + 4..pos + 8].copy_from_slice(&flags.to_be_bytes());
        frame[pos + 8..pos + 12].copy_from_slice(&self.mpeg_frames.to_be_bytes());
        if let Some(bytes) = total_bytes_u32 {
            frame[pos + 12..pos + 16].copy_from_slice(&bytes.to_be_bytes());
        }
        Ok(xing_len)
    }
}

fn mpeg_layout(sample_rate: u32) -> EncodeResult<MpegLayout> {
    let mpeg1 = |sample_rate_index| MpegLayout {
        bitrates_kbps: &MPEG1_LAYER3_KBPS,
        samples_per_frame: 1_152,
        min_header_kbps: 128,
        sample_rate_index,
        slot_factor: 144,
        version_bits: 0b11,
        side_info_len_mono: 17,
        side_info_len_stereo: 32,
    };
    let mpeg2 = |version_bits, sample_rate_index| MpegLayout {
        bitrates_kbps: &MPEG2_LAYER3_KBPS,
        samples_per_frame: 576,
        min_header_kbps: 64,
        sample_rate_index,
        slot_factor: 72,
        version_bits,
        side_info_len_mono: 9,
        side_info_len_stereo: 17,
    };
    Ok(match sample_rate {
        44_100 => mpeg1(0),
        48_000 => mpeg1(1),
        32_000 => mpeg1(2),
        22_050 => mpeg2(0b10, 0),
        24_000 => mpeg2(0b10, 1),
        16_000 => mpeg2(0b10, 2),
        11_025 => mpeg2(0b00, 0),
        12_000 => mpeg2(0b00, 1),
        8_000 => mpeg2(0b00, 2),
        _ => {
            return Err(EncodeError::InvalidInput(format!(
                "unsupported MP3 sample_rate {sample_rate}"
            )));
        }
    })
}

fn mpeg_channel_mode(channels: u16) -> EncodeResult<u32> {
    match channels {
        1 => Ok(0b11),
        2 => Ok(0b00),
        _ => Err(EncodeError::InvalidInput(format!(
            "MP3 requires 1 or 2 channels, got {channels}"
        ))),
    }
}

fn bitrate_index(table: &[u32; 15], min_kbps: u32, bit_rate: u64) -> usize {
    let target_kbps = (bit_rate / 1_000).max(u64::from(min_kbps));
    for (candidate, &kbps) in table.iter().enumerate().skip(1) {
        if u64::from(kbps) >= target_kbps {
            return candidate;
        }
    }
    14
}

fn header_bitrate_bps(table: &[u32; 15], index: usize) -> EncodeResult<u32> {
    let kbps = table[index];
    kbps.checked_mul(1_000)
        .ok_or_else(|| EncodeError::InvalidInput("MPEG header bit rate overflow".to_owned()))
}

fn mpeg_info_frame_len(
    slot_factor: u32,
    bitrate_bps: u32,
    sample_rate: u32,
) -> EncodeResult<usize> {
    let slots = slot_factor
        .checked_mul(bitrate_bps)
        .and_then(|product| product.checked_div(sample_rate))
        .ok_or_else(|| EncodeError::InvalidInput("MPEG info frame length overflow".to_owned()))?;
    usize::try_from(slots).map_err(|_| {
        EncodeError::InvalidInput("MPEG info frame length does not fit into usize".to_owned())
    })
}

fn xing_tag_len(side_info_len: usize) -> Option<usize> {
    MPEG_HEADER_LEN
        .checked_add(side_info_len)
        .and_then(|pos| pos.checked_add(XING_PREFIX_LEN))
        .and_then(|lame| lame.checked_add(LAME_EXT_LEN))
}

fn mpeg_header_word(
    version_bits: u32,
    bitrate_index: u32,
    sample_rate_index: u32,
    channel_mode: u32,
) -> u32 {
    (0x7ff_u32 << 21)
        | (version_bits << 19)
        | (0b01_u32 << 17)
        | (1_u32 << 16)
        | (bitrate_index << 12)
        | (sample_rate_index << 10)
        | (channel_mode << 6)
        | (1_u32 << 2)
}

fn is_mpeg_sync(bytes: &[u8]) -> bool {
    bytes.len() >= MPEG_HEADER_LEN && bytes[0] == 0xff && (bytes[1] & 0xe0) == 0xe0
}

fn write_lame(
    frame: &mut [u8],
    lame: usize,
    timing: CodecTiming,
    decoder_delay: u32,
) -> EncodeResult<()> {
    let end = lame
        .checked_add(LAME_EXT_LEN)
        .ok_or_else(|| EncodeError::InvalidInput("MPEG LAME tag offset overflow".to_owned()))?;
    if end > frame.len() {
        return Err(EncodeError::InvalidInput(
            "MPEG info frame is shorter than the LAME tag".to_owned(),
        ));
    }
    frame[lame..lame + 9].copy_from_slice(b"Lavc     ");
    let delay = timing
        .encoder_delay_frames
        .saturating_sub(decoder_delay)
        .min(0x0fff);
    let padding = timing
        .trailing_padding_frames
        .saturating_add(decoder_delay)
        .min(0x0fff);
    let trim = (delay << 12) | padding;
    let trim_bytes = trim.to_be_bytes();
    frame[lame + 21..lame + 24].copy_from_slice(&trim_bytes[1..4]);
    let crc = crc16_ibm(&frame[..lame + 34]);
    frame[lame + 34..lame + 36].copy_from_slice(&crc.to_be_bytes());
    Ok(())
}

/// CRC-16/IBM (ARC): reflected polynomial `0xA001`, initial value `0x0000`.
fn crc16_ibm(data: &[u8]) -> u16 {
    let mut crc = 0_u16;
    for &byte in data {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            if crc & 1 == 0 {
                crc >>= 1;
            } else {
                crc = (crc >> 1) ^ 0xa001;
            }
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn xing_omits_bytes_flag_past_u32_max_and_preserves_lame_trim() {
        let mut container = MpegAudioContainer::new(44_100, 2, 320_000).expect("mpeg container");
        container.mpeg_frames = 40;
        container.data_bytes = u64::from(u32::MAX) + 1_000;
        let timing = CodecTiming {
            input_frames: 44_100,
            encoded_frames: 40 * 1_152,
            encoder_delay_frames: 1_105,
            trailing_padding_frames: 875,
            bit_rate: Some(320_000),
        };
        let done = container.finish(timing).expect("finish >4 GiB mpeg");
        let frame = &done.writes[0].bytes;
        let pos = MPEG_HEADER_LEN + 32;
        assert_eq!(&frame[pos..pos + 4], b"Info");
        assert_eq!(frame[pos + 4..pos + 8], XING_FLAG_FRAMES.to_be_bytes());
        assert_eq!(frame[pos + 8..pos + 12], 40_u32.to_be_bytes());
        let lame = pos + XING_FRAMES_ONLY_LEN;
        assert_eq!(&frame[lame..lame + 9], b"Lavc     ");
        let trim = u32::from_be_bytes([0, frame[lame + 21], frame[lame + 22], frame[lame + 23]]);
        assert_eq!(trim >> 12, 1_105 - 529);
        assert_eq!(trim & 0x0fff, 875 + 529);
    }
}
