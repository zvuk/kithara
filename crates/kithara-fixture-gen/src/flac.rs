#[cfg(feature = "library")]
mod library {
    use std::{io::Cursor, num::NonZeroU32};

    use kithara_decode::{
        DecoderChunkOutcome, DecoderConfig, DecoderFactory, DecoderResamplerConfig,
    };
    use kithara_encode::{BytesEncodeRequest, BytesEncodeTarget, EncoderFactory, PcmSource};
    use kithara_resampler::rubato::RubatoBackend;
    use kithara_stream::PendingReason;
    use kithara_test_utils::bufpool::{TestPools, pools};
    use num_traits::cast;

    use super::try_backfill_flac_frame_count;

    mod consts {
        pub(super) const AUDIO_SAMPLE_ENTRY_HEADER: usize = 28;
        pub(super) const FULL_BOX_HEADER: usize = 4;
        pub(super) const I16_SCALE: f32 = 32_767.0;
        pub(super) const STSD_HEADER: usize = 8;
    }

    struct InMemoryPcm {
        bytes: Vec<u8>,
        channels: u16,
        sample_rate: u32,
    }

    impl PcmSource for InMemoryPcm {
        fn channels(&self) -> u16 {
            self.channels
        }

        fn read_pcm_at(&self, offset: usize, buf: &mut [u8]) -> usize {
            if offset >= self.bytes.len() {
                return 0;
            }
            let len = (self.bytes.len() - offset).min(buf.len());
            buf[..len].copy_from_slice(&self.bytes[offset..offset + len]);
            len
        }

        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }

        fn total_byte_len(&self) -> Option<usize> {
            Some(self.bytes.len())
        }
    }

    struct SampleTable {
        chunk_offsets: Vec<u64>,
        sizes: Vec<u32>,
        stsc: Vec<(u32, u32)>,
    }

    fn append_all_chunks(mp4: &[u8], table: &SampleTable, out: &mut Vec<u8>) -> Result<(), String> {
        let mut sample_idx = 0usize;
        for (ci, &chunk_off) in table.chunk_offsets.iter().enumerate() {
            let chunk_num = u32::try_from(ci + 1).map_err(|_| "chunk count overflow")?;
            let in_chunk = usize::try_from(samples_per_chunk(&table.stsc, chunk_num)?)
                .map_err(|_| "chunk sample count overflow")?;
            let end_idx = sample_idx
                .checked_add(in_chunk)
                .ok_or("sample index overflow")?;
            let frame_sizes = table
                .sizes
                .get(sample_idx..end_idx)
                .ok_or("stsc exceeds stsz")?;
            append_chunk_frames(mp4, chunk_off, frame_sizes, out)?;
            sample_idx = end_idx;
        }
        if sample_idx != table.sizes.len() {
            return Err(format!(
                "copied {sample_idx} FLAC frames, expected {}",
                table.sizes.len()
            ));
        }
        Ok(())
    }

    fn append_chunk_frames(
        mp4: &[u8],
        chunk_off: u64,
        frame_sizes: &[u32],
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        let mut off = usize::try_from(chunk_off).map_err(|_| "chunk offset overflow")?;
        for &raw_size in frame_sizes {
            let sz = usize::try_from(raw_size).map_err(|_| "sample size overflow")?;
            let end = off.checked_add(sz).ok_or("sample end overflow")?;
            let frame = mp4.get(off..end).ok_or("sample out of MP4 bounds")?;
            out.extend_from_slice(frame);
            off = end;
        }
        Ok(())
    }

    fn extract_dfla(mp4: &[u8], stbl: (usize, usize)) -> Result<&[u8], String> {
        let stsd = find_box(mp4, stbl.0, stbl.1, *b"stsd").ok_or("missing stsd box")?;
        let entry_start = stsd
            .0
            .checked_add(consts::STSD_HEADER)
            .ok_or("stsd overflow")?;
        let flac_entry =
            find_box(mp4, entry_start, stsd.1, *b"fLaC").ok_or("missing fLaC sample entry")?;
        let child_start = flac_entry
            .0
            .checked_add(consts::AUDIO_SAMPLE_ENTRY_HEADER)
            .ok_or("fLaC entry overflow")?;
        let dfla = find_box(mp4, child_start, flac_entry.1, *b"dfLa").ok_or("missing dfLa box")?;
        let body_start = dfla
            .0
            .checked_add(consts::FULL_BOX_HEADER)
            .ok_or("dfLa overflow")?;
        mp4.get(body_start..dfla.1)
            .filter(|slice| slice.len() >= 38)
            .ok_or_else(|| "dfLa metadata too short".to_owned())
    }

    fn find_box(buf: &[u8], start: usize, end: usize, target: [u8; 4]) -> Option<(usize, usize)> {
        let mut pos = start;
        while pos.checked_add(8)? <= end {
            let raw_size = read_u32(buf, pos)?;
            let kind = buf.get(pos + 4..pos + 8)?;
            let (hdr, size) = if raw_size == 1 {
                let ext = usize::try_from(read_u64(buf, pos + 8)?).ok()?;
                (16usize, ext)
            } else if raw_size == 0 {
                (8usize, end - pos)
            } else {
                (8usize, raw_size as usize)
            };
            if size < hdr {
                return None;
            }
            let box_end = pos.checked_add(size)?;
            if box_end > end {
                return None;
            }
            if kind == target.as_slice() {
                return Some((pos + hdr, box_end));
            }
            pos = box_end;
        }
        None
    }

    fn locate_stbl(mp4: &[u8]) -> Result<(usize, usize), String> {
        let mut bounds = (0usize, mp4.len());
        for tag in [*b"moov", *b"trak", *b"mdia", *b"minf", *b"stbl"] {
            bounds = find_box(mp4, bounds.0, bounds.1, tag)
                .ok_or_else(|| format!("missing {} box", String::from_utf8_lossy(&tag)))?;
        }
        Ok(bounds)
    }

    fn parse_chunk_offsets(mp4: &[u8], stbl: (usize, usize)) -> Result<Vec<u64>, String> {
        if let Some(stco) = find_box(mp4, stbl.0, stbl.1, *b"stco") {
            let count = read_u32(mp4, stco.0 + 4).ok_or("truncated stco count")? as usize;
            let mut out = Vec::with_capacity(count);
            let mut pos = stco.0 + 8;
            for _ in 0..count {
                out.push(u64::from(read_u32(mp4, pos).ok_or("truncated stco entry")?));
                pos += 4;
            }
            return Ok(out);
        }
        let co64 = find_box(mp4, stbl.0, stbl.1, *b"co64").ok_or("missing stco/co64 box")?;
        let count = read_u32(mp4, co64.0 + 4).ok_or("truncated co64 count")? as usize;
        let mut out = Vec::with_capacity(count);
        let mut pos = co64.0 + 8;
        for _ in 0..count {
            out.push(read_u64(mp4, pos).ok_or("truncated co64 entry")?);
            pos += 8;
        }
        Ok(out)
    }

    fn parse_stsc(mp4: &[u8], stbl: (usize, usize)) -> Result<Vec<(u32, u32)>, String> {
        let stsc = find_box(mp4, stbl.0, stbl.1, *b"stsc").ok_or("missing stsc box")?;
        let count = read_u32(mp4, stsc.0 + 4).ok_or("truncated stsc count")? as usize;
        let mut out = Vec::with_capacity(count);
        let mut pos = stsc.0 + 8;
        for _ in 0..count {
            let first_chunk = read_u32(mp4, pos).ok_or("truncated stsc first_chunk")?;
            let per_chunk = read_u32(mp4, pos + 4).ok_or("truncated stsc samples_per_chunk")?;
            out.push((first_chunk, per_chunk));
            pos += 12;
        }
        if out.is_empty() {
            return Err("empty stsc table".to_owned());
        }
        Ok(out)
    }

    fn parse_stsz(mp4: &[u8], stbl: (usize, usize)) -> Result<Vec<u32>, String> {
        let stsz = find_box(mp4, stbl.0, stbl.1, *b"stsz").ok_or("missing stsz box")?;
        let sample_size = read_u32(mp4, stsz.0 + 4).ok_or("truncated stsz sample_size")?;
        let count = read_u32(mp4, stsz.0 + 8).ok_or("truncated stsz count")? as usize;
        if sample_size != 0 {
            return Ok(vec![sample_size; count]);
        }
        let mut out = Vec::with_capacity(count);
        let mut pos = stsz.0 + 12;
        for _ in 0..count {
            out.push(read_u32(mp4, pos).ok_or("truncated stsz entry")?);
            pos += 4;
        }
        Ok(out)
    }

    fn read_u32(buf: &[u8], offset: usize) -> Option<u32> {
        let slice: [u8; 4] = buf.get(offset..offset + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(slice))
    }

    fn read_u64(buf: &[u8], offset: usize) -> Option<u64> {
        let slice: [u8; 8] = buf.get(offset..offset + 8)?.try_into().ok()?;
        Some(u64::from_be_bytes(slice))
    }

    /// Resample an encoded audio file to `target_rate` using the workspace Rubato
    /// resampler and encode the result as a raw `.flac` with backfilled frame count.
    pub(crate) fn resample_to_flac(
        bytes: &[u8],
        hint: &str,
        target_rate: u32,
    ) -> Result<Vec<u8>, String> {
        let rate = NonZeroU32::new(target_rate).ok_or("target rate must be non-zero")?;
        let resampler = DecoderResamplerConfig::builder()
            .backend(RubatoBackend::default())
            .target_sample_rate(rate)
            .build();
        let config = DecoderConfig::<RubatoBackend, TestPools>::builder()
            .gapless(true)
            .resampler(resampler)
            .pools(pools())
            .build();
        let mut decoder =
            DecoderFactory::create_with_probe(Cursor::new(bytes.to_vec()), Some(hint), config)
                .map_err(|error| format!("open resampled decoder: {error}"))?;
        let spec = decoder.spec();
        let mut pcm_bytes = Vec::new();
        loop {
            match decoder
                .next_chunk()
                .map_err(|error| format!("decode resampled chunk: {error}"))?
            {
                DecoderChunkOutcome::Chunk(chunk) => {
                    pcm_bytes.reserve(chunk.samples.len() * 2);
                    for &sample in chunk.samples.iter() {
                        let clamped = sample.clamp(-1.0, 1.0);
                        let scaled =
                            cast::<f32, i16>((clamped * consts::I16_SCALE).round()).unwrap_or(0);
                        pcm_bytes.extend_from_slice(&scaled.to_le_bytes());
                    }
                }
                DecoderChunkOutcome::Advanced
                | DecoderChunkOutcome::Pending(PendingReason::Retry) => continue,
                DecoderChunkOutcome::Pending(reason) => {
                    return Err(format!("in-memory decoder pending: {reason:?}"));
                }
                DecoderChunkOutcome::Eof => break,
            }
        }
        let channels = spec.channels();
        let total_frames = pcm_bytes.len() / (usize::from(channels) * 2);
        let source = InMemoryPcm {
            channels,
            sample_rate: spec.sample_rate.get(),
            bytes: pcm_bytes,
        };
        let mut encoded = EncoderFactory::encode_bytes(&BytesEncodeRequest {
            pcm: &source,
            target: BytesEncodeTarget::Flac,
            bit_rate: None,
        })
        .map_err(|error| format!("encode 48k FLAC: {error}"))?
        .bytes;
        try_backfill_flac_frame_count(&mut encoded, total_frames)?;
        Ok(encoded)
    }

    fn samples_per_chunk(stsc: &[(u32, u32)], chunk_num: u32) -> Result<u32, String> {
        let mut chosen = stsc.first().ok_or("empty stsc")?.1;
        for &(first_chunk, per_chunk) in stsc {
            if first_chunk > chunk_num {
                break;
            }
            chosen = per_chunk;
        }
        Ok(chosen)
    }

    /// Extract raw FLAC bytes from an ISO-BMFF MP4 container (`stream.flac`)
    /// without re-encoding any audio frame.
    pub(crate) fn unwrap_mp4_to_flac(mp4: &[u8]) -> Result<Vec<u8>, String> {
        let stbl = locate_stbl(mp4)?;
        let dfla_payload = extract_dfla(mp4, stbl)?;
        let sizes = parse_stsz(mp4, stbl)?;
        let chunk_offsets = parse_chunk_offsets(mp4, stbl)?;
        let stsc = parse_stsc(mp4, stbl)?;
        let table = SampleTable {
            chunk_offsets,
            sizes,
            stsc,
        };

        let payload_bytes: usize = table.sizes.iter().map(|&sz| sz as usize).sum();
        let mut out = Vec::with_capacity(4 + dfla_payload.len() + payload_bytes);
        out.extend_from_slice(b"fLaC");
        out.extend_from_slice(dfla_payload);
        append_all_chunks(mp4, &table, &mut out)?;
        Ok(out)
    }
}

#[cfg(feature = "library")]
pub(crate) use library::{resample_to_flac, unwrap_mp4_to_flac};

/// Write `total_frames` into the FLAC STREAMINFO block, which the streaming
/// encoder leaves at zero so a decoder sees an exact duration.
#[cfg(any(feature = "signal", feature = "library"))]
pub(crate) fn try_backfill_flac_frame_count(
    bytes: &mut [u8],
    total_frames: usize,
) -> Result<(), String> {
    const STREAMINFO_COUNT_MASK: u64 = 0x0000_000f_ffff_ffff;
    const STREAMINFO_COUNT_OFFSET: usize = 18;

    let slot = bytes
        .get_mut(STREAMINFO_COUNT_OFFSET..STREAMINFO_COUNT_OFFSET + size_of::<u64>())
        .ok_or("FLAC output too short for STREAMINFO")?;
    let packed = u64::from_be_bytes(slot.try_into().map_err(|_| "slot length")?);
    let count = u64::try_from(total_frames).map_err(|_| "frame count overflow")?;
    let updated = (packed & !STREAMINFO_COUNT_MASK) | (count & STREAMINFO_COUNT_MASK);
    slot.copy_from_slice(&updated.to_be_bytes());
    Ok(())
}
