use std::io::{self, Read, Seek, SeekFrom};

use kithara_bufpool::HasPool;
use kithara_resampler::ResamplerBackend;
#[cfg(any(apple_backend, feature = "symphonia"))]
use kithara_stream::AudioCodec;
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

use super::{
    probe::{audio_specific_config, skip_id3_tags},
    reader::open_reader,
};
#[cfg(any(apple_backend, android_backend, feature = "symphonia"))]
use crate::demuxer::TrackInfo;
use crate::{
    DecodeError, DecodeResult, DecoderConfig, symphonia::SymphoniaDemuxer, traits::BoxedSource,
};

#[cfg(any(apple_backend, feature = "symphonia"))]
pub(in crate::factory) fn track_with_profile(
    track: &TrackInfo,
    codec: AudioCodec,
) -> DecodeResult<TrackInfo> {
    let mut track = track.clone();
    let object_type = match codec {
        AudioCodec::AacHe => 5_u32,
        AudioCodec::AacHeV2 => 29,
        _ => return Ok(track),
    };
    let [first, second] = track.extra_data.as_slice() else {
        return Err(DecodeError::InvalidData {
            detail: "ADTS profile requires the core configuration",
        });
    };
    if first >> 3 != 2 || (codec == AudioCodec::AacHeV2 && (second >> 3) & 15 != 1) {
        return Err(DecodeError::InvalidData {
            detail: "HE-AAC profile conflicts with the ADTS core",
        });
    }
    let frequency = u32::from(((first & 7) << 1) | (second >> 7));
    let channels = u32::from((second >> 3) & 15);
    let output_rate = track
        .sample_rate
        .checked_mul(2)
        .ok_or(DecodeError::InvalidData {
            detail: "AAC SBR output rate overflow",
        })?;
    let rates = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    let extension_frequency =
        u32::try_from(rates.iter().position(|rate| *rate == output_rate).ok_or(
            DecodeError::InvalidData {
                detail: "unsupported AAC SBR output rate",
            },
        )?)?;
    // ADTS carries the LC core; HLS CODECS supplies the SBR/PS object type.
    let asc = (object_type << 27)
        | (frequency << 23)
        | (channels << 19)
        | (extension_frequency << 15)
        | (2 << 10);
    track.extra_data = asc.to_be_bytes().to_vec();
    track.sample_rate = output_rate;
    track.codec = codec;
    if codec == AudioCodec::AacHeV2 {
        track.channels = 2;
    }
    Ok(track)
}

#[cfg(any(apple_backend, android_backend, feature = "symphonia"))]
pub(in crate::factory) fn build_adts_decoder<B, S, C>(
    source: BoxedSource,
    mut config: DecoderConfig<B, S>,
    open_codec: impl FnOnce(&TrackInfo) -> DecodeResult<C>,
) -> DecodeResult<Box<dyn crate::Decoder>>
where
    B: ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    C: crate::codec::FrameCodec + 'static,
{
    let (demuxer, extra_data) = open_adts(source, &mut config)?;
    let mut track = crate::demuxer::Demuxer::track_info(&demuxer).clone();
    track.extra_data = extra_data.to_vec();
    let codec = open_codec(&track)?;
    super::build::finish(demuxer, codec, config)
}

fn open_adts<B, S>(
    mut source: BoxedSource,
    config: &mut DecoderConfig<B, S>,
) -> DecodeResult<(SymphoniaDemuxer, [u8; 2])>
where
    B: ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let origin = source.stream_position()?;
    let audio_start = skip_id3_tags(&mut source, origin)?;
    let start_time = source_start(config.byte_map.as_deref(), audio_start)?;
    let mut header = [0; 7];
    source.read_exact(&mut header)?;
    let config_bytes = audio_specific_config(header)?;
    source.seek(SeekFrom::Start(audio_start))?;
    let demuxer = open_reader(source, config, None, |stream| {
        Ok(Box::new(
            AdtsFraming::open(stream, start_time, FormatOptions::default())
                .map_err(DecodeError::backend)?,
        ))
    })?;
    Ok((demuxer, config_bytes))
}

