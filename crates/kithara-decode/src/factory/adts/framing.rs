use std::io::{self, Seek, SeekFrom};

use kithara_stream::id3v2_tag_len;
use symphonia_codec_aac::AdtsReader;
use symphonia_core::{
    errors::{Error, Result, SeekErrorKind},
    formats::{
        ExternalFormatData, FormatInfo, FormatOptions, FormatReader, MediaInfo, SeekMode, SeekTo,
        SeekedTo, Track,
    },
    io::{MediaSource, MediaSourceStream, ReadBytes},
    meta::{ChapterGroup, Metadata},
    packet::Packet,
    units::{Duration, Time, Timestamp},
};

pub(crate) struct AdtsFraming {
    reader: MediaSourceStream<'static>,
    format: FormatInfo,
    media: MediaInfo,
    tracks: Vec<Track>,
    external_data: ExternalFormatData,
    first_frame: u64,
    first_timestamp: Timestamp,
    next_timestamp: Timestamp,
}

impl AdtsFraming {
    pub(crate) fn open(
        stream: MediaSourceStream<'static>,
        start: kithara_platform::time::Duration,
        mut options: FormatOptions,
    ) -> Result<Self> {
        let external_data = std::mem::take(&mut options.external_data);
        let reader = AdtsReader::try_new(stream, options)?;
        let format = *reader.format_info();
        let media = *reader.media_info();
        let tracks = reader.tracks().to_vec();
        let first_timestamp = Time::try_from_nanos_u128(start.as_nanos())
            .and_then(|time| tracks.first()?.time_base?.calc_timestamp(time))
            .ok_or(Error::DecodeError("ADTS timeline origin overflow"))?;
        let reader = Box::new(reader).into_inner();
        let first_frame = reader.pos();
        Ok(Self {
            reader,
            format,
            media,
            tracks,
            external_data,
            first_frame,
            first_timestamp,
            next_timestamp: first_timestamp,
        })
    }

    fn read_error(error: io::Error) -> Error {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            Error::DecodeError("truncated ADTS frame or ID3 tag")
        } else {
            Error::IoError(error)
        }
    }

    fn payload_length(&mut self) -> Result<Option<usize>> {
        loop {
            let mut header = [0; 7];
            header[0] = match self.reader.read_u8() {
                Ok(byte) => byte,
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            self.reader
                .read_buf_exact(&mut header[1..])
                .map_err(Self::read_error)?;
            if header.starts_with(b"ID3") {
                let mut tag = [0; 10];
                tag[..7].copy_from_slice(&header);
                self.reader
                    .read_buf_exact(&mut tag[7..])
                    .map_err(Self::read_error)?;
                let length =
                    id3v2_tag_len(&tag).ok_or(Error::DecodeError("invalid ADTS ID3 header"))?;
                self.reader
                    .ignore_bytes(length - 10)
                    .map_err(Self::read_error)?;
                continue;
            }
            super::super::probe::audio_specific_config(header)
                .map_err(|_| Error::DecodeError("invalid ADTS access-unit header"))?;
            if header[6] & 3 != 0 {
                return Err(Error::Unsupported("multiple AAC blocks in one ADTS frame"));
            }
            let length = (usize::from(header[3] & 3) << 11)
                | (usize::from(header[4]) << 3)
                | usize::from(header[5] >> 5);
            let header_length = if header[1] & 1 == 0 { 9 } else { 7 };
            if length <= header_length {
                return Err(Error::DecodeError("invalid ADTS access-unit length"));
            }
            self.reader
                .ignore_bytes((header_length - 7) as u64)
                .map_err(Self::read_error)?;
            return Ok(Some(length - header_length));
        }
    }

    fn next_timestamp(&self) -> Result<Timestamp> {
        self.next_timestamp
            .checked_add(Duration::from(1024_u64))
            .ok_or(Error::DecodeError("ADTS timestamp overflow"))
    }
}

impl FormatReader for AdtsFraming {
    fn format_info(&self) -> &FormatInfo {
        &self.format
    }

    fn media_info(&self) -> &MediaInfo {
        &self.media
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.external_data
            .metadata
            .get_or_insert_default()
            .metadata()
    }

    fn chapters(&self) -> Option<&ChapterGroup> {
        self.external_data.chapters.as_ref()
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        let Some(length) = self.payload_length()? else {
            return Ok(None);
        };
        let timestamp = self.next_timestamp;
        let next = self.next_timestamp()?;
        let packet = Packet::new(
            0,
            timestamp,
            Duration::from(1024_u64),
            self.reader
                .read_boxed_slice_exact(length)
                .map_err(Self::read_error)?,
        );
        self.next_timestamp = next;
        Ok(Some(packet))
    }

    fn seek(&mut self, _mode: SeekMode, to: SeekTo) -> Result<SeekedTo> {
        let required_ts = match to {
            SeekTo::Timestamp { ts, .. } => ts,
            SeekTo::Time { time, .. } => self.tracks[0]
                .time_base
                .and_then(|base| base.calc_timestamp(time))
                .ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?,
        };
        if required_ts < self.first_timestamp {
            return Err(Error::SeekError(SeekErrorKind::OutOfRange));
        }
        if required_ts < self.next_timestamp {
            if !self.reader.is_seekable() {
                return Err(Error::SeekError(SeekErrorKind::ForwardOnly));
            }
            self.reader.seek(SeekFrom::Start(self.first_frame))?;
            self.next_timestamp = self.first_timestamp;
        }
        while self.next_timestamp()? <= required_ts {
            let length = self
                .payload_length()?
                .ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?;
            self.reader
                .ignore_bytes(length as u64)
                .map_err(Self::read_error)?;
            self.next_timestamp = self.next_timestamp()?;
        }
        Ok(SeekedTo {
            track_id: 0,
            required_ts,
            actual_ts: self.next_timestamp,
        })
    }

    fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
    where
        Self: 's,
    {
        self.reader
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use kithara_test_fixtures::assets::signal_aac_sine440_60s;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::symphonia::adapter::ReadSeekAdapter;

    #[kithara::test(native)]
    fn retained_segment_keeps_its_global_sample_clock_when_reopened() {
        let source =
            ReadSeekAdapter::new(Cursor::new(signal_aac_sine440_60s().bytes()), None, true);
        let mut reader = AdtsFraming::open(
            MediaSourceStream::from(source),
            kithara_platform::time::Duration::from_secs(2),
            FormatOptions::default(),
        )
        .expect("retained ADTS segment");
        let first = Timestamp::new(88_200);
        for packet in 0..2 {
            assert_eq!(
                reader
                    .next_packet()
                    .expect("access unit")
                    .expect("frame")
                    .pts,
                Timestamp::new(88_200 + packet * 1024)
            );
        }
        let landing = reader
            .seek(
                SeekMode::Accurate,
                SeekTo::Timestamp {
                    ts: first,
                    track_id: 0,
                },
            )
            .expect("seek retained origin");
        assert_eq!(landing.actual_ts, first);
        assert_eq!(
            reader
                .next_packet()
                .expect("access unit")
                .expect("frame")
                .pts,
            first
        );
    }
}
