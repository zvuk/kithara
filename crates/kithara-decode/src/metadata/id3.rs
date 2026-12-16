use std::io::{self, Read, Seek, SeekFrom};

use kithara_bufpool::{ByteBuffer, HasPool};

use super::extract::{Reader, invalid, oversized, payload_end};
use crate::consts::MAX_EMBEDDED_ARTWORK_BYTES;

#[derive(Clone, Copy)]
enum Version {
    V2,
    V3,
    V4,
}

impl TryFrom<u8> for Version {
    type Error = io::Error;

    fn try_from(value: u8) -> io::Result<Self> {
        let index = value.checked_sub(2).ok_or_else(|| invalid("ID3 version"))?;
        [Self::V2, Self::V3, Self::V4]
            .get(usize::from(index))
            .copied()
            .ok_or_else(|| invalid("ID3 version"))
    }
}

#[derive(Clone, Copy)]
enum Encoding {
    Latin,
    Utf16,
    Utf16Be,
    Utf8,
}

impl TryFrom<u8> for Encoding {
    type Error = io::Error;

    fn try_from(value: u8) -> io::Result<Self> {
        [Self::Latin, Self::Utf16, Self::Utf16Be, Self::Utf8]
            .get(usize::from(value))
            .copied()
            .ok_or_else(|| invalid("ID3 text encoding"))
    }
}

fn text(bytes: &[u8], encoding: Encoding) -> String {
    match encoding {
        Encoding::Latin => bytes.iter().map(|b| char::from(*b)).collect(),
        Encoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        Encoding::Utf16 | Encoding::Utf16Be => {
            let little = matches!(encoding, Encoding::Utf16) && bytes.starts_with(&[0xff, 0xfe]);
            let bytes = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
                &bytes[2..]
            } else {
                bytes
            };
            char::decode_utf16(bytes.as_chunks::<2>().0.iter().map(|&pair| {
                if little {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            }))
            .map(|decoded| decoded.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
        }
    }
}

fn terminated(bytes: &[u8], encoding: Encoding) -> Option<(&[u8], &[u8])> {
    let width = if matches!(encoding, Encoding::Utf16 | Encoding::Utf16Be) {
        2
    } else {
        1
    };
    let end = bytes
        .chunks_exact(width)
        .position(|v| v.iter().all(|b| *b == 0))?
        * width;
    Some((&bytes[..end], &bytes[end + width..]))
}

fn synchsafe(bytes: &[u8]) -> io::Result<usize> {
    bytes.iter().try_fold(0usize, |size, byte| {
        if *byte >= 128 {
            return Err(invalid("ID3 synchsafe size"));
        }
        Ok((size << 7) | usize::from(*byte))
    })
}

struct FrameHeader<'a> {
    key: &'a [u8],
    size: usize,
    encoded: bool,
    unsync: bool,
}

impl Version {
    const fn header_len(self) -> usize {
        match self {
            Self::V2 => 6,
            Self::V3 | Self::V4 => 10,
        }
    }

    fn frame(self, bytes: &[u8; 10]) -> io::Result<FrameHeader<'_>> {
        let (key, size, encoded) = match self {
            Self::V2 => (
                &bytes[..3],
                usize::from(bytes[3]) << 16 | usize::from(bytes[4]) << 8 | usize::from(bytes[5]),
                false,
            ),
            Self::V3 => (
                &bytes[..4],
                usize::try_from(u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]))
                    .map_err(invalid)?,
                bytes[9] & 0xe0 != 0,
            ),
            Self::V4 => (&bytes[..4], synchsafe(&bytes[4..8])?, bytes[9] & 0x4d != 0),
        };
        Ok(FrameHeader {
            key,
            size,
            encoded,
            unsync: matches!(self, Self::V4) && bytes[9] & 2 != 0,
        })
    }
}

fn unsync(data: &mut ByteBuffer) {
    let mut previous = 0;
    let mut read = 0;
    let mut write = 0;
    while read < data.len() {
        let byte = data[read];
        if previous != 0xff || byte != 0 {
            data[write] = byte;
            write += 1;
        }
        previous = byte;
        read += 1;
    }
    data.truncate(write);
}

