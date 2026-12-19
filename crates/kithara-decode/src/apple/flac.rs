use super::consts;
use crate::error::{DecodeError, DecodeResult};

/// Normalise the two STREAMINFO carrier shapes to the raw 34-byte body:
///   - the fMP4 `dfLa` demuxer yields the STREAMINFO body directly;
///   - standalone `AudioFileServices` exposes the magic cookie as the
///     `dfLa` `FLACSpecificBox` verbatim - `[size:4][b"dfLa"]
///     [version+flags:4][metadata block hdr:4][STREAMINFO:34]` - from
///     which the body is sliced.
///
/// The `dfLa` header has size (4), `dfLa` (4), version and flags (4), and a
/// 4-byte block header before STREAMINFO.
pub(crate) fn streaminfo_body(extra: &[u8]) -> DecodeResult<&[u8]> {
    const DFLA_STREAMINFO_OFFSET: usize = 16;
    let body = if extra.get(4..8) == Some(b"dfLa") {
        extra.get(DFLA_STREAMINFO_OFFSET..)
    } else {
        Some(extra)
    };
    body.and_then(|b| b.get(..consts::FLAC_STREAMINFO_LEN))
        .ok_or_else(|| DecodeError::InvalidData {
            detail: "flac: STREAMINFO unavailable from codec config",
        })
}

/// Parsed FLAC `STREAMINFO` fields needed to bootstrap decode without the
/// full-file packet-table scan that `kAudioFilePropertyAudioDataPacketCount`
/// triggers on a VBR FLAC stream. `total_samples` gives exact duration (0 if
/// unknown). `max_frame_size` bounds the VBR read buffer on streaming opens
/// without a reported max packet size.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamInfo {
    pub(crate) total_samples: u64,
    bits_per_sample: u16,
    channels: u16,
    max_block_size: u32,
    max_frame_size: u32,
}

impl StreamInfo {
    /// Header headroom added to the verbatim-subframe worst case when
    /// `max_frame_size` is unset. Headers and CRC footer stay well below it.
    const HEADER_HEADROOM: u64 = 1024;

    /// Upper bound (bytes) on one FLAC frame. Sizes the VBR read buffer when
    /// streaming opens report no max packet size. Uses `max_frame_size` when
    /// set; otherwise uses `max_block_size * channels * bytes_per_sample` plus
    /// header headroom.
    pub(crate) fn max_frame_bytes(self) -> usize {
        let declared = u64::from(self.max_frame_size);
        let bytes_per_sample = u64::from(self.bits_per_sample).div_ceil(8).max(1);
        let verbatim = u64::from(self.max_block_size)
            .saturating_mul(u64::from(self.channels))
            .saturating_mul(bytes_per_sample)
            .saturating_add(Self::HEADER_HEADROOM);
        usize::try_from(declared.max(verbatim)).unwrap_or(usize::MAX)
    }

    pub(crate) fn parse(extra: &[u8]) -> DecodeResult<Self> {
        let b = streaminfo_body(extra)?;
        let max_block_size = u32::from(u16::from_be_bytes([b[2], b[3]]));
        let max_frame_size = u32::from_be_bytes([0, b[7], b[8], b[9]]);
        let packed = u64::from_be_bytes([b[10], b[11], b[12], b[13], b[14], b[15], b[16], b[17]]);
        let channels = u16::try_from(((packed >> 41) & 0x7) + 1).unwrap_or(1);
        let bits_per_sample = u16::try_from(((packed >> 36) & 0x1f) + 1).unwrap_or(16);
        let total_samples = packed & 0xf_ffff_ffff;
        Ok(Self {
            total_samples,
            bits_per_sample,
            channels,
            max_block_size,
            max_frame_size,
        })
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    /// Build a raw 34-byte STREAMINFO matching the FLAC bit layout. This tests
    /// the parser against real bits rather than a round-trip fixture.
    fn streaminfo(
        max_block: u16,
        max_frame: u32,
        sample_rate: u32,
        channels: u8,
        bits: u8,
        total_samples: u64,
    ) -> Vec<u8> {
        let mut b = vec![0u8; consts::FLAC_STREAMINFO_LEN];
        b[2..4].copy_from_slice(&max_block.to_be_bytes());
        let mf = max_frame.to_be_bytes();
        b[7..10].copy_from_slice(&mf[1..4]);
        let packed = (u64::from(sample_rate) << 44)
            | (u64::from(channels - 1) << 41)
            | (u64::from(bits - 1) << 36)
            | (total_samples & 0xf_ffff_ffff);
        b[10..18].copy_from_slice(&packed.to_be_bytes());
        b
    }

    #[kithara::test(platform = apple)]
    fn parses_streaminfo_fields_from_packed_layout() {
        // small block keeps the verbatim worst case below the declared
        // max_frame_size, so the declared value is the one that wins.
        let raw = streaminfo(2048, 17_000, 44_100, 2, 16, 1_323_000);
        let info = StreamInfo::parse(&raw).expect("parse raw STREAMINFO");
        assert_eq!(info.total_samples, 1_323_000);
        assert_eq!(info.channels, 2);
        assert_eq!(info.bits_per_sample, 16);
        // declared max_frame_size (17000) > verbatim bound (2048*2*2+1024).
        assert_eq!(info.max_frame_bytes(), 17_000);
    }

    #[kithara::test(platform = apple)]
    fn max_frame_bytes_falls_back_to_verbatim_when_unset() {
        // max_frame_size = 0 (streaming encoder): bound = block*ch*bps + hdr.
        let raw = streaminfo(4608, 0, 44_100, 2, 16, 0);
        let info = StreamInfo::parse(&raw).expect("parse raw STREAMINFO");
        assert_eq!(info.total_samples, 0);
        assert_eq!(info.max_frame_bytes(), 4608 * 2 * 2 + 1024);
    }

    #[kithara::test(platform = apple)]
    fn streaminfo_body_slices_dfla_box() {
        let body = streaminfo(4096, 100, 44_100, 2, 16, 1);
        let mut dfla = Vec::new();
        dfla.extend_from_slice(&[0, 0, 0, 0x32]);
        dfla.extend_from_slice(b"dfLa");
        dfla.extend_from_slice(&[0, 0, 0, 0]);
        dfla.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
        dfla.extend_from_slice(&body);
        assert_eq!(streaminfo_body(&dfla).expect("dfLa body"), body.as_slice());
        // raw STREAMINFO passes through unchanged.
        assert_eq!(streaminfo_body(&body).expect("raw body"), body.as_slice());
    }
}
