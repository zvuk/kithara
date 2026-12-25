use std::io::{Cursor, Read, Seek, SeekFrom};

use kithara_mp4::{BoxHeader, BoxHeaderParse, parse_box_header};

use crate::{DecodeError, DecodeResult, consts};

/// Extract the raw `DecoderSpecificInfo` body from the `mp4a`/`esds` descriptor chain.
/// `re_mp4` retains only profile/rate/channel fields, losing explicit HE-AAC extension bytes;
/// returning the body verbatim preserves the complete configuration for fdk-aac.
pub(super) fn extract_aac_asc_raw(bytes: &[u8]) -> DecodeResult<Vec<u8>> {
    let (_, esds) = open_audio_sample_config(
        bytes,
        consts::BOX_MP4A,
        "expected mp4a sample entry",
        consts::BOX_ESDS,
        "esds box not found",
    )?;
    let dsi_start = advance_within(esds.payload_start, consts::FULL_BOX_HEADER_BYTES, esds.end)?;

    let mut cursor = Cursor::new(bytes);
    cursor.set_position(dsi_start);
    read_esds_decoder_specific_info(&mut cursor, esds.end)
}

/// Walk the descriptor chain `ES_Descriptor` -> `DecoderConfigDescriptor`
/// -> `DecoderSpecificInfo` inside an `esds` payload and return the
/// DSI body bytes. Each descriptor uses ISO/IEC 14496-1 tag+length
/// framing: a single-byte tag followed by an expandable-size big-endian
/// 7-bit-per-byte length (up to 4 bytes).
fn read_esds_decoder_specific_info(
    cursor: &mut Cursor<&[u8]>,
    esds_end: u64,
) -> DecodeResult<Vec<u8>> {
    const TAG_ES_DESCRIPTOR: u8 = 0x03;
    const TAG_DECODER_CONFIG: u8 = 0x04;
    const TAG_DECODER_SPECIFIC: u8 = 0x05;

    let (es_tag, es_size) = read_descriptor_header(cursor)?;
    if es_tag != TAG_ES_DESCRIPTOR {
        return Err(DecodeError::InvalidData {
            detail: "expected ES_Descriptor (0x03 tag)",
        });
    }
    let es_body_end = cursor.position() + u64::from(es_size);
    let mut header = [0u8; 3];
    cursor
        .read_exact(&mut header)
        .map_err(|e| DecodeError::parse("read ES_Descriptor header", e))?;
    skip_es_optional_fields(cursor, header[2])?;

    let (dc_tag, dc_size) = read_descriptor_header(cursor)?;
    if dc_tag != TAG_DECODER_CONFIG {
        return Err(DecodeError::InvalidData {
            detail: "expected DecoderConfigDescriptor (0x04 tag)",
        });
    }
    let dc_end = cursor.position() + u64::from(dc_size);
    cursor
        .seek(SeekFrom::Current(13))
        .map_err(|e| DecodeError::parse("skip DCD body", e))?;

    let (dsi_tag, dsi_size) = read_descriptor_header(cursor)?;
    if dsi_tag != TAG_DECODER_SPECIFIC {
        return Err(DecodeError::InvalidData {
            detail: "expected DecoderSpecificInfo (0x05 tag)",
        });
    }
    if cursor.position() + u64::from(dsi_size) > dc_end.min(es_body_end).min(esds_end) {
        return Err(DecodeError::InvalidData {
            detail: "DSI extends past parent descriptor",
        });
    }
    let mut payload = vec![0u8; dsi_size as usize];
    cursor
        .read_exact(&mut payload)
        .map_err(|e| DecodeError::parse("read DSI body", e))?;
    Ok(payload)
}

