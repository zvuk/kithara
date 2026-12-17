use std::io::{self, Read, Seek, SeekFrom};

use kithara_bufpool::{ByteBuffer, HasPool};

use super::extract::{Reader, invalid, oversized, payload_end};
use crate::consts::{ID3_UNSYNCHRONISED_RUN_BYTES, MAX_EMBEDDED_ARTWORK_BYTES};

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

/// Bytes an extended header holds past its four size bytes.
fn extended_size(version: Version, size: [u8; 4]) -> io::Result<usize> {
    let size = match version {
        Version::V4 => synchsafe(&size)?.checked_sub(4),
        Version::V2 | Version::V3 => {
            Some(usize::try_from(u32::from_be_bytes(size)).map_err(invalid)?)
        }
    };
    size.ok_or_else(|| invalid("ID3 extended header"))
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

enum FrameBody {
    Parse,
    Skip,
}

/// What happens to a frame body: text and pictures within the artwork bound
/// are read, while a larger picture is reported and skipped.
fn frame_body(key: &[u8], size: usize, encoded: bool) -> FrameBody {
    let picture = key == b"APIC" || key == b"PIC";
    if picture && size > MAX_EMBEDDED_ARTWORK_BYTES + 64 * 1024 {
        oversized(size);
        FrameBody::Skip
    } else if !encoded && (picture || key.starts_with(b"T")) {
        FrameBody::Parse
    } else {
        FrameBody::Skip
    }
}

/// Where an unsynchronised tag body stands: `remaining` source bytes belong
/// to the tag, and a `0` that follows `0xff` is padding rather than data.
struct TagBody {
    after_ff: bool,
    remaining: usize,
}

impl<R: Read + Seek + ?Sized, S: HasPool<u8>> Reader<'_, R, S> {
    /// Parses the frames of one tag. `ID3v2.2` and `ID3v2.3` unsynchronise
    /// the whole tag, so a frame size counts the bytes left once the padding
    /// is gone. `ID3v2.4` pads each frame and its size already counts the
    /// padding.
    pub(super) fn id3(&mut self, header: &[u8; 10]) -> io::Result<()> {
        let version = Version::try_from(header[3])?;
        let size = synchsafe(&header[6..10])?;
        let extended = header[5] & 0x40 != 0 && !matches!(version, Version::V2);
        if header[5] & 0x80 != 0 && !matches!(version, Version::V4) {
            return self.id3_tag_unsynchronised(version, extended, size);
        }
        let mut remaining = self.id3_body_size(version, extended, size)?;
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

    /// Source bytes the tag holds after its extended header.
    fn id3_body_size(
        &mut self,
        version: Version,
        extended: bool,
        size: usize,
    ) -> io::Result<usize> {
        if !extended {
            return Ok(size);
        }
        size.checked_sub(self.id3_extended(version)?)
            .ok_or_else(|| invalid("ID3 extended extent"))
    }

    fn id3_extended(&mut self, version: Version) -> io::Result<usize> {
        let mut size = [0; 4];
        self.read(&mut size)?;
        let size = extended_size(version, size)?;
        self.source
            .seek(SeekFrom::Current(i64::try_from(size).map_err(invalid)?))?;
        size.checked_add(4)
            .ok_or_else(|| invalid("ID3 extended size"))
    }

    /// Frames of a tag whose whole body is stored unsynchronised, extended
    /// header included.
    fn id3_tag_unsynchronised(
        &mut self,
        version: Version,
        extended: bool,
        size: usize,
    ) -> io::Result<()> {
        let mut body = TagBody {
            after_ff: false,
            remaining: size,
        };
        if extended {
            self.skip_unsynchronised_extended(&mut body, version)?;
        }
        loop {
            let mut header = [0; 10];
            if !self.unsynchronised(&mut body, &mut header[..version.header_len()])? {
                return Ok(());
            }
            if header[0] == 0 {
                return Ok(());
            }
            let frame = version.frame(&header)?;
            match frame_body(frame.key, frame.size, frame.encoded) {
                FrameBody::Parse => {
                    let mut data = self.spare(frame.size)?;
                    if !self.unsynchronised(&mut body, &mut data)? {
                        return Err(invalid("ID3 frame extent"));
                    }
                    self.id3_data(frame.key, &data);
                }
                FrameBody::Skip => self.skip_unsynchronised(&mut body, frame.size)?,
            }
        }
    }

    /// Fills `out` from an unsynchronised tag body; `false` once the tag
    /// ended before `out` is full.
    fn unsynchronised(&mut self, body: &mut TagBody, out: &mut [u8]) -> io::Result<bool> {
        let mut filled = 0;
        while filled < out.len() {
            let wrote = self.pull(body, &mut out[filled..])?;
            if wrote == 0 {
                return Ok(false);
            }
            filled += wrote;
        }
        Ok(true)
    }

    /// Steps an unparsed unsynchronised body of `count` bytes.
    fn skip_unsynchronised(&mut self, body: &mut TagBody, count: usize) -> io::Result<()> {
        let mut skipped = 0;
        let mut scratch = [0u8; ID3_UNSYNCHRONISED_RUN_BYTES];
        while skipped < count {
            let need = (count - skipped).min(scratch.len());
            let wrote = self.pull(body, &mut scratch[..need])?;
            if wrote == 0 {
                return Err(invalid("ID3 frame extent"));
            }
            skipped += wrote;
        }
        Ok(())
    }

    /// Steps the extended header of an unsynchronised tag, which the tag
    /// flag escapes together with its frames.
    fn skip_unsynchronised_extended(
        &mut self,
        body: &mut TagBody,
        version: Version,
    ) -> io::Result<()> {
        let mut size = [0; 4];
        if !self.unsynchronised(body, &mut size)? {
            return Err(invalid("ID3 extended header"));
        }
        self.skip_unsynchronised(body, extended_size(version, size)?)
    }

    /// Reads one run of an unsynchronised tag body into `out` without the
    /// padding `0` after each `0xff`, returning how many bytes it wrote;
    /// `0` once the tag ended. A run never holds more source bytes than
    /// `out` has room, so it cannot write past the frame being parsed.
    fn pull(&mut self, body: &mut TagBody, out: &mut [u8]) -> io::Result<usize> {
        let mut raw = [0u8; ID3_UNSYNCHRONISED_RUN_BYTES];
        loop {
            let take = body.remaining.min(out.len()).min(raw.len());
            if take == 0 {
                return Ok(0);
            }
            self.read(&mut raw[..take])?;
            body.remaining -= take;
            let mut written = 0;
            for &byte in &raw[..take] {
                if body.after_ff && byte == 0 {
                    body.after_ff = false;
                    continue;
                }
                out[written] = byte;
                written += 1;
                body.after_ff = byte == 0xff;
            }
            if written > 0 {
                return Ok(written);
            }
        }
    }

    fn id3_payload(&mut self, frame: &FrameHeader<'_>, unsynchronized: bool) -> io::Result<()> {
        let end = payload_end(self.source, frame.size)?;
        match frame_body(frame.key, frame.size, frame.encoded) {
            FrameBody::Parse => {
                let mut data = self.bytes(frame.size)?;
                if unsynchronized || frame.unsync {
                    unsync(&mut data);
                }
                self.id3_data(frame.key, &data);
            }
            FrameBody::Skip => {}
        }
        self.source.seek(SeekFrom::Start(end))?;
        Ok(())
    }

    /// Absorbs one frame body; a malformed one leaves earlier frames in place.
    fn id3_data(&mut self, key: &[u8], data: &[u8]) {
        if let Err(error) = self.id3_frame(key, data) {
            tracing::warn!(%error, "skipping malformed ID3 frame");
        }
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
