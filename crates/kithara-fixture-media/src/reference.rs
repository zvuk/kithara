//! Persisted native PCM prepared with a declared audio fixture.

use std::{
    io,
    io::{Error, ErrorKind, SeekFrom},
    num::NonZeroU64,
};

/// Header and exact frame count of a persisted [`AudioReference`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioReferenceHeader {
    /// Native samples per second.
    pub sample_rate: u32,
    /// Interleaved channels per frame.
    pub channels: u16,
    /// Exact declared presentation frame count, when the source provides one.
    pub presentation_frames: Option<NonZeroU64>,
    /// Total persisted PCM frames in the payload.
    pub total_frames: u64,
}

/// Prepared native audio and its optional exact presentation extent.
#[derive(Debug, PartialEq)]
pub struct AudioReference {
    /// Interleaved native PCM, including samples outside presentation trimming.
    pub samples: Vec<f32>,
    /// Native samples per second.
    pub sample_rate: u32,
    /// Interleaved channels per frame.
    pub channels: u16,
    /// Exact declared presentation frame count, when the source provides one.
    pub presentation_frames: Option<NonZeroU64>,
}

impl AudioReference {
    const HEADER_BYTES: usize = 24;
    const MAGIC: &[u8; 8] = b"KITHPCM1";

    fn decode_pcm(
        sample_rate: u32,
        channels: u16,
        presentation_frames: Option<NonZeroU64>,
        bytes: &[u8],
    ) -> io::Result<Self> {
        let (samples, remainder) = bytes.as_chunks::<4>();
        if !remainder.is_empty() {
            return Err(invalid("audio reference has a partial sample"));
        }
        let reference = Self {
            sample_rate,
            channels,
            presentation_frames,
            samples: samples
                .iter()
                .map(|sample| f32::from_le_bytes(*sample))
                .collect(),
        };
        reference.validate()?;
        Ok(reference)
    }

    /// Read a prepared reference without invoking a decoder.
    ///
    /// # Errors
    /// Returns an error for an incompatible header or invalid PCM payload.
    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        let (sample_rate, channels, presentation_frames) = Self::parse_header(bytes)?;
        Self::decode_pcm(
            sample_rate,
            channels,
            presentation_frames,
            &bytes[Self::HEADER_BYTES..],
        )
    }

    /// Read a selected frame range of a prepared reference from a seekable reader.
    ///
    /// # Errors
    /// Returns an error for an incompatible header, invalid payload size, out-of-bounds range, or non-finite samples.
    pub fn from_reader_range<R, F>(reader: &mut R, select: F) -> io::Result<Self>
    where
        R: io::Read + io::Seek,
        F: FnOnce(AudioReferenceHeader) -> io::Result<std::ops::Range<u64>>,
    {
        let mut header = [0_u8; Self::HEADER_BYTES];
        reader
            .read_exact(&mut header)
            .map_err(|_| invalid("invalid audio reference header"))?;
        let (sample_rate, channels, presentation_frames) = Self::parse_header(&header)?;
        let header_bytes =
            u64::try_from(Self::HEADER_BYTES).map_err(|_| invalid("header offset overflow"))?;
        let payload_bytes = reader
            .seek(SeekFrom::End(0))?
            .checked_sub(header_bytes)
            .filter(|bytes| *bytes > 0)
            .ok_or_else(|| invalid("reference requires finite complete native PCM frames"))?;
        let frame_bytes = u64::from(channels) * 4;
        if !payload_bytes.is_multiple_of(frame_bytes) {
            return Err(invalid("audio reference has a partial frame"));
        }
        let total_frames = payload_bytes / frame_bytes;
        let range = select(AudioReferenceHeader {
            sample_rate,
            channels,
            presentation_frames,
            total_frames,
        })?;
        let frames = range
            .end
            .checked_sub(range.start)
            .filter(|frames| *frames > 0 && range.end <= total_frames)
            .ok_or_else(|| invalid("audio reference frame range is out of bounds"))?;
        let byte_offset = header_bytes + range.start * frame_bytes;
        let byte_len = frames
            .checked_mul(frame_bytes)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .ok_or_else(|| invalid("audio reference range length overflows usize"))?;
        reader.seek(SeekFrom::Start(byte_offset))?;
        let mut payload = vec![0_u8; byte_len];
        reader
            .read_exact(&mut payload)
            .map_err(|_| invalid("truncated audio reference payload"))?;
        Self::decode_pcm(sample_rate, channels, presentation_frames, &payload)
    }

    fn parse_header(header: &[u8]) -> io::Result<(u32, u16, Option<NonZeroU64>)> {
        let header = header
            .get(..Self::HEADER_BYTES)
            .filter(|header| header.starts_with(Self::MAGIC))
            .ok_or_else(|| invalid("invalid audio reference header"))?;
        let sample_rate = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
        let channels = u16::from_le_bytes([header[12], header[13]]);
        if sample_rate == 0 || channels == 0 {
            return Err(invalid(
                "reference requires positive sample rate and channels",
            ));
        }
        let frames = u64::from_le_bytes(
            header[16..24]
                .try_into()
                .map_err(|_| invalid("invalid audio reference integer"))?,
        );
        let presentation_frames = match (header[14], header[15], frames) {
            (0, 0, 0) => None,
            (1, 0, frames) => Some(
                NonZeroU64::new(frames)
                    .ok_or_else(|| invalid("reference presentation must contain frames"))?,
            ),
            _ => return Err(invalid("invalid audio reference presentation tag")),
        };
        Ok((sample_rate, channels, presentation_frames))
    }

    fn validate(&self) -> io::Result<()> {
        if self.sample_rate == 0
            || self.channels == 0
            || self.samples.is_empty()
            || !self
                .samples
                .len()
                .is_multiple_of(usize::from(self.channels))
            || self.samples.iter().any(|sample| !sample.is_finite())
        {
            return Err(invalid(
                "reference requires finite complete native PCM frames",
            ));
        }
        Ok(())
    }
}