fn skip_es_optional_fields(cursor: &mut Cursor<&[u8]>, flags: u8) -> DecodeResult<()> {
    if flags & 0x80 != 0 {
        cursor
            .seek(SeekFrom::Current(2))
            .map_err(|e| DecodeError::parse("skip dependsOn_ES_ID", e))?;
    }
    if flags & 0x40 != 0 {
        let mut url_len = [0u8; 1];
        cursor
            .read_exact(&mut url_len)
            .map_err(|e| DecodeError::parse("read URL_length", e))?;
        cursor
            .seek(SeekFrom::Current(i64::from(url_len[0])))
            .map_err(|e| DecodeError::parse("skip URL", e))?;
    }
    if flags & 0x20 != 0 {
        cursor
            .seek(SeekFrom::Current(2))
            .map_err(|e| DecodeError::parse("skip OCR_ES_ID", e))?;
    }
    Ok(())
}

/// MPEG-4 descriptor header: 1-byte tag + variable-length size (each
/// size byte's MSB is a continuation flag, low 7 bits feed the running
/// size value). Capped at 4 size bytes per the spec.
fn read_descriptor_header(cursor: &mut Cursor<&[u8]>) -> DecodeResult<(u8, u32)> {
    let mut tag = [0u8; 1];
    cursor
        .read_exact(&mut tag)
        .map_err(|e| DecodeError::parse("read descriptor tag", e))?;
    let mut size: u32 = 0;
    for _ in 0..4 {
        let mut b = [0u8; 1];
        cursor
            .read_exact(&mut b)
            .map_err(|e| DecodeError::parse("read descriptor size byte", e))?;
        size = (size << 7) | u32::from(b[0] & 0x7f);
        if b[0] & 0x80 == 0 {
            return Ok((tag[0], size));
        }
    }
    Err(DecodeError::InvalidData {
        detail: "descriptor size length exceeds 4 bytes",
    })
}

/// Locate `fLaC` sample entry inside the init bytes and read its
/// associated `dfLa` box payload (FLAC STREAMINFO).
pub(super) fn parse_flac_sample_entry(
    bytes: &[u8],
) -> DecodeResult<(u32, u16, [u8; consts::FLAC_STREAMINFO_BYTES])> {
    let (fixed, dfla) = open_audio_sample_config(
        bytes,
        consts::BOX_FLAC,
        "expected fLaC sample entry",
        consts::BOX_DFLA,
        "dfLa box not found",
    )?;
    let channels = u16::from_be_bytes([fixed[16], fixed[17]]);
    let sample_rate = u32::from_be_bytes([fixed[24], fixed[25], fixed[26], fixed[27]]) >> 16;
    let streaminfo_start = advance_within(
        dfla.payload_start,
        consts::DFLA_METADATA_HEADER_BYTES,
        dfla.end,
    )?;
    let (streaminfo, _) =
        slice_fixed::<{ consts::FLAC_STREAMINFO_BYTES }>(bytes, streaminfo_start, dfla.end)?;
    Ok((sample_rate, channels, *streaminfo))
}

fn open_audio_sample_config<'a>(
    bytes: &'a [u8],
    entry_kind: [u8; 4],
    entry_detail: &'static str,
    config_kind: [u8; 4],
    config_detail: &'static str,
) -> DecodeResult<(&'a [u8; consts::AUDIO_SAMPLE_ENTRY_BYTES], BoxHeader)> {
    let entry = open_sample_entry(bytes, entry_kind, entry_detail)?;
    let (fixed, child_start) =
        slice_fixed::<{ consts::AUDIO_SAMPLE_ENTRY_BYTES }>(bytes, entry.payload_start, entry.end)?;
    let config = descend_into(bytes, child_start, entry.end, config_kind, config_detail)?;
    Ok((fixed, config))
}

fn open_sample_entry(
    bytes: &[u8],
    expected: [u8; 4],
    detail: &'static str,
) -> DecodeResult<BoxHeader> {
    let mut pos = 0u64;
    let mut end = u64::try_from(bytes.len()).map_err(|_| bounds_error())?;
    for target in consts::SAMPLE_TABLE_PATH {
        let header = descend_into(bytes, pos, end, target, "target box not found")?;
        pos = header.payload_start;
        end = header.end;
    }
    let entry_start = advance_within(pos, consts::STSD_HEADER_BYTES, end)?;
    let entry = read_child_header(bytes, entry_start, end)?;
    if entry.kind != expected {
        return Err(DecodeError::InvalidData { detail });
    }
    Ok(entry)
}

