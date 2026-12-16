//! Bounded structural checks for embedded image payloads.

pub(super) fn mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && valid_png(bytes) {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8") && valid_jpeg(bytes) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"RIFF") && valid_webp(bytes) {
        Some("image/webp")
    } else if (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) && valid_gif(bytes) {
        Some("image/gif")
    } else if bytes.starts_with(b"BM") && valid_bmp(bytes) {
        Some("image/bmp")
    } else {
        None
    }
}

fn valid_png(bytes: &[u8]) -> bool {
    let mut chunks = &bytes[8..];
    let mut header = false;
    let mut data = false;
    while chunks.len() >= 12 {
        let len = u32::from_be_bytes([chunks[0], chunks[1], chunks[2], chunks[3]]);
        let Ok(len) = usize::try_from(len) else {
            return false;
        };
        let Some(total) = len.checked_add(12) else {
            return false;
        };
        if total > chunks.len() {
            return false;
        }
        let kind = &chunks[4..8];
        if !header {
            if kind != b"IHDR" || !valid_png_ihdr(&chunks[8..8 + len]) {
                return false;
            }
            header = true;
        } else if kind == b"IHDR" {
            return false;
        }
        if kind == b"IDAT" {
            data |= len > 0;
        }
        if kind == b"IEND" {
            return header && data && len == 0 && total == chunks.len();
        }
        chunks = &chunks[total..];
    }
    false
}

fn valid_png_ihdr(body: &[u8]) -> bool {
    if body.len() != 13 || body[0..4] == [0; 4] || body[4..8] == [0; 4] {
        return false;
    }
    let depth = body[8];
    let valid_depth = match body[9] {
        0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
        2 | 4 | 6 => matches!(depth, 8 | 16),
        3 => matches!(depth, 1 | 2 | 4 | 8),
        _ => false,
    };
    valid_depth && body[10..12] == [0, 0] && body[12] <= 1
}

fn valid_jpeg(bytes: &[u8]) -> bool {
    let mut rest = &bytes[2..];
    let mut frame = false;
    let mut scan = false;
    while let Some((marker, tail)) = next_jpeg_marker(rest) {
        rest = tail;
        match marker {
            0xd9 => return frame && scan && rest.is_empty(),
            0x00 | 0xd8 | 0xd0..=0xd7 => return false,
            0x01 => continue,
            _ => {}
        }
        let Some(length) = rest.get(..2) else {
            return false;
        };
        let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
        if length < 2 || length > rest.len() {
            return false;
        }
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            if !valid_jpeg_frame(&rest[..length]) {
                return false;
            }
            frame = true;
        }
        if marker == 0xda {
            if !frame || !valid_jpeg_scan(&rest[..length]) {
                return false;
            }
            scan = true;
        }
        rest = &rest[length..];
        if marker == 0xda {
            let Some(tail) = skip_jpeg_entropy(rest) else {
                return false;
            };
            rest = tail;
        }
    }
    false
}

fn next_jpeg_marker(rest: &[u8]) -> Option<(u8, &[u8])> {
    let Some((&0xff, mut tail)) = rest.split_first() else {
        return None;
    };
    while tail.first() == Some(&0xff) {
        tail = &tail[1..];
    }
    let Some((&marker, tail)) = tail.split_first() else {
        return None;
    };
    Some((marker, tail))
}

fn valid_jpeg_frame(segment: &[u8]) -> bool {
    segment.len() >= 8
        && segment[7] != 0
        && segment[3..5] != [0; 2]
        && segment[5..7] != [0; 2]
        && segment.len() == 8 + 3 * usize::from(segment[7])
}

fn valid_jpeg_scan(segment: &[u8]) -> bool {
    segment.len() >= 6 && segment[2] != 0 && segment.len() == 6 + 2 * usize::from(segment[2])
}

fn skip_jpeg_entropy(mut rest: &[u8]) -> Option<&[u8]> {
    loop {
        let Some(index) = rest.iter().position(|byte| *byte == 0xff) else {
            return None;
        };
        rest = &rest[index..];
        let mut marker_index = 1;
        while rest.get(marker_index) == Some(&0xff) {
            marker_index += 1;
        }
        match rest.get(marker_index) {
            Some(0x00 | 0xd0..=0xd7) => rest = &rest[marker_index + 1..],
            Some(_) => return Some(rest),
            None => return None,
        }
    }
}

struct RiffChunk<'a> {
    kind: &'a [u8; 4],
    payload: &'a [u8],
    tail: &'a [u8],
}

