//! IEEE-float RIFF/WAVE header formatting.

/// Byte length of a standard PCM float WAV header (`fmt ` + `data` prelude).
pub const WAV_HEADER_BYTES: usize = 44;

mod consts {
    pub(super) const BITS_PER_F32: u16 = 32;
    pub(super) const BYTES_PER_F32: u16 = 4;
    pub(super) const FMT_CHUNK_SIZE: u32 = 16;
    pub(super) const IEEE_FLOAT_FORMAT: u16 = 3;
    pub(super) const RIFF_OVERHEAD: u32 = 36;
}

/// Build a 44-byte little-endian RIFF/WAVE header for IEEE float PCM.
///
/// Returns `None` when `channels` or `sample_rate` is zero, or when
/// `block_align`, `byte_rate`, or `riff_size` overflow their field widths.
#[must_use]
pub fn pcm_f32_wav_header(
    channels: u16,
    sample_rate: u32,
    data_bytes: u32,
) -> Option<[u8; WAV_HEADER_BYTES]> {
    if channels == 0 || sample_rate == 0 {
        return None;
    }
    let block_align = channels.checked_mul(consts::BYTES_PER_F32)?;
    let byte_rate = sample_rate.checked_mul(u32::from(block_align))?;
    let riff_size = consts::RIFF_OVERHEAD.checked_add(data_bytes)?;

    let chunks: &[&[u8]] = &[
        b"RIFF",
        &riff_size.to_le_bytes(),
        b"WAVEfmt ",
        &consts::FMT_CHUNK_SIZE.to_le_bytes(),
        &consts::IEEE_FLOAT_FORMAT.to_le_bytes(),
        &channels.to_le_bytes(),
        &sample_rate.to_le_bytes(),
        &byte_rate.to_le_bytes(),
        &block_align.to_le_bytes(),
        &consts::BITS_PER_F32.to_le_bytes(),
        b"data",
        &data_bytes.to_le_bytes(),
    ];
    let mut header = [0_u8; WAV_HEADER_BYTES];
    let mut offset = 0_usize;
    for chunk in chunks {
        let end = offset + chunk.len();
        header[offset..end].copy_from_slice(chunk);
        offset = end;
    }
    Some(header)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn pcm_f32_wav_header_writes_a_valid_ieee_float_header() {
        let header = pcm_f32_wav_header(2, 44_100, 8).expect("valid geometry");
        assert_eq!(header.len(), WAV_HEADER_BYTES);
        assert_eq!(&header[0..4], b"RIFF");
        assert_eq!(&header[4..8], &44_u32.to_le_bytes());
        assert_eq!(&header[8..16], b"WAVEfmt ");
        assert_eq!(&header[16..20], &16_u32.to_le_bytes());
        assert_eq!(&header[20..22], &3_u16.to_le_bytes());
        assert_eq!(&header[22..24], &2_u16.to_le_bytes());
        assert_eq!(&header[24..28], &44_100_u32.to_le_bytes());
        assert_eq!(&header[28..32], &352_800_u32.to_le_bytes());
        assert_eq!(&header[32..34], &8_u16.to_le_bytes());
        assert_eq!(&header[34..36], &32_u16.to_le_bytes());
        assert_eq!(&header[36..40], b"data");
        assert_eq!(&header[40..44], &8_u32.to_le_bytes());
    }

    #[kithara::test]
    fn pcm_f32_wav_header_rejects_zero_channels() {
        assert_eq!(pcm_f32_wav_header(0, 44_100, 0), None);
    }

    #[kithara::test]
    fn pcm_f32_wav_header_rejects_zero_sample_rate() {
        assert_eq!(pcm_f32_wav_header(2, 0, 0), None);
    }

    #[kithara::test]
    fn pcm_f32_wav_header_rejects_riff_size_overflow() {
        assert_eq!(pcm_f32_wav_header(2, 44_100, u32::MAX), None);
    }
}