pub(crate) fn source_start(
    layout: Option<&dyn kithara_stream::ByteMap>,
    byte: u64,
) -> DecodeResult<kithara_platform::time::Duration> {
    layout.map_or_else(
        || Ok(kithara_platform::time::Duration::ZERO),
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

pub(crate) struct AdtsFraming {
    reader: MediaSourceStream<'static>,
    format: FormatInfo,
    media: MediaInfo,
    tracks: Vec<Track>,
    external_data: ExternalFormatData,
    first_frame: u64,
    first_timestamp: Timestamp,
    next_timestamp: Timestamp,
    pending_payload: Option<usize>,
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
            first_timestamp,
            next_timestamp: first_timestamp,
            pending_payload: None,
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
        if let Some(length) = self.pending_payload.take() {
            return Ok(Some(length));
        }
        loop {
            let mut header = [0; 7];
            header[0] = match self.reader.read_u8() {
                Ok(byte) => byte,
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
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
            self.pending_payload = None;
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
        self.pending_payload = Some(
            self.payload_length()?
                .ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?,
        );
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
    use std::{assert_matches, io::Cursor, sync::atomic::AtomicU64};

    use kithara_platform::{sync::Arc, time::Duration};
    use kithara_resampler::NoResamplerBackend;
    use kithara_stream::ReaderControl;
    use kithara_test_fixtures::assets::signal_aac_sine440_60s;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        CodecPriming, DecoderConfig, PrepareWait,
        demuxer::{DemuxOutcome, DemuxSeekOutcome, Demuxer},
        symphonia::adapter::ReadSeekAdapter,
        test_pools::{TestPools, pools},
    };

    #[kithara::test(native)]
    #[case::known(false)]
    #[case::unknown(true)]
    fn adts_packets_keep_the_core_sample_clock_without_a_published_length(
        #[case] unknown_length: bool,
    ) {
        let source = Box::new(Cursor::new(signal_aac_sine440_60s().bytes()));
        let mut config: DecoderConfig<NoResamplerBackend, TestPools> =
            DecoderConfig::builder().pools(pools()).build();
        if unknown_length {
            config.byte_len_handle = Some(Arc::new(AtomicU64::new(0)));
        }
        let (mut demuxer, asc) = open_adts(source, &mut config).expect("exact ADTS reader");
        let rate = u64::from(demuxer.track_info().sample_rate);
        assert_eq!((asc[0] >> 3) & 0x1f, 2);
        if unknown_length {
            assert!(demuxer.duration().is_none());
        }
        for packet in 0..400 {
            let DemuxOutcome::Frame(frame) = demuxer.next_frame().expect("ADTS access unit") else {
                panic!("resident ADTS input produces an access unit");
            };
            assert!(!frame.data.is_empty());
            let expected = Duration::from_nanos(packet * 1024 * 1_000_000_000 / rate);
            assert!(frame.pts.abs_diff(expected) <= Duration::from_nanos(1));
        }
        let target = Duration::from_secs(1);
        let DemuxSeekOutcome::Landed { landed_at, .. } = demuxer
            .seek(target, CodecPriming::default())
            .expect("ADTS seek")
        else {
            panic!("in-range ADTS seek lands");
        };
        let DemuxOutcome::Frame(frame) = demuxer.next_frame().expect("sought ADTS packet") else {
            panic!("resident ADTS seek produces an access unit");
        };
        assert_eq!(frame.pts, landed_at);
        assert!(frame.pts <= target);
        let source_frame = (frame.pts.as_nanos() * u128::from(rate) + 500_000_000) / 1_000_000_000;
        assert_eq!(source_frame % 1024, 0);
    }

    #[kithara::test(native)]
    #[case::stereo([0xff, 0xf1, 0x50, 0x80, 0, 0, 0], [0x12, 0x10])]
    #[case::program_config([0xff, 0xf1, 0x50, 0, 0, 0, 0], [0x12, 0])]
    fn adts_configuration_preserves_the_encoded_channel_configuration(
        #[case] header: [u8; 7],
        #[case] expected: [u8; 2],
    ) {
        assert_eq!(
            audio_specific_config(header).expect("valid header configuration"),
            expected
        );
    }

    #[kithara::test(native)]
    #[case::sync([0, 0xf1, 0x50, 0x80, 0, 0, 0])]
    #[case::frequency([0xff, 0xf1, 0x74, 0x80, 0, 0, 0])]
    fn invalid_adts_configuration_is_rejected(#[case] header: [u8; 7]) {
        assert!(audio_specific_config(header).is_err());
    }
    #[kithara::test(native)]
    #[case::truncated_tag(0, true)]
    #[case::partial_tag_header(1, true)]
    #[case::truncated_frame(2, true)]
    #[case::invalid_tag_size(3, true)]
    #[case::complete_final_tag(4, false)]
    fn adts_incomplete_metadata_or_audio_is_not_natural_eof(
        #[case] suffix: u8,
        #[case] malformed: bool,
    ) {
        let asset = signal_aac_sine440_60s();
        let bytes = asset.bytes();
        let length = (usize::from(bytes[3] & 3) << 11)
            | (usize::from(bytes[4]) << 3)
            | usize::from(bytes[5] >> 5);
        let frame = &bytes[..length];
        let mut encoded = frame.to_vec();
        match suffix {
            0 => encoded.extend_from_slice(b"ID3\x03\0\0\0\0\0\x64xx"),
            1 => encoded.extend_from_slice(b"ID3"),
            2 => encoded.extend_from_slice(&frame[..length - 1]),
            3 => encoded.extend_from_slice(b"ID3\x03\0\0\0\0\0\x80"),
            4 => encoded.extend_from_slice(b"ID3\x03\0\0\0\0\0\0"),
            _ => panic!("unknown fixture suffix"),
        }
        let mut config: DecoderConfig<NoResamplerBackend, TestPools> =
            DecoderConfig::builder().pools(pools()).build();
        let (mut demuxer, _) =
            open_adts(Box::new(Cursor::new(encoded)), &mut config).expect("ADTS first frame");
        assert_matches!(
            demuxer.next_frame().expect("first access unit"),
            DemuxOutcome::Frame(_)
        );
        let tail = demuxer.next_frame();
        if malformed {
            assert!(tail.is_err());
        } else {
            assert_matches!(tail, Ok(DemuxOutcome::Eof));
        }
    }
    #[kithara::test(native)]
    #[case::last_sample(1023, true)]
    #[case::end(1024, false)]
    #[case::after_end(1025, false)]
    fn adts_seek_requires_a_landing_frame(#[case] target: i64, #[case] valid: bool) {
        let bytes = signal_aac_sine440_60s().bytes();
        let length = (usize::from(bytes[3] & 3) << 11)
            | (usize::from(bytes[4]) << 3)
            | usize::from(bytes[5] >> 5);
        let source = ReadSeekAdapter::new(Cursor::new(bytes[..length].to_vec()), None, true);
        let mut reader = AdtsFraming::open(
            MediaSourceStream::from(source),
            Duration::ZERO,
            FormatOptions::default(),
        )
        .expect("one frame");
        let result = reader.seek(
            SeekMode::Accurate,
            SeekTo::Timestamp {
                ts: Timestamp::new(target),
                track_id: 0,
            },
        );
        if valid {
            assert_eq!(result.expect("last sample").actual_ts, Timestamp::ZERO);
            assert!(reader.next_packet().expect("landing packet").is_some());
        } else {
            assert_matches!(result, Err(Error::SeekError(SeekErrorKind::OutOfRange)));
        }
    }

    #[kithara::test(native)]
    #[case::open(false, 0, 120)]
    #[case::endlist(true, 0, 120)]
    #[case::fractional_head(false, 1, 120)]
    #[case::reopened(false, 0, 2)]
    fn retained_adts_demuxer_seeks_at_window_head(
        #[case] complete: bool,
        #[case] extra_ms: u64,
        #[case] start_secs: u64,
    ) {
        let source = ReadSeekAdapter::new(
            Cursor::new(signal_aac_sine440_60s().bytes()),
            (!complete).then(|| Arc::new(AtomicU64::new(0))),
            true,
        );
        let start = Duration::from_secs(start_secs) + Duration::from_millis(extra_ms);
        let reader = AdtsFraming::open(
            MediaSourceStream::from(source),
            start,
            FormatOptions::default(),
        )
        .expect("retained frame reader");
        let mut demuxer = SymphoniaDemuxer::from_reader_with_layout(
            Box::new(reader),
            None,
            None,
            None,
            ReaderControl::new(None),
        )
        .expect("demuxer");
        let DemuxOutcome::Frame(frame) = demuxer.next_frame().expect("retained first packet")
        else {
            panic!("retained audio");
        };
        assert!(frame.pts.abs_diff(start) < Duration::from_micros(23));
        let start = frame.pts;
        let DemuxOutcome::Frame(next) = demuxer.next_frame().expect("second retained packet")
        else {
            panic!("retained audio");
        };
        assert!(
            next.pts
                .abs_diff(start + Duration::from_secs_f64(1024.0 / 44100.0))
                < Duration::from_nanos(2)
        );
        if complete {
            assert_matches!(demuxer.duration(), Some(crate::DecoderDuration::RawLength(end)) if end > start);
        } else {
            assert_eq!(demuxer.duration(), None);
        }
        assert!(
            demuxer
                .seek_with_wait(
                    start - Duration::from_millis(1),
                    CodecPriming::default(),
                    PrepareWait::Wait
                )
                .is_err()
        );
        for offset in [0, 5] {
            let target = start + Duration::from_millis(offset);
            let result = demuxer
                .seek_with_wait(target, CodecPriming::default(), PrepareWait::Wait)
                .expect("seek retained head");
            assert_matches!(result, DemuxSeekOutcome::Landed { landed_at, .. } if landed_at == start);
            assert_matches!(demuxer.next_frame().expect("landed packet"), DemuxOutcome::Frame(frame) if frame.pts == start);
        }
    }
}