fn next_riff_chunk(rest: &[u8]) -> Option<RiffChunk<'_>> {
    let header = rest.get(..8)?;
    let kind: &[u8; 4] = header[..4].try_into().ok()?;
    let len = usize::try_from(u32::from_le_bytes([
        header[4], header[5], header[6], header[7],
    ]))
    .ok()?;
    let payload_end = 8usize.checked_add(len)?;
    let end = payload_end.checked_add(len % 2)?;
    let payload = rest.get(8..payload_end)?;
    let tail = rest.get(end..)?;
    Some(RiffChunk {
        kind,
        payload,
        tail,
    })
}

fn valid_vp8_payload(payload: &[u8]) -> bool {
    if payload.len() < 10 || payload[3..6] != [0x9d, 0x01, 0x2a] {
        return false;
    }
    if payload[0] & 1 != 0 || ((payload[0] >> 1) & 0x07) > 3 {
        return false;
    }
    let Ok(first_part_size) =
        usize::try_from(u32::from_le_bytes([payload[0], payload[1], payload[2], 0]) >> 5)
    else {
        return false;
    };
    let width = u16::from_le_bytes([payload[6], payload[7]]) & 0x3fff;
    let height = u16::from_le_bytes([payload[8], payload[9]]) & 0x3fff;
    width > 0
        && height > 0
        && first_part_size > 0
        && 10usize
            .checked_add(first_part_size)
            .is_some_and(|end| end <= payload.len())
}

fn valid_vp8l_payload(payload: &[u8]) -> bool {
    if payload.len() <= 5 || payload[0] != 0x2f {
        return false;
    }
    let header = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
    (header >> 29) == 0
}

fn valid_vp8x_payload(payload: &[u8]) -> bool {
    if payload.len() != 10 || payload[1..4] != [0; 3] {
        return false;
    }
    let width = u64::from(u32::from_le_bytes([payload[4], payload[5], payload[6], 0])) + 1;
    let height = u64::from(u32::from_le_bytes([payload[7], payload[8], payload[9], 0])) + 1;
    width
        .checked_mul(height)
        .is_some_and(|pixels| pixels <= u64::from(u32::MAX))
}

fn valid_anmf_payload(payload: &[u8]) -> bool {
    let Some(mut rest) = payload.get(16..) else {
        return false;
    };
    let mut has_image = false;
    while !rest.is_empty() {
        let Some(RiffChunk {
            kind,
            payload: chunk_payload,
            tail,
        }) = next_riff_chunk(rest)
        else {
            return false;
        };
        match kind {
            b"VP8 " => {
                if !valid_vp8_payload(chunk_payload) {
                    return false;
                }
                has_image = true;
            }
            b"VP8L" => {
                if !valid_vp8l_payload(chunk_payload) {
                    return false;
                }
                has_image = true;
            }
            _ => {}
        }
        rest = tail;
    }
    has_image
}

fn valid_webp(bytes: &[u8]) -> bool {
    if bytes.len() < 20 || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if usize::try_from(size)
        .ok()
        .and_then(|size| size.checked_add(8))
        != Some(bytes.len())
    {
        return false;
    }
    let Some(RiffChunk {
        kind: first_kind,
        payload: first_payload,
        tail: rest,
    }) = next_riff_chunk(&bytes[12..])
    else {
        return false;
    };
    match first_kind {
        b"VP8 " => rest.is_empty() && valid_vp8_payload(first_payload),
        b"VP8L" => rest.is_empty() && valid_vp8l_payload(first_payload),
        b"VP8X" => {
            valid_vp8x_payload(first_payload)
                && valid_webp_chunks(rest, first_payload[0] & 0x02 != 0)
        }
        _ => false,
    }
}

fn valid_webp_chunks(mut rest: &[u8], animated: bool) -> bool {
    let mut has_anim = false;
    let mut has_image = false;
    while !rest.is_empty() {
        let Some(RiffChunk {
            kind,
            payload,
            tail,
        }) = next_riff_chunk(rest)
        else {
            return false;
        };
        match kind {
            b"VP8 " => {
                if animated || !valid_vp8_payload(payload) {
                    return false;
                }
                has_image = true;
            }
            b"VP8L" => {
                if animated || !valid_vp8l_payload(payload) {
                    return false;
                }
                has_image = true;
            }
            b"ANIM" => {
                if !animated || has_anim || payload.len() != 6 {
                    return false;
                }
                has_anim = true;
            }
            b"ANMF" => {
                if !animated || !has_anim || !valid_anmf_payload(payload) {
                    return false;
                }
                has_image = true;
            }
            b"VP8X" => return false,
            _ => {}
        }
        rest = tail;
    }
    has_image && (!animated || has_anim)
}

