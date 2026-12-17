use std::io::{self, Read, Seek, SeekFrom};

use kithara_bufpool::HasPool;
use kithara_mp4::{BoxHeader, BoxHeaderParse, parse_box_header};

use super::extract::{Reader, invalid, oversized, payload_end};
use crate::{TrackMetadata, consts::MAX_EMBEDDED_ARTWORK_BYTES};

#[derive(Clone, Copy)]
pub(super) enum Mp4Scope {
    Root,
    Movie,
    User,
    Meta,
    Items,
}

#[derive(Clone, Copy)]
enum FlacBlock {
    Comments,
    Picture,
    Skip,
}

impl From<u8> for FlacBlock {
    fn from(value: u8) -> Self {
        if value == 4 {
            Self::Comments
        } else if value == 6 {
            Self::Picture
        } else {
            Self::Skip
        }
    }
}

fn integer(bytes: &mut &[u8], little: bool) -> io::Result<usize> {
    let word = bytes
        .get(..4)
        .ok_or_else(|| invalid("truncated metadata integer"))?;
    let word = [word[0], word[1], word[2], word[3]];
    *bytes = &bytes[4..];
    usize::try_from(if little {
        u32::from_le_bytes(word)
    } else {
        u32::from_be_bytes(word)
    })
    .map_err(invalid)
}

fn field<'a>(bytes: &mut &'a [u8], little: bool) -> io::Result<&'a [u8]> {
    let len = integer(bytes, little)?;
    let value = bytes
        .get(..len)
        .ok_or_else(|| invalid("truncated metadata field"))?;
    *bytes = &bytes[len..];
    Ok(value)
}

impl<R: Read + Seek + ?Sized, S: HasPool<u8>> Reader<'_, R, S> {
    pub(super) fn flac(&mut self) -> io::Result<()> {
        let mut magic = [0; 4];
        self.read(&mut magic)?;
        loop {
            let mut header = [0; 4];
            self.read(&mut header)?;
            let size =
                usize::from(header[1]) << 16 | usize::from(header[2]) << 8 | usize::from(header[3]);
            let end = payload_end(self.source, size)?;
            self.flac_block(FlacBlock::from(header[0] & 0x7f), size)?;
            self.source.seek(SeekFrom::Start(end))?;
            if header[0] & 0x80 != 0 {
                return Ok(());
            }
        }
    }

    fn flac_block(&mut self, kind: FlacBlock, size: usize) -> io::Result<()> {
        let result = match kind {
            FlacBlock::Picture if size > MAX_EMBEDDED_ARTWORK_BYTES + 64 * 1024 => {
                oversized(size);
                return Ok(());
            }
            FlacBlock::Picture => {
                let bytes = self.bytes(size)?;
                self.flac_picture(&bytes)
            }
            FlacBlock::Comments => {
                let bytes = self.bytes(size)?;
                self.comments(&bytes)
            }
            FlacBlock::Skip => return Ok(()),
        };
        if let Err(error) = result {
            tracing::warn!(%error, "skipping malformed FLAC metadata");
        }
        Ok(())
    }

    fn comments(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        field(&mut bytes, true)?;
        let count = integer(&mut bytes, true)?;
        for _ in 0..count {
            let comment = String::from_utf8_lossy(field(&mut bytes, true)?);
            if let Some((key, value)) = comment.split_once('=') {
                self.tags.tag(key, value);
            }
        }
        Ok(())
    }

    fn flac_picture(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        integer(&mut bytes, false)?;
        let mime = String::from_utf8_lossy(field(&mut bytes, false)?);
        field(&mut bytes, false)?;
        for _ in 0..4 {
            integer(&mut bytes, false)?;
        }
        self.tags.picture(field(&mut bytes, false)?, &mime);
        Ok(())
    }

    /// Reads only the identification and comment packets, never audio pages.
    pub(super) fn ogg(&mut self) -> io::Result<()> {
        let mut packet = self.pools.get::<u8>();
        let mut packets = 0;
        let mut serial = None;
        loop {
            let mut header = [0; 27];
            self.read(&mut header)?;
            if !header.starts_with(b"OggS\0") {
                return Err(invalid("Ogg page"));
            }
            let page_serial = [header[14], header[15], header[16], header[17]];
            if serial.is_some_and(|serial| serial != page_serial) {
                return Ok(());
            }
            serial = Some(page_serial);
            let laces = self.bytes(usize::from(header[26]))?;
            for &size in laces.iter() {
                let bytes = self.bytes(usize::from(size))?;
                packet.try_extend_from_slice(&bytes).map_err(invalid)?;
                if size == 255 {
                    continue;
                }
                packets += 1;
                if packet.starts_with(b"\x03vorbis") {
                    return self.comments(&packet[7..]);
                }
                if packet.starts_with(b"OpusTags") {
                    return self.comments(&packet[8..]);
                }
                packet.clear();
                if packets >= 2 {
                    return Ok(());
                }
            }
        }
    }

    pub(super) fn mp4(&mut self, limit: Option<u64>, scope: Mp4Scope) -> io::Result<()> {
        loop {
            let position = self.source.stream_position()?;
            if limit.is_some_and(|end| position >= end) {
                return Ok(());
            }
            let header = self.mp4_header(limit)?;
            let Some(header) = header else {
                return Ok(());
            };
            mp4_child(self, scope, header)?;
            self.source.seek(SeekFrom::Start(header.end))?;
            if &header.kind == b"moov" {
                return Ok(());
            }
        }
    }

    fn mp4_header(&mut self, limit: Option<u64>) -> io::Result<Option<BoxHeader>> {
        let start = self.source.stream_position()?;
        let mut bytes = [0; 16];
        self.read(&mut bytes[..8])?;
        let parsed = parse_box_header(&bytes[..8], start, limit).map_err(invalid)?;
        let parsed = if matches!(parsed, BoxHeaderParse::Incomplete { .. }) {
            self.read(&mut bytes[8..])?;
            parse_box_header(&bytes, start, limit).map_err(invalid)?
        } else {
            parsed
        };
        match parsed {
            BoxHeaderParse::Header(header) => Ok(Some(header)),
            BoxHeaderParse::ToEnd { .. } => Ok(None),
            BoxHeaderParse::Incomplete { .. } => Err(invalid("MP4 header")),
        }
    }

    fn mp4_item(&mut self, kind: [u8; 4], end: u64) -> io::Result<()> {
        let mut name = None;
        let mut value = None;
        while self.source.stream_position()? < end {
            let Some(header) = self.mp4_header(Some(end))? else {
                break;
            };
            let size = usize::try_from(header.payload_len()).map_err(invalid)?;
            if &kind == b"covr" && size > MAX_EMBEDDED_ARTWORK_BYTES + 64 * 1024 {
                oversized(size);
            } else {
                match &header.kind {
                    b"name" if size >= 4 => {
                        let bytes = self.bytes(size)?;
                        name = Some(String::from_utf8_lossy(&bytes[4..]).into_owned());
                    }
                    b"data" if size >= 8 => {
                        let bytes = self.bytes(size)?;
                        value = mp4_value(&mut self.tags, kind, &bytes);
                    }
                    _ => {}
                }
            }
            self.source.seek(SeekFrom::Start(header.end))?;
        }
        let key = mp4_key(kind, name.as_deref());
        if let (Some(key), Some(value)) = (key, value) {
            self.tags.tag(key, &value);
        }
        Ok(())
    }
}