fn picture_mime(data: &[u8], legacy: bool) -> io::Result<(String, &[u8])> {
    if legacy {
        let format = data.get(..3).ok_or_else(|| invalid("PIC format"))?;
        let mime = if format == b"PNG" {
            "image/png"
        } else {
            "image/jpeg"
        };
        Ok((mime.to_owned(), &data[3..]))
    } else {
        let (mime, rest) = terminated(data, Encoding::Latin).ok_or_else(|| invalid("APIC MIME"))?;
        Ok((text(mime, Encoding::Latin), rest))
    }
}

impl<R: Read + Seek + ?Sized, S: HasPool<u8>> Reader<'_, R, S> {
    pub(super) fn id3(&mut self, header: &[u8; 10]) -> io::Result<()> {
        let version = Version::try_from(header[3])?;
        let mut remaining = synchsafe(&header[6..10])?;
        if header[5] & 0x40 != 0 && !matches!(version, Version::V2) {
            remaining = remaining
                .checked_sub(self.id3_extended(version)?)
                .ok_or_else(|| invalid("ID3 extended extent"))?;
        }
        while remaining >= version.header_len() {
            let mut frame = [0; 10];
            self.read(&mut frame[..version.header_len()])?;
            if frame[0] == 0 {
                break;
            }
            let frame = version.frame(&frame)?;
            remaining = remaining
                .checked_sub(version.header_len())
                .and_then(|left| left.checked_sub(frame.size))
                .ok_or_else(|| invalid("ID3 frame extent"))?;
            self.id3_payload(&frame, header[5] & 0x80 != 0)?;
        }
        Ok(())
    }

    fn id3_extended(&mut self, version: Version) -> io::Result<usize> {
        let mut size = [0; 4];
        self.read(&mut size)?;
        let size = match version {
            Version::V4 => synchsafe(&size)?.checked_sub(4),
            Version::V2 | Version::V3 => {
                Some(usize::try_from(u32::from_be_bytes(size)).map_err(invalid)?)
            }
        }
        .ok_or_else(|| invalid("ID3 extended header"))?;
        self.source
            .seek(SeekFrom::Current(i64::try_from(size).map_err(invalid)?))?;
        size.checked_add(4)
            .ok_or_else(|| invalid("ID3 extended size"))
    }

    fn id3_payload(&mut self, frame: &FrameHeader<'_>, unsynchronized: bool) -> io::Result<()> {
        let end = payload_end(self.source, frame.size)?;
        let picture = frame.key == b"APIC" || frame.key == b"PIC";
        if picture && frame.size > MAX_EMBEDDED_ARTWORK_BYTES + 64 * 1024 {
            oversized(frame.size);
        } else if !frame.encoded && (picture || frame.key.starts_with(b"T")) {
            let mut data = self.bytes(frame.size)?;
            if unsynchronized || frame.unsync {
                unsync(&mut data);
            }
            if let Err(error) = self.id3_frame(frame.key, &data) {
                tracing::warn!(%error, "skipping malformed ID3 frame");
            }
        }
        self.source.seek(SeekFrom::Start(end))?;
        Ok(())
    }

    fn id3_frame(&mut self, key: &[u8], data: &[u8]) -> io::Result<()> {
        let (&encoding, data) = data
            .split_first()
            .ok_or_else(|| invalid("empty ID3 frame"))?;
        let encoding = Encoding::try_from(encoding)?;
        if key == b"APIC" || key == b"PIC" {
            let (mime, rest) = picture_mime(data, key == b"PIC")?;
            let (_, rest) = rest.split_first().ok_or_else(|| invalid("picture type"))?;
            let (_, image) =
                terminated(rest, encoding).ok_or_else(|| invalid("picture description"))?;
            self.tags.picture(image, &mime);
        } else if key == b"TXXX" || key == b"TXX" {
            let value = text(data, encoding);
            if let Some((name, value)) = value.split_once('\0') {
                self.tags.tag(name, value);
            }
        } else {
            self.tags
                .tag(&String::from_utf8_lossy(key), &text(data, encoding));
        }
        Ok(())
    }
}