fn valid_gif(bytes: &[u8]) -> bool {
    if bytes.len() < 13 || bytes[6..8] == [0; 2] || bytes[8..10] == [0; 2] {
        return false;
    }
    let table_size = |flags: u8| {
        if flags & 0x80 == 0 {
            0
        } else {
            3 * (1usize << ((flags & 7) + 1))
        }
    };
    let Some(mut rest) = bytes.get(13 + table_size(bytes[10])..) else {
        return false;
    };
    let mut image = false;
    loop {
        let Some((&kind, tail)) = rest.split_first() else {
            return false;
        };
        rest = tail;
        match kind {
            0x3b => return image && rest.is_empty(),
            0x21 => {
                let Some(tail) = rest.get(1..) else {
                    return false;
                };
                rest = tail;
            }
            0x2c => {
                let Some(descriptor) = rest.get(..9) else {
                    return false;
                };
                if descriptor[4..6] == [0; 2] || descriptor[6..8] == [0; 2] {
                    return false;
                }
                let Some(tail) = rest.get(10 + table_size(descriptor[8])..) else {
                    return false;
                };
                rest = tail;
                image = true;
            }
            _ => return false,
        }
        loop {
            let Some((&size, tail)) = rest.split_first() else {
                return false;
            };
            let Some(tail) = tail.get(usize::from(size)..) else {
                return false;
            };
            rest = tail;
            if size == 0 {
                break;
            }
        }
    }
}

fn valid_bmp(bytes: &[u8]) -> bool {
    let Some(header) = bytes.get(..54) else {
        return false;
    };
    let word =
        |at| u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
    let (Ok(size), Ok(offset), Ok(dib)) = (
        usize::try_from(word(2)),
        usize::try_from(word(10)),
        usize::try_from(word(14)),
    ) else {
        return false;
    };
    if size != bytes.len()
        || dib < 40
        || !dib.checked_add(14).is_some_and(|end| end <= offset)
        || offset >= size
        || header[26..28] != [1, 0]
    {
        return false;
    }
    let raw_width = i32::from_le_bytes([header[18], header[19], header[20], header[21]]);
    let raw_height = i32::from_le_bytes([header[22], header[23], header[24], header[25]]);
    let (Ok(width), Ok(height)) = (
        usize::try_from(raw_width),
        usize::try_from(raw_height.unsigned_abs()),
    ) else {
        return false;
    };
    if width == 0 || height == 0 {
        return false;
    }
    let bpp = u16::from_le_bytes([header[28], header[29]]);
    let compression = word(30);
    match compression {
        0 | 3 | 6 => {
            if !matches!(bpp, 1 | 2 | 4 | 8 | 16 | 24 | 32) {
                return false;
            }
            let Some(min_pixel_bytes) = width
                .checked_mul(usize::from(bpp))
                .and_then(|bits| bits.checked_add(31))
                .map(|bits| bits / 32)
                .and_then(|words| words.checked_mul(4))
                .and_then(|stride| stride.checked_mul(height))
            else {
                return false;
            };
            offset
                .checked_add(min_pixel_bytes)
                .is_some_and(|min_end| min_end <= size)
        }
        1 => {
            bpp == 8
                && bytes
                    .get(offset..)
                    .is_some_and(|data| valid_bmp_rle(data, false))
        }
        2 => {
            bpp == 4
                && bytes
                    .get(offset..)
                    .is_some_and(|data| valid_bmp_rle(data, true))
        }
        _ => false,
    }
}

fn valid_bmp_rle(mut rest: &[u8], rle4: bool) -> bool {
    while let [first, second, tail @ ..] = rest {
        if *first != 0 {
            rest = tail;
            continue;
        }
        match *second {
            0x00 => rest = tail,
            0x01 => return true,
            0x02 => {
                let Some(next) = tail.get(2..) else {
                    return false;
                };
                rest = next;
            }
            count => {
                let count = usize::from(count);
                let data_bytes = if rle4 { count.div_ceil(2) } else { count };
                let padded = data_bytes + (data_bytes % 2);
                let Some(next) = tail.get(padded..) else {
                    return false;
                };
                rest = next;
            }
        }
    }
    false
}
