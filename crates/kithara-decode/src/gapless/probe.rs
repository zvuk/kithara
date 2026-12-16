use std::{io::SeekFrom, num::NonZeroU32};

use kithara_bufpool::{ByteBuffer, HasPool, PoolRegion};
use kithara_stream::AudioCodec;

use super::{
    DeclaredGapless, GaplessInfo,
    mp3::{consts as mp3_consts, read_lame_trim, skip_id3v2},
    mp4::probe_mp4_gapless_dyn,
};
use crate::traits::{DecoderInput, InputReadOutcome};

/// Read encoder trim from byte 0, then restore the cursor this call started at.
/// The open owner then places the contract origin.
///
/// # Errors
///
/// Returns [`crate::error::DecodeError`] when either seek fails. A failed
/// restore seek is the error the caller observes.
pub(crate) fn scoped_probe<S>(
    source: &mut dyn DecoderInput,
    codec: AudioCodec,
    pools: &PoolRegion<S>,
) -> crate::error::DecodeResult<Option<DeclaredGapless>>
where
    S: HasPool<u8>,
{
    with_restored_position(source, |source| {
        source.seek(SeekFrom::Start(0))?;
        probe_codec_gapless(codec, source, pools, u64::MAX)
    })
}

/// Read encoder trim from the current cursor through `end`, then restore that cursor.
///
/// # Errors
///
/// Returns [`crate::error::DecodeError`] when the restore seek fails.
pub(crate) fn probe_at_cursor<S>(
    source: &mut dyn DecoderInput,
    codec: AudioCodec,
    pools: &PoolRegion<S>,
    end: u64,
) -> crate::error::DecodeResult<Option<DeclaredGapless>>
where
    S: HasPool<u8>,
{
    with_restored_position(source, |source| {
        probe_codec_gapless(codec, source, pools, end)
    })
}

fn with_restored_position(
    source: &mut dyn DecoderInput,
    probe: impl FnOnce(&mut dyn DecoderInput) -> crate::error::DecodeResult<Option<DeclaredGapless>>,
) -> crate::error::DecodeResult<Option<DeclaredGapless>> {
    let entry = source.stream_position()?;
    let info = probe(source);
    restore_entry(source, entry, info)
}

fn restore_entry(
    source: &mut dyn DecoderInput,
    entry: u64,
    info: crate::error::DecodeResult<Option<DeclaredGapless>>,
) -> crate::error::DecodeResult<Option<DeclaredGapless>> {
    source.seek(SeekFrom::Start(entry))?;
    info
}

/// Probe ENCODER-side priming/padding for one codec from the underlying source. Returns
/// `Some` only when real encoder metadata exists (MP4 `udta`/`iTunSMPB`/`elst` for AAC,
/// Xing/Info+LAME for MP3); `None` otherwise. Decoder-side algorithmic delay is added
/// by each [`crate::codec::FrameCodec`] impl separately.
pub(crate) fn probe_codec_gapless<S>(
    codec: AudioCodec,
    source: &mut dyn DecoderInput,
    pools: &PoolRegion<S>,
    end: u64,
) -> crate::error::DecodeResult<Option<DeclaredGapless>>
where
    S: HasPool<u8>,
{
    match codec {
        AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2 => {
            match probe_mp4_gapless_dyn(source, pools) {
                Ok(info) => Ok(info),
                Err(error @ crate::DecodeError::Pool { .. }) => Err(error),
                Err(_) => Ok(None),
            }
        }
        AudioCodec::Mp3 => {
            let buffer = read_mp3_probe_prefix(source, pools, end)?;
            Ok(read_lame_trim(&buffer).and_then(|trim| {
                Some(DeclaredGapless {
                    info: GaplessInfo {
                        leading_frames: u64::from(trim.enc_delay),
                        trailing_frames: u64::from(trim.enc_padding),
                    },
                    rate: NonZeroU32::new(trim.sample_rate)?,
                })
            }))
        }
        _ => Ok(None),
    }
}