fn descend_into(
    bytes: &[u8],
    mut pos: u64,
    end: u64,
    target: [u8; 4],
    not_found_detail: &'static str,
) -> DecodeResult<BoxHeader> {
    while pos < end {
        let header = read_child_header(bytes, pos, end)?;
        if header.kind == target {
            return Ok(header);
        }
        pos = header.end;
    }
    Err(DecodeError::InvalidData {
        detail: not_found_detail,
    })
}

fn read_child_header(bytes: &[u8], pos: u64, parent_end: u64) -> DecodeResult<BoxHeader> {
    let start_idx = usize::try_from(pos).map_err(|_| bounds_error())?;
    let available = bytes.get(start_idx..).ok_or_else(bounds_error)?;
    match parse_box_header(available, pos, Some(parent_end)) {
        Ok(BoxHeaderParse::Header(header)) => Ok(header),
        Ok(BoxHeaderParse::Incomplete { .. } | BoxHeaderParse::ToEnd { .. }) | Err(_) => {
            Err(bounds_error())
        }
    }
}

fn advance_within(pos: u64, delta: u64, limit: u64) -> DecodeResult<u64> {
    pos.checked_add(delta)
        .filter(|next| *next <= limit)
        .ok_or_else(bounds_error)
}

fn slice_fixed<const N: usize>(
    bytes: &[u8],
    start: u64,
    limit: u64,
) -> DecodeResult<(&[u8; N], u64)> {
    let len = u64::try_from(N).map_err(|_| bounds_error())?;
    let end = advance_within(start, len, limit)?;
    let start_idx = usize::try_from(start).map_err(|_| bounds_error())?;
    let end_idx = usize::try_from(end).map_err(|_| bounds_error())?;
    let array = bytes
        .get(start_idx..end_idx)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(bounds_error)?;
    Ok((array, end))
}