fn mp4_child<R: Read + Seek + ?Sized, S: HasPool<u8>>(
    reader: &mut Reader<'_, R, S>,
    scope: Mp4Scope,
    header: BoxHeader,
) -> io::Result<()> {
    match (scope, &header.kind) {
        (Mp4Scope::Root, b"moov") => reader.mp4(Some(header.end), Mp4Scope::Movie)?,
        (Mp4Scope::Movie, b"udta") => reader.mp4(Some(header.end), Mp4Scope::User)?,
        (Mp4Scope::Movie | Mp4Scope::User, b"meta") => {
            let mut flags = [0; 4];
            reader.read(&mut flags)?;
            if flags != [0; 4] {
                reader.source.seek(SeekFrom::Start(header.payload_start))?;
            }
            reader.mp4(Some(header.end), Mp4Scope::Meta)?;
        }
        (Mp4Scope::Meta, b"ilst") => reader.mp4(Some(header.end), Mp4Scope::Items)?,
        (Mp4Scope::Items, _) => reader.mp4_item(header.kind, header.end)?,
        _ => {}
    }
    Ok(())
}

fn mp4_value(tags: &mut TrackMetadata, kind: [u8; 4], bytes: &[u8]) -> Option<String> {
    let payload = &bytes[8..];
    match &kind {
        b"covr" => {
            let mime = if bytes[3] == 14 {
                "image/png"
            } else {
                "image/jpeg"
            };
            tags.picture(payload, mime);
        }
        b"trkn" if payload.len() >= 4 => {
            tags.track_number = Some(u32::from(u16::from_be_bytes([payload[2], payload[3]])));
        }
        b"tmpo" if payload.len() >= 2 => {
            tags.bpm = Some(f32::from(u16::from_be_bytes([payload[0], payload[1]])));
        }
        _ => {
            return match u32::from_be_bytes([0, bytes[1], bytes[2], bytes[3]]) {
                1 => Some(String::from_utf8_lossy(payload).into_owned()),
                2 if payload.len().is_multiple_of(2) => Some(
                    char::decode_utf16(
                        payload
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .copied()
                            .map(u16::from_be_bytes),
                    )
                    .map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect(),
                ),
                _ => None,
            };
        }
    }
    None
}

fn mp4_key(kind: [u8; 4], name: Option<&str>) -> Option<&str> {
    match &kind {
        b"\xa9nam" => Some("TITLE"),
        b"\xa9ART" => Some("ARTIST"),
        b"\xa9alb" => Some("ALBUM"),
        b"aART" => Some("ALBUMARTIST"),
        b"----" => name,
        _ => None,
    }
}
