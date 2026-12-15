use std::io::{self, Read, Seek, SeekFrom};

use kithara_bufpool::{ByteBuffer, HasPool, PoolRegion};
use kithara_platform::sync::Arc;
#[cfg(feature = "symphonia")]
use symphonia_core::{common::Limit, meta::MetadataOptions};

use super::containers;
use crate::{
    TrackMetadata,
    consts::{MAX_EMBEDDED_ARTWORK_BYTES, MAX_METADATA_READ_BYTES},
};

#[cfg(feature = "symphonia")]
pub(crate) fn options() -> MetadataOptions {
    MetadataOptions::default()
        .limit_tag_bytes(Limit::Maximum(
            usize::try_from(MAX_METADATA_READ_BYTES)
                .expect("4 MiB metadata budget fits supported 32-bit and 64-bit targets"),
        ))
        .limit_visual_bytes(Limit::Maximum(MAX_EMBEDDED_ARTWORK_BYTES))
}

/// Restores the source even when tags are malformed or the read budget expires.
/// Optional tag failures never turn an otherwise playable source into an error.
pub(crate) fn extract<R: Read + Seek + ?Sized, S: HasPool<u8>>(
    source: &mut R,
    pools: &PoolRegion<S>,
) -> io::Result<TrackMetadata> {
    let origin = source.stream_position()?;
    let mut reader = Reader {
        source,
        pools,
        left: MAX_METADATA_READ_BYTES,
        tags: TrackMetadata::default(),
    };
    if let Err(error) = reader.scan(origin) {
        tracing::warn!(%error, "skipping unavailable or malformed container metadata");
    }
    reader.source.seek(SeekFrom::Start(origin))?;
    Ok(reader.tags)
}

pub(super) struct Reader<'a, R: ?Sized, S> {
    pub(super) source: &'a mut R,
    pub(super) pools: &'a PoolRegion<S>,
    left: u64,
    pub(super) tags: TrackMetadata,
}

impl<R: Read + Seek + ?Sized, S: HasPool<u8>> Reader<'_, R, S> {
    pub(super) fn read(&mut self, out: &mut [u8]) -> io::Result<()> {
        let count = u64::try_from(out.len()).map_err(invalid)?;
        self.left = self
            .left
            .checked_sub(count)
            .ok_or_else(|| invalid("metadata read budget"))?;
        self.source.read_exact(out)
    }

    pub(super) fn bytes(&mut self, size: usize) -> io::Result<ByteBuffer> {
        if u64::try_from(size).map_err(invalid)? > self.left {
            return Err(invalid("metadata read budget"));
        }
        let mut bytes = self.pools.get_with_len::<u8>(size).map_err(invalid)?;
        self.read(&mut bytes)?;
        Ok(bytes)
    }

    fn scan(&mut self, mut origin: u64) -> io::Result<()> {
        loop {
            let mut prefix = [0; 10];
            self.read(&mut prefix)?;
            if prefix.starts_with(b"ID3") {
                let size =
                    kithara_stream::id3v2_tag_len(&prefix).ok_or_else(|| invalid("ID3 size"))?;
                self.id3(&prefix)?;
                origin = origin
                    .checked_add(size)
                    .ok_or_else(|| invalid("ID3 extent"))?;
                self.source.seek(SeekFrom::Start(origin))?;
            } else {
                self.source.seek(SeekFrom::Start(origin))?;
                if prefix.starts_with(b"fLaC") {
                    return self.flac();
                }
                if prefix.starts_with(b"OggS") {
                    return self.ogg();
                }
                if &prefix[4..8] == b"ftyp" {
                    return self.mp4(None, containers::Mp4Scope::Root);
                }
                return Ok(());
            }
        }
    }
}

pub(super) fn payload_end<R: Seek + ?Sized>(source: &mut R, size: usize) -> io::Result<u64> {
    source
        .stream_position()?
        .checked_add(u64::try_from(size).map_err(invalid)?)
        .ok_or_else(|| invalid("metadata extent overflow"))
}

pub(super) fn invalid(detail: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail.to_string())
}

#[derive(Default)]
enum Escape {
    #[default]
    Text,
    Start,
    Csi,
    Osc,
    OscEnd,
}

impl Escape {
    fn feed(&mut self, ch: char) -> bool {
        match self {
            Self::Text => {
                if ch != '\x1b' {
                    return !ch.is_control();
                }
                *self = Self::Start;
            }
            Self::Start => {
                *self = match ch {
                    '[' => Self::Csi,
                    ']' => Self::Osc,
                    _ => Self::Text,
                }
            }
            Self::Csi => {
                if ('@'..='~').contains(&ch) {
                    *self = Self::Text;
                }
            }
            Self::Osc => {
                if ch == '\x07' {
                    *self = Self::Text;
                } else if ch == '\x1b' {
                    *self = Self::OscEnd;
                }
            }
            Self::OscEnd => {
                if ch == '\x07' || ch == '\\' {
                    *self = Self::Text;
                } else if ch != '\x1b' {
                    *self = Self::Osc;
                }
            }
        }
        false
    }
}

pub(super) fn sanitize(text: &str) -> Option<String> {
    let mut escape = Escape::Text;
    let printable: String = text.chars().filter(|ch| escape.feed(*ch)).collect();
    let out = printable
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ");
    (!out.is_empty()).then_some(out)
}

impl TrackMetadata {
    pub(super) fn tag(&mut self, key: &str, value: &str) {
        let Some(value) = sanitize(value) else {
            return;
        };
        let number = || {
            value
                .split_whitespace()
                .next()?
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())
        };
        match key.to_ascii_uppercase().as_str() {
            "TITLE" | "TIT2" | "TT2" => self.title = Some(value),
            "ARTIST" | "TPE1" | "TP1" => self.artist = Some(value),
            "ALBUM" | "TALB" | "TAL" => self.album = Some(value),
            "ALBUMARTIST" | "ALBUM_ARTIST" | "TPE2" | "TP2" => self.album_artist = Some(value),
            "TRACKNUMBER" | "TRCK" | "TRK" => {
                self.track_number = value.split('/').next().and_then(|v| v.trim().parse().ok());
            }
            "BPM" | "TBPM" | "TBP" => self.bpm = number().filter(|v| *v > 0.0),
            "INITIALKEY" | "TKEY" | "TKE" => self.initial_key = Some(value),
            "REPLAYGAIN_TRACK_GAIN" => self.replaygain_track_gain_db = number(),
            "REPLAYGAIN_ALBUM_GAIN" => self.replaygain_album_gain_db = number(),
            _ => {}
        }
    }

    /// Artwork stays owned by the track after parser scratch returns to its pool.
    pub(super) fn picture(&mut self, bytes: &[u8], mime: &str) {
        if bytes.len() > MAX_EMBEDDED_ARTWORK_BYTES {
            oversized(bytes.len());
        } else if let Some(detected_mime) = artwork_mime(bytes) {
            if self.artwork.is_none() {
                self.artwork = Some(Arc::new(bytes.to_vec()));
                self.artwork_mime = Some(detected_mime.to_owned());
            }
        } else {
            tracing::warn!(declared_mime = ?sanitize(mime), "skipping malformed embedded artwork");
        }
    }
}

fn artwork_mime(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        [b'B', b'M', ..] => Some("image/bmp"),
        _ => None,
    }
}

pub(super) fn oversized(bytes: usize) {
    tracing::warn!(
        bytes,
        cap = MAX_EMBEDDED_ARTWORK_BYTES,
        "skipping oversized embedded artwork"
    );
}