/// Leading `ID3v2` tags can push the LAME fields past the probe window.
/// Seek past tags until the window holds those fields without buffering cover art.
fn read_mp3_probe_prefix<S>(
    source: &mut dyn DecoderInput,
    pools: &PoolRegion<S>,
    end: u64,
) -> crate::error::DecodeResult<ByteBuffer>
where
    S: HasPool<u8>,
{
    let mut offset = source.stream_position()?;
    loop {
        let buffer = read_probe_window(source, pools, end)?;
        let audio_start = skip_id3v2(&buffer);
        if buffer.len() < consts::WINDOW_BYTES
            || buffer.len().saturating_sub(audio_start) >= mp3_consts::LAME_TRIM_SPAN
        {
            return Ok(buffer);
        }

        let Some(next_offset) = u64::try_from(audio_start)
            .ok()
            .and_then(|length| offset.checked_add(length))
        else {
            return Ok(buffer);
        };
        if next_offset >= end || source.seek(SeekFrom::Start(next_offset)).is_err() {
            return Ok(buffer);
        }
        offset = next_offset;
    }
}

mod consts {
    pub(super) const CHUNK_BYTES: usize = 1024;
    pub(super) const WINDOW_BYTES: usize = 16 * 1024;
}

fn read_probe_window<S>(
    source: &mut dyn DecoderInput,
    pools: &PoolRegion<S>,
    end: u64,
) -> crate::error::DecodeResult<ByteBuffer>
where
    S: HasPool<u8>,
{
    const WINDOW_BYTES: usize = consts::WINDOW_BYTES;
    const CHUNK_BYTES: usize = consts::CHUNK_BYTES;

    let mut buffer = pools.get_with_len::<u8>(WINDOW_BYTES)?;
    buffer.clear();
    let mut scratch = [0u8; CHUNK_BYTES];
    while buffer.len() < WINDOW_BYTES {
        let room = end.saturating_sub(source.stream_position()?);
        if room == 0 {
            break;
        }
        let remaining = WINDOW_BYTES - buffer.len();
        let want = remaining
            .min(scratch.len())
            .min(usize::try_from(room).unwrap_or(remaining));
        match source.try_read(&mut scratch[..want]) {
            Ok(InputReadOutcome::Bytes(n)) => {
                buffer.try_extend_from_slice(&scratch[..n.get()])?;
            }
            Ok(InputReadOutcome::Pending(_) | InputReadOutcome::Eof) | Err(_) => break,
        }
    }
    Ok(buffer)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::io::Cursor;

    use kithara_test_utils::kithara;

    use super::*;
    use crate::test_pools::pools;

    /// An `ID3v2` tag of `payload_len` bytes followed by one MPEG sync word,
    /// so a probe that stops inside the tag yields no frame at all.
    fn mp3_behind_id3(payload_len: usize) -> Vec<u8> {
        let mut data = vec![0u8; 10 + payload_len];
        data[..3].copy_from_slice(b"ID3");
        data[3] = 3;
        let len = u32::try_from(payload_len).expect("test tag fits u32");
        data[6] = ((len >> 21) & 0x7f) as u8;
        data[7] = ((len >> 14) & 0x7f) as u8;
        data[8] = ((len >> 7) & 0x7f) as u8;
        data[9] = (len & 0x7f) as u8;
        data.extend_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        data
    }

    #[kithara::test(native)]
    fn probe_window_stays_put_when_the_source_ends_inside_the_tag() {
        let mut data = mp3_behind_id3(32 * 1024);
        data.truncate(4 * 1024);
        let mut source = Cursor::new(data);

        let buffer =
            read_mp3_probe_prefix(&mut source, &pools(), u64::MAX).expect("BUG: read probe prefix");

        assert_eq!(buffer.first().copied(), Some(b'I'));
        assert_eq!(buffer.len(), 4 * 1024);
    }

    #[kithara::test(native)]
    fn probe_window_keeps_a_tag_that_fits_it() {
        let tag_bytes = 10 + 1024;
        let mut data = mp3_behind_id3(1024);
        data.resize(consts::WINDOW_BYTES + 1024, 0);
        let mut source = Cursor::new(data);

        let buffer =
            read_mp3_probe_prefix(&mut source, &pools(), u64::MAX).expect("BUG: read probe prefix");

        assert_eq!(buffer.first().copied(), Some(b'I'));
        assert_eq!(buffer.get(tag_bytes).copied(), Some(0xff));
    }
}
