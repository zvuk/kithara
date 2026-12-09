use kithara_stream::id3v2_tag_len;

pub(super) mod consts {
    pub(super) const MPEG_HEADER_LEN: usize = 4;
    pub(super) const SYNC_MASK: u32 = 0xffe0_0000;
    pub(super) const SYNC_VALUE: u32 = 0xffe0_0000;
    pub(in crate::gapless) const LAME_TRIM_SPAN: usize = MPEG_HEADER_LEN + 32 + 120 + 24;
}

/// Raw fields read from the LAME extension of a Xing/Info tag.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LameTrim {
    pub(crate) enc_delay: u32,
    pub(crate) enc_padding: u32,
    /// Rate of the stream the counts are in, from the tag's frame header.
    pub(crate) sample_rate: u32,
}

/// Read raw `enc_delay`/`enc_padding` from a Xing/Info+LAME tag in `data`.
pub(crate) fn read_lame_trim(data: &[u8]) -> Option<LameTrim> {
    let tag = read_xing_tag(data)?;
    let cursor = xing_lame_cursor(tag.flags)?;
    let lame = tag.tag.get(cursor..)?;
    if lame.len() < 24 {
        return None;
    }
    let encoder = &lame[..4];
    if encoder != b"LAME" && encoder != b"Lavf" && encoder != b"Lavc" {
        return None;
    }
    let trim_word = u32::from_be_bytes([0, lame[21], lame[22], lame[23]]);
    let enc_delay = trim_word >> 12;
    let enc_padding = trim_word & 0xfff;
    Some(LameTrim {
        enc_delay,
        enc_padding,
        sample_rate: tag.sample_rate,
    })
}

struct XingTag<'a> {
    tag: &'a [u8],
    flags: u32,
    sample_rate: u32,
}

fn read_xing_tag(data: &[u8]) -> Option<XingTag<'_>> {
    let frame_start = find_frame_start(data)?;
    let frame_bytes = data.get(frame_start..)?;
    if frame_bytes.len() < consts::MPEG_HEADER_LEN {
        return None;
    }
    let header_word = u32::from_be_bytes([
        frame_bytes[0],
        frame_bytes[1],
        frame_bytes[2],
        frame_bytes[3],
    ]);
    let header = parse_header(header_word)?;
    let side_info = side_info_len(header);
    let tag_offset = consts::MPEG_HEADER_LEN + side_info;
    let tag = frame_bytes.get(tag_offset..)?;
    if tag.len() < 8 {
        return None;
    }
    let id = &tag[..4];
    if id != b"Xing" && id != b"Info" {
        return None;
    }
    let flags = u32::from_be_bytes([tag[4], tag[5], tag[6], tag[7]]);
    Some(XingTag {
        tag,
        flags,
        sample_rate: header.sample_rate,
    })
}

fn xing_lame_cursor(flags: u32) -> Option<usize> {
    let mut cursor = 8usize;
    if flags & 0x1 != 0 {
        cursor = cursor.checked_add(4)?;
    }
    if flags & 0x2 != 0 {
        cursor = cursor.checked_add(4)?;
    }
    if flags & 0x4 != 0 {
        cursor = cursor.checked_add(100)?;
    }
    if flags & 0x8 != 0 {
        cursor = cursor.checked_add(4)?;
    }
    Some(cursor)
}

fn find_frame_start(data: &[u8]) -> Option<usize> {
    let mut idx = skip_id3v2(data);
    while idx + consts::MPEG_HEADER_LEN <= data.len() {
        let word = u32::from_be_bytes([data[idx], data[idx + 1], data[idx + 2], data[idx + 3]]);
        if word & consts::SYNC_MASK == consts::SYNC_VALUE && parse_header(word).is_some() {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

pub(super) fn skip_id3v2(data: &[u8]) -> usize {
    let mut end = 0;
    while let Some(length) = data.get(end..).and_then(id3v2_tag_len) {
        let Some(next) = usize::try_from(length)
            .ok()
            .and_then(|length| end.checked_add(length))
        else {
            break;
        };
        end = next;
    }
    end
}

#[derive(Debug, Clone, Copy)]
struct FrameHeader {
    side_info_mono: bool,
    samples_per_frame: u32,
    sample_rate: u32,
}

fn parse_header(word: u32) -> Option<FrameHeader> {
    let version_bits = (word >> 19) & 0x3;
    let layer_bits = (word >> 17) & 0x3;
    if layer_bits != 0b01 {
        return None;
    }
    let (samples_per_frame, rates) = match version_bits {
        0b11 => (1152, [44_100, 48_000, 32_000]),
        0b10 => (576, [22_050, 24_000, 16_000]),
        0b00 => (576, [11_025, 12_000, 8_000]),
        _ => return None,
    };
    let sample_rate = *rates.get(usize::try_from((word >> 10) & 0x3).ok()?)?;
    let channel_mode = (word >> 6) & 0x3;
    let mono = channel_mode == 0b11;
    Some(FrameHeader {
        samples_per_frame,
        side_info_mono: mono,
        sample_rate,
    })
}

const fn side_info_len(header: FrameHeader) -> usize {
    match (header.samples_per_frame, header.side_info_mono) {
        (1152, true) | (576, false) => 17,
        (1152, false) => 32,
        (576, true) => 9,
        _ => 0,
    }
}

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    fn build_mpeg1_stereo_xing(enc_delay: u32, enc_padding: u32) -> Vec<u8> {
        let mut buf = vec![0u8; 384];
        buf[0] = 0xff;
        buf[1] = 0xfb;
        buf[2] = 0x90;
        buf[3] = 0x00;
        let tag_off = 36;
        buf[tag_off..tag_off + 4].copy_from_slice(b"Xing");
        buf[tag_off + 4..tag_off + 8].copy_from_slice(&0x0000_000fu32.to_be_bytes());
        buf[tag_off + 8..tag_off + 12].copy_from_slice(&100u32.to_be_bytes());
        buf[tag_off + 12..tag_off + 16].copy_from_slice(&38400u32.to_be_bytes());
        buf[tag_off + 116..tag_off + 120].copy_from_slice(&0u32.to_be_bytes());
        let lame_off = tag_off + 120;
        buf[lame_off..lame_off + 4].copy_from_slice(b"LAME");
        let trim = (enc_delay << 12) | (enc_padding & 0xfff);
        buf[lame_off + 21] = ((trim >> 16) & 0xff) as u8;
        buf[lame_off + 22] = ((trim >> 8) & 0xff) as u8;
        buf[lame_off + 23] = (trim & 0xff) as u8;
        buf
    }

    #[kithara::test(native)]
    fn extracts_lame_trim_from_xing_frame() {
        let buf = build_mpeg1_stereo_xing(576, 960);
        let lame = read_lame_trim(&buf).expect("BUG: lame");
        assert_eq!(lame.enc_delay, 576);
        assert_eq!(lame.enc_padding, 960);
        assert_eq!(lame.sample_rate, 44_100);
    }

    #[kithara::test(native)]
    fn returns_none_when_tag_missing() {
        let buf = vec![0xff, 0xfb, 0x90, 0x00, 0, 0, 0, 0];
        assert!(read_lame_trim(&buf).is_none());
    }
}