impl TryFrom<&AudioReference> for Vec<u8> {
    type Error = Error;

    /// Serialize a validated reference in the portable fixture format.
    ///
    /// # Errors
    /// Returns an error for an invalid audio spec or PCM payload.
    fn try_from(reference: &AudioReference) -> Result<Self, Self::Error> {
        reference.validate()?;
        let mut bytes =
            Self::with_capacity(AudioReference::HEADER_BYTES + reference.samples.len() * 4);
        bytes.extend_from_slice(AudioReference::MAGIC);
        bytes.extend_from_slice(&reference.sample_rate.to_le_bytes());
        bytes.extend_from_slice(&reference.channels.to_le_bytes());
        bytes.extend_from_slice(&u16::from(reference.presentation_frames.is_some()).to_le_bytes());
        bytes.extend_from_slice(
            &reference
                .presentation_frames
                .map_or(0, NonZeroU64::get)
                .to_le_bytes(),
        );
        for sample in &reference.samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        Ok(bytes)
    }
}

fn invalid(message: &str) -> Error {
    Error::new(ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{AudioReference, NonZeroU64, io};

    fn reference() -> AudioReference {
        AudioReference {
            sample_rate: 44_100,
            channels: 2,
            samples: vec![0.5, -0.5, 0.25, -0.25],
            presentation_frames: NonZeroU64::new(1),
        }
    }

    #[kithara::test]
    fn reference_retains_full_pcm_and_separate_presentation_extent() {
        for frames in [None, NonZeroU64::new(1)] {
            let mut reference = reference();
            reference.presentation_frames = frames;
            let bytes = Vec::try_from(&reference).expect("valid reference");
            assert_eq!(
                AudioReference::from_bytes(&bytes).expect("prepared record"),
                reference
            );
        }
    }

    #[kithara::test]
    fn reference_rejects_malformed_records() {
        let bytes = Vec::try_from(&reference()).expect("valid reference");
        for length in [
            0,
            AudioReference::HEADER_BYTES - 1,
            AudioReference::HEADER_BYTES,
            AudioReference::HEADER_BYTES + 1,
            AudioReference::HEADER_BYTES + 4,
        ] {
            assert!(AudioReference::from_bytes(&bytes[..length]).is_err());
        }
        for (index, value) in [(0, b'?'), (14, 2), (15, 1)] {
            let mut damaged = bytes.clone();
            damaged[index] = value;
            assert!(AudioReference::from_bytes(&damaged).is_err());
        }
        let mut damaged = bytes;
        damaged[AudioReference::HEADER_BYTES..AudioReference::HEADER_BYTES + 4]
            .copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(AudioReference::from_bytes(&damaged).is_err());
    }

    #[kithara::test]
    fn reader_range_reads_exact_frame_slices_and_rejects_bad_ranges() {
        let mut full = reference();
        full.samples.extend([0.125, -0.125, 0.75, -0.75]);
        let bytes = Vec::try_from(&full).expect("valid reference");
        let read = |slice: &[u8], range| {
            AudioReference::from_reader_range(&mut io::Cursor::new(slice), |h| {
                assert_eq!((h.sample_rate, h.channels, h.total_frames), (44_100, 2, 4));
                assert_eq!(h.presentation_frames, NonZeroU64::new(1));
                Ok(range)
            })
        };
        for (range, expected) in [(0..1, 0..2), (1..3, 2..6), (2..4, 4..8), (0..4, 0..8)] {
            let slice = read(&bytes, range).expect("valid slice");
            assert_eq!(slice.samples, full.samples[expected]);
            assert_eq!(slice.presentation_frames, full.presentation_frames);
        }
        for (start, end) in [(2, 2), (3, 2), (2, 5), (4, 5)] {
            assert!(read(&bytes, start..end).is_err());
        }
        assert!(read(&bytes[..bytes.len() - 4], 0..1).is_err());
    }
}
