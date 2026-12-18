use std::io::{self, ErrorKind, Seek, SeekFrom};

use kithara_platform::{sync::Arc, time::Duration as WallDuration};
use kithara_stream::{ByteMap, id3v2_tag_len};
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

use crate::{DecodeError, DecodeResult, probe::audio_specific_config};

pub(crate) fn source_start(layout: Option<&dyn ByteMap>, byte: u64) -> DecodeResult<WallDuration> {
    layout.map_or_else(
        || Ok(WallDuration::ZERO),
        |layout| {
            layout
                .segment_at_byte(byte)
                .map(|segment| segment.decode_time)
                .ok_or(DecodeError::InvalidData {
                    detail: "AAC source has no timeline segment",
                })
        },
    )
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
pub(crate) struct AdtsFraming {
    reader: MediaSourceStream<'static>,
    format: FormatInfo,
    media: MediaInfo,
    tracks: Vec<Track>,
    external_data: ExternalFormatData,
    first_frame: u64,
    #[field(with = with_source, vis = "pub(crate)")]
    segment_source: Option<(Arc<dyn ByteMap>, u64)>,
    first_timestamp: Timestamp,
    next_timestamp: Timestamp,
    pending_payload: Option<usize>,
}

impl AdtsFraming {
    const OUT_OF_RANGE: Error = Error::SeekError(SeekErrorKind::OutOfRange);

    fn next_timestamp(&self) -> Result<Timestamp> {
        self.next_timestamp
            .checked_add(Duration::from(1024_u64))
            .ok_or(Error::DecodeError("ADTS timestamp overflow"))
    }

    pub(crate) fn open(
        stream: MediaSourceStream<'static>,
        start: WallDuration,
        mut options: FormatOptions,
    ) -> Result<Self> {
        let external_data = std::mem::take(&mut options.external_data);
        let reader = AdtsReader::try_new(stream, options)?;
        let format = *reader.format_info();
        let media = *reader.media_info();
        let mut tracks = reader.tracks().to_vec();
        let first_timestamp = Time::try_from_nanos_u128(start.as_nanos())
            .and_then(|time| tracks.first()?.time_base?.calc_timestamp(time))
            .ok_or(Error::DecodeError("ADTS timeline origin overflow"))?;
        for track in &mut tracks {
            track.start_ts = first_timestamp;
        }
        let reader = Box::new(reader).into_inner();
        let first_frame = reader.pos();
        Ok(Self {
            reader,
            format,
            media,
            tracks,
            external_data,
            first_frame,
            segment_source: None,
            first_timestamp,
            next_timestamp: first_timestamp,
            pending_payload: None,
        })
    }

    fn payload_length(&mut self) -> Result<Option<usize>> {
        if let Some(length) = self.pending_payload.take() {
            return Ok(Some(length));
        }
        loop {
            let mut header = [0; 7];
            header[0] = match self.reader.read_u8() {
                Ok(byte) => byte,
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            ReadBytes::read_buf_exact(&mut self.reader, &mut header[1..])
                .map_err(Self::read_error)?;
            if header.starts_with(b"ID3") {
                let mut tag = [0; 10];
                tag[..7].copy_from_slice(&header);
                ReadBytes::read_buf_exact(&mut self.reader, &mut tag[7..])
                    .map_err(Self::read_error)?;
                let length =
                    id3v2_tag_len(&tag).ok_or(Error::DecodeError("invalid ADTS ID3 header"))?;
                self.reader
                    .ignore_bytes(length - 10)
                    .map_err(Self::read_error)?;
                continue;
            }
            audio_specific_config(header)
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

    fn position_for_seek(&mut self, required_ts: Timestamp) -> Result<()> {
        if let Some((map, origin)) = &self.segment_source {
            let base = self.tracks[0].time_base.ok_or(Self::OUT_OF_RANGE)?;
            let next = required_ts
                .checked_add(Duration::from(1_u64))
                .ok_or(Self::OUT_OF_RANGE)?;
            let upper = base.calc_time(next).ok_or(Self::OUT_OF_RANGE)?;
            let exact_edge = base.calc_timestamp(upper) == Some(next);
            let time = crate::symphonia::track::time_to_duration(upper)
                .ok_or(Self::OUT_OF_RANGE)?
                .saturating_sub(WallDuration::from_nanos(u64::from(exact_edge)));
            let segment = map
                .segment_at_time(time)
                .filter(|segment| segment.byte_range.end > *origin)
                .ok_or(Self::OUT_OF_RANGE)?;
            let timestamp = Time::try_from_nanos_u128(segment.decode_time.as_nanos())
                .and_then(|time| base.calc_timestamp(time))
                .ok_or(Self::OUT_OF_RANGE)?;
            if required_ts < timestamp {
                return Err(Self::OUT_OF_RANGE);
            }
            let byte = segment
                .byte_range
                .start
                .saturating_sub(*origin)
                .max(self.first_frame);
            self.reader.seek(SeekFrom::Start(byte))?;
            self.next_timestamp = timestamp;
            self.pending_payload = None;
        } else if required_ts < self.next_timestamp {
            if !self.reader.is_seekable() {
                return Err(Error::SeekError(SeekErrorKind::ForwardOnly));
            }
            self.reader.seek(SeekFrom::Start(self.first_frame))?;
            self.next_timestamp = self.first_timestamp;
            self.pending_payload = None;
        }
        Ok(())
    }

    fn read_error(error: io::Error) -> Error {
        if error.kind() == ErrorKind::UnexpectedEof {
            Error::DecodeError("truncated ADTS frame or ID3 tag")
        } else {
            Error::IoError(error)
        }
    }
}

impl FormatReader for AdtsFraming {
    fn chapters(&self) -> Option<&ChapterGroup> {
        self.external_data.chapters.as_ref()
    }

    fn format_info(&self) -> &FormatInfo {
        &self.format
    }

    fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
    where
        Self: 's,
    {
        self.reader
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
                .ok_or(Self::OUT_OF_RANGE)?,
        };
        if required_ts < self.first_timestamp {
            return Err(Self::OUT_OF_RANGE);
        }
        self.position_for_seek(required_ts)?;
        while self.next_timestamp()? <= required_ts {
            let length = self.payload_length()?.ok_or(Self::OUT_OF_RANGE)?;
            self.reader
                .ignore_bytes(length as u64)
                .map_err(Self::read_error)?;
            self.next_timestamp = self.next_timestamp()?;
        }
        self.pending_payload = Some(self.payload_length()?.ok_or(Self::OUT_OF_RANGE)?);
        Ok(SeekedTo {
            required_ts,
            track_id: 0,
            actual_ts: self.next_timestamp,
        })
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }
}