const fn bounds_error() -> DecodeError {
    DecodeError::InvalidData {
        detail: "sample entry box extends past parent",
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara_test_fixtures::unit_fixtures::{aac_init, flac_init};
    use kithara_test_utils::kithara;

    use super::*;

    fn extended_ancestors(bytes: &[u8], path: &[[u8; 4]]) -> Vec<u8> {
        let mut offset = 0;
        while offset + 8 <= bytes.len() {
            let size = u32::from_be_bytes(
                bytes[offset..offset + 4]
                    .try_into()
                    .expect("fixture box size"),
            ) as usize;
            assert!(size >= 8 && offset + size <= bytes.len());
            if bytes[offset + 4..offset + 8] == path[0] {
                let body = &bytes[offset + 8..offset + size];
                let body = if path.len() == 1 {
                    body.to_vec()
                } else {
                    extended_ancestors(body, &path[1..])
                };
                let mut extended = bytes[..offset].to_vec();
                extended.extend_from_slice(&1u32.to_be_bytes());
                extended.extend_from_slice(&path[0]);
                extended.extend_from_slice(&(body.len() as u64 + 16).to_be_bytes());
                extended.extend_from_slice(&body);
                extended.extend_from_slice(&bytes[offset + size..]);
                return extended;
            }
            offset += size;
        }
        panic!("fixture has no box {:?}", path[0]);
    }

    #[kithara::test(native)]
    fn extended_ancestors_preserve_aac_decoder_configuration(aac_init: Vec<u8>) {
        let expected = extract_aac_asc_raw(&aac_init).expect("AAC fixture configuration");
        let actual =
            extract_aac_asc_raw(&extended_ancestors(&aac_init, &consts::SAMPLE_TABLE_PATH))
                .expect("AAC configuration in extended ancestors");
        assert_eq!(actual, expected);
    }

    #[kithara::test(native)]
    fn extended_ancestors_preserve_flac_decoder_configuration(flac_init: Vec<u8>) {
        let expected = parse_flac_sample_entry(&flac_init).expect("FLAC fixture configuration");
        let actual =
            parse_flac_sample_entry(&extended_ancestors(&flac_init, &consts::SAMPLE_TABLE_PATH))
                .expect("FLAC configuration in extended ancestors");
        assert_eq!(actual, expected);
    }

    fn size_to_end_sample_entry(
        bytes: &[u8],
        path: &[[u8; 4]],
        entry_tag: [u8; 4],
        leaf_tag: [u8; 4],
    ) -> Vec<u8> {
        fn find_slice(bytes: &[u8], tag: [u8; 4]) -> &[u8] {
            let mut offset = 0;
            while offset + 8 <= bytes.len() {
                let size = u32::from_be_bytes(
                    bytes[offset..offset + 4]
                        .try_into()
                        .expect("fixture box size"),
                ) as usize;
                assert!(size >= 8 && offset + size <= bytes.len());
                if bytes[offset + 4..offset + 8] == tag {
                    return &bytes[offset + 8..offset + size];
                }
                offset += size;
            }
            panic!("fixture has no box {tag:?}");
        }

        let mut cursor = bytes;
        for tag in path {
            cursor = find_slice(cursor, *tag);
        }
        let stsd_prefix = &cursor[..8];
        let entry_body = find_slice(&cursor[8..], entry_tag);
        let leaf_body = find_slice(&entry_body[28..], leaf_tag);

        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&leaf_tag);
        payload.extend_from_slice(leaf_body);

        let mut entry = Vec::new();
        entry.extend_from_slice(&0u32.to_be_bytes());
        entry.extend_from_slice(&entry_tag);
        entry.extend_from_slice(&entry_body[..28]);
        entry.extend_from_slice(&payload);

        let mut stsd = Vec::new();
        stsd.extend_from_slice(&0u32.to_be_bytes());
        stsd.extend_from_slice(b"stsd");
        stsd.extend_from_slice(stsd_prefix);
        stsd.extend_from_slice(&entry);

        let mut wrapped = stsd;
        for tag in path[..path.len() - 1].iter().rev() {
            let mut box_bytes = Vec::with_capacity(8 + wrapped.len());
            box_bytes.extend_from_slice(&0u32.to_be_bytes());
            box_bytes.extend_from_slice(tag);
            box_bytes.extend_from_slice(&wrapped);
            wrapped = box_bytes;
        }
        wrapped
    }

    #[kithara::test(native)]
    fn size_to_end_ancestors_preserve_aac_and_flac_decoder_configuration(
        aac_init: Vec<u8>,
        flac_init: Vec<u8>,
    ) {
        let expected_aac = extract_aac_asc_raw(&aac_init).expect("AAC fixture configuration");
        let aac_to_end =
            size_to_end_sample_entry(&aac_init, &consts::SAMPLE_TABLE_PATH, *b"mp4a", *b"esds");
        assert_eq!(
            extract_aac_asc_raw(&aac_to_end).expect("AAC configuration in size-to-end ancestors"),
            expected_aac
        );

        let expected_flac =
            parse_flac_sample_entry(&flac_init).expect("FLAC fixture configuration");
        let flac_to_end =
            size_to_end_sample_entry(&flac_init, &consts::SAMPLE_TABLE_PATH, *b"fLaC", *b"dfLa");
        assert_eq!(
            parse_flac_sample_entry(&flac_to_end)
                .expect("FLAC configuration in size-to-end ancestors"),
            expected_flac
        );
    }

    #[kithara::test(native)]
    fn malformed_box_headers_in_sample_entry_are_rejected() {
        let truncated_eight = [0, 0, 0, 8, b'm', b'o'];
        assert!(matches!(
            extract_aac_asc_raw(&truncated_eight),
            Err(DecodeError::InvalidData { .. })
        ));

        let truncated_ext = [0, 0, 0, 1, b'm', b'o', b'o', b'v', 0, 0, 0, 0];
        assert!(matches!(
            extract_aac_asc_raw(&truncated_ext),
            Err(DecodeError::InvalidData { .. })
        ));

        let too_small = [0, 0, 0, 4, b'm', b'o', b'o', b'v'];
        assert!(matches!(
            extract_aac_asc_raw(&too_small),
            Err(DecodeError::InvalidData { .. })
        ));

        let mut small_ext = Vec::new();
        small_ext.extend_from_slice(&1u32.to_be_bytes());
        small_ext.extend_from_slice(b"moov");
        small_ext.extend_from_slice(&15u64.to_be_bytes());
        assert!(matches!(
            extract_aac_asc_raw(&small_ext),
            Err(DecodeError::InvalidData { .. })
        ));

        let mut past_parent = Vec::new();
        past_parent.extend_from_slice(&32u32.to_be_bytes());
        past_parent.extend_from_slice(b"moov");
        past_parent.extend_from_slice(&64u32.to_be_bytes());
        past_parent.extend_from_slice(b"trak");
        past_parent.extend_from_slice(&[0u8; 16]);
        assert!(matches!(
            extract_aac_asc_raw(&past_parent),
            Err(DecodeError::InvalidData { .. })
        ));

        let mut overflow = Vec::new();
        overflow.extend_from_slice(&8u32.to_be_bytes());
        overflow.extend_from_slice(b"free");
        overflow.extend_from_slice(&1u32.to_be_bytes());
        overflow.extend_from_slice(b"moov");
        overflow.extend_from_slice(&u64::MAX.to_be_bytes());
        assert!(matches!(
            extract_aac_asc_raw(&overflow),
            Err(DecodeError::InvalidData { .. })
        ));
    }

    fn es_descriptor_bytes(flags: u8, optional: &[u8]) -> Vec<u8> {
        let dcd_and_dsi = [
            0x04, 0x11, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x05, 0x02, 0x12, 0x10,
        ];
        let es_size = 3 + optional.len() + dcd_and_dsi.len();
        let mut bytes = vec![
            0x03,
            u8::try_from(es_size).expect("ES_Descriptor size fits one byte"),
            0,
            0,
            flags,
        ];
        bytes.extend_from_slice(optional);
        bytes.extend_from_slice(&dcd_and_dsi);
        bytes
    }

    #[kithara::test(native)]
    fn es_descriptor_reads_its_decoder_specific_info() {
        let rows: [(u8, &[u8]); 5] = [
            (0, &[]),
            (0x80, &[0x00, 0x01]),
            (0x40, &[0x01, b'x']),
            (0x20, &[0x00, 0x02]),
            (0xe0, &[0x00, 0x01, 0x01, b'x', 0x00, 0x02]),
        ];
        for (flags, optional) in rows {
            let bytes = es_descriptor_bytes(flags, optional);
            let mut cursor = Cursor::new(bytes.as_slice());
            let payload = read_esds_decoder_specific_info(
                &mut cursor,
                u64::try_from(bytes.len()).expect("descriptor length"),
            )
            .expect("DSI payload");
            assert_eq!(payload, [0x12, 0x10], "flags {flags:#04x}");
        }

        let past_parent = [
            0x03, 0x03, 0, 0, 0, 0x04, 0x11, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x05,
            0x02, 0x12, 0x10,
        ];
        let mut cursor = Cursor::new(past_parent.as_slice());
        let result = read_esds_decoder_specific_info(
            &mut cursor,
            u64::try_from(past_parent.len()).expect("descriptor length"),
        );
        assert!(matches!(
            result,
            Err(DecodeError::InvalidData {
                detail: "DSI extends past parent descriptor"
            })
        ));
    }
}
