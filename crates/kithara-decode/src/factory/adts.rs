use std::io::{self, ErrorKind, Read, Seek, SeekFrom};

use kithara_bufpool::HasPool;
use kithara_platform::{sync::Arc, time::Duration as WallDuration};
use kithara_resampler::ResamplerBackend;
#[cfg(any(apple_backend, feature = "symphonia"))]
use kithara_stream::AudioCodec;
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
    let (demuxer, extra_data, hold) = open_adts(source, &mut config)?;
    let mut track = crate::demuxer::Demuxer::track_info(&demuxer).clone();
    track.extra_data = extra_data.to_vec();
    let codec = open_codec(&track)?;
    let decoder = super::build::finish(demuxer, codec, config)?;
    hold.commit();
    Ok(decoder)
}

fn open_adts<B, S>(
    mut source: BoxedSource,
    config: &mut DecoderConfig<B, S>,
) -> DecodeResult<(SymphoniaDemuxer, [u8; 2], super::origin::OriginHold)>
where
    B: ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let entry = source.stream_position()?;
    let origin = if config.byte_map.is_some() { entry } else { 0 };
    let control = super::origin::ensure_reader_control(&mut config.reader_control);
    let (mut source, hold) = super::origin::hold_contract_origin(source, origin, &control);
    source.seek(SeekFrom::Start(origin))?;
    let metadata = crate::metadata::extract(&mut *source, &config.pools)?;
    let audio_start = skip_id3_tags(&mut source, origin)?;
    let start_time = source_start(config.byte_map.as_deref(), audio_start)?;
    let mut header = [0; 7];
    source.read_exact(&mut header)?;
    let config_bytes = audio_specific_config(header)?;
    source.seek(SeekFrom::Start(audio_start))?;
    let segment_source = config.byte_map.clone().map(|map| (map, audio_start));
    let demuxer = open_reader(
        source,
        config,
        None,
        metadata,
        hold.restore_flag(),
        |stream| {
            Ok(Box::new(
                AdtsFraming::open(stream, start_time, FormatOptions::default())
                    .map_err(DecodeError::backend)?
                    .with_source(segment_source),
            ))
        },
    )?;
    Ok((demuxer, config_bytes, hold))
}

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

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::{
        assert_matches,
        io::{self, Cursor, Read, Seek, SeekFrom},
        sync::atomic::{AtomicBool, AtomicU64, Ordering},
    };

    use kithara_platform::{sync::Arc, time::Duration};
    use kithara_resampler::NoResamplerBackend;
    use kithara_test_fixtures::assets::signal_aac_sine440_60s;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        CodecPriming, DecoderConfig,
        demuxer::{DemuxOutcome, DemuxSeekOutcome, Demuxer},
        symphonia::adapter::ReadSeekAdapter,
        test_pools::{TestPools, pools},
    };

    #[cfg(feature = "symphonia")]
    fn next_adts_frame(demuxer: &mut SymphoniaDemuxer) -> crate::demuxer::Frame<'_> {
        match demuxer.next_frame().expect("ADTS packet") {
            DemuxOutcome::Frame(frame) => frame,
            outcome => panic!("expected resident ADTS frame: {outcome:?}"),
        }
    }

    #[kithara::test(native)]
    fn leading_id3_tags_reach_the_adts_demuxer_without_consuming_audio() {
        let title = b"\x03ADTS title";
        let mut body = b"TIT2".to_vec();
        body.extend(
            u32::try_from(title.len())
                .expect("title size")
                .to_be_bytes(),
        );
        body.extend([0, 0]);
        body.extend(title);
        let mut bytes = b"ID3\x03\0\0\0\0\0".to_vec();
        bytes.push(u8::try_from(body.len()).expect("small ID3 tag"));
        bytes.extend(body);
        bytes.extend(signal_aac_sine440_60s().bytes());
        let mut config: DecoderConfig<NoResamplerBackend, TestPools> =
            DecoderConfig::builder().pools(pools()).build();
        let (mut demuxer, _, hold) =
            open_adts(Box::new(Cursor::new(bytes)), &mut config).expect("tagged ADTS");
        hold.commit();
        assert_eq!(demuxer.metadata().title.as_deref(), Some("ADTS title"));
        let DemuxOutcome::Frame(frame) = demuxer.next_frame().expect("first access unit") else {
            panic!("expected ADTS audio");
        };
        assert_eq!(frame.pts, Duration::ZERO);
        assert!(!frame.data.is_empty());
    }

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
        let (mut demuxer, asc, hold) = open_adts(source, &mut config).expect("exact ADTS reader");
        hold.commit();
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
        assert_eq!(
            source_frame % 1024,
            0,
            "seek retains the access-unit sample grid"
        );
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
    #[case::truncated_tag(b"ID3\x03\0\0\0\0\0\x64xx".as_slice(), false, true)]
    #[case::partial_tag_header(b"ID3".as_slice(), false, true)]
    #[case::truncated_frame(b"".as_slice(), true, true)]
    #[case::invalid_tag_size(b"ID3\x03\0\0\0\0\0\x80".as_slice(), false, true)]
    #[case::complete_final_tag(b"ID3\x03\0\0\0\0\0\0".as_slice(), false, false)]
    fn adts_incomplete_metadata_or_audio_is_not_natural_eof(
        #[case] suffix: &[u8],
        #[case] partial_frame: bool,
        #[case] malformed: bool,
    ) {
        let asset = signal_aac_sine440_60s();
        let bytes = asset.bytes();
        let length = (usize::from(bytes[3] & 3) << 11)
            | (usize::from(bytes[4]) << 3)
            | usize::from(bytes[5] >> 5);
        let frame = &bytes[..length];
        let mut encoded = frame.to_vec();
        encoded.extend_from_slice(if partial_frame {
            &frame[..length - 1]
        } else {
            suffix
        });
        let mut config: DecoderConfig<NoResamplerBackend, TestPools> =
            DecoderConfig::builder().pools(pools()).build();
        let (mut demuxer, _, hold) =
            open_adts(Box::new(Cursor::new(encoded)), &mut config).expect("ADTS first frame");
        hold.commit();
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
        let source = ReadSeekAdapter::new(Cursor::new(bytes[..length].to_vec()), None, true)
            .expect("source length");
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

    #[cfg(feature = "symphonia")]
    #[kithara::test(native)]
    #[case::native_original(0, false, true, Duration::ZERO, false, 32_000)]
    #[case::native_retained(1, false, true, Duration::ZERO, false, 32_000)]
    #[case::software_original(0, true, true, Duration::ZERO, false, 32_000)]
    #[case::software_retained(1, true, true, Duration::ZERO, false, 32_000)]
    #[case::unmapped_original(0, true, false, Duration::ZERO, false, 32_000)]
    #[case::unmapped_retained(1, true, false, Duration::ZERO, false, 32_000)]
    #[case::long_origin(0, false, true, Duration::from_secs(120), false, 32_000)]
    #[case::endlist(0, false, true, Duration::from_secs(120), true, 32_000)]
    #[case::fractional_origin(0, false, true, Duration::from_secs(120) + Duration::from_nanos(1), false, 32_000)]
    #[case::reopened_origin(0, false, true, Duration::from_secs(2), false, 32_000)]
    #[case::fractional_44k1(1, false, true, Duration::from_nanos(1_973_696_000), false, 44_100)]
    #[case::bin_edge_44k1(1, true, true, Duration::from_nanos(1_973_696_144), false, 44_100)]
    fn live_adts_backward_seek_anchors_in_the_current_window(
        #[case] opened: u32,
        #[case] software: bool,
        #[case] mapped: bool,
        #[case] start: Duration,
        #[case] complete: bool,
        #[case] rate: u32,
    ) {
        use kithara_stream::{PendingReason, ReaderControl, SegmentDescriptor};

        use crate::fmp4::test_layout::{FakeSegmented, LiveWindowSource};
        let at = |n: u32| start + Duration::from_secs_f64(f64::from(n) * 1024.0 / f64::from(rate));
        let tolerance = Duration::from_nanos(if rate == 44_100 { 22_676 } else { 2 });
        let config_byte = if rate == 44_100 { 0x50 } else { 0x54 };
        let priming = CodecPriming::default();
        const SEGMENTS: u32 = 8;
        let tag = b"ID3\x03\0\0\0\0\0\x08\xff\xf1P\x80\x01\x1f\xfc\0";
        let span = u64::try_from(tag.len() + 8).expect("segment span");
        let bytes = (0..u8::try_from(SEGMENTS).expect("segment byte"))
            .flat_map(|index| {
                tag.iter()
                    .copied()
                    .chain([0xff, 0xf1, config_byte, 0x80, 1, 0x1f, 0xfc, index])
            })
            .collect();
        let segments = (0..SEGMENTS)
            .map(|index| {
                SegmentDescriptor::builder()
                    .segment_index(index)
                    .variant_index(0)
                    .byte_range(u64::from(index) * span..u64::from(index + 1) * span)
                    .decode_time(at(index))
                    .duration(at(1) - at(0))
                    .build()
            })
            .collect();
        let layout = Arc::new(FakeSegmented::new(0..0, segments));
        *layout.publication.lock() = (0..SEGMENTS, complete || !mapped);
        let mut cursor = Cursor::new(bytes);
        cursor.set_position(layout.segments[opened as usize].byte_range.start);
        let source: BoxedSource = Box::new(LiveWindowSource {
            inner: cursor,
            layout: layout.clone(),
            status: Ok(PendingReason::Retry),
            withdraw_on_read: false,
        });
        let length = Arc::new(AtomicU64::new(if complete {
            span * u64::from(SEGMENTS)
        } else {
            0
        }));
        let mut demuxer = if software {
            let open = crate::symphonia::FileOpen {
                byte_len_handle: mapped.then_some(length),
                byte_map: mapped.then(|| layout.clone() as Arc<dyn ByteMap>),
                container: Some(kithara_stream::ContainerFormat::Adts),
                hint: None,
                control: ReaderControl::new(None),
            };
            SymphoniaDemuxer::open_file(source, open, &pools())
                .expect("software ADTS")
                .0
        } else {
            let mut config: DecoderConfig<NoResamplerBackend, TestPools> =
                DecoderConfig::builder().pools(pools()).build();
            config.byte_map = Some(layout.clone());
            config.byte_len_handle = Some(length);
            let (demuxer, _, hold) = open_adts(source, &mut config).expect("native ADTS");
            hold.commit();
            demuxer
        };
        if !mapped {
            for index in opened..SEGMENTS {
                assert_eq!(next_adts_frame(&mut demuxer).data, [index.to_le_bytes()[0]]);
            }
            let tail = demuxer.next_frame().expect("finite extent");
            assert_matches!(tail, DemuxOutcome::Eof);
            demuxer
                .seek(Duration::ZERO, priming)
                .expect("rewind retained origin");
            let frame = next_adts_frame(&mut demuxer);
            assert_eq!(frame.data, [opened.to_le_bytes()[0]]);
            return;
        }
        let origin = at(opened);
        assert!(next_adts_frame(&mut demuxer).pts.abs_diff(origin) < tolerance);
        let next = next_adts_frame(&mut demuxer).pts;
        assert!(next.abs_diff(at(opened + 1)) < tolerance);
        if complete {
            assert_matches!(demuxer.duration(), Some(crate::DecoderDuration::RawLength(end)) if end > origin);
        } else {
            assert_eq!(demuxer.duration(), None);
        }
        let landed = demuxer.seek(origin, priming).expect("seek origin");
        assert_matches!(landed, DemuxSeekOutcome::Landed { .. });
        for first in opened + 1..3 {
            demuxer.seek(at(3), priming).expect("seek tail");
            next_adts_frame(&mut demuxer);
            *layout.publication.lock() = (first..SEGMENTS, complete);
            let head = at(first);
            let before = head - Duration::from_millis(1);
            assert!(demuxer.seek(before, priming).is_err());
            assert_matches!(demuxer.seek_with_wait(head, priming, crate::PrepareWait::Wait).expect("seek retained head"), DemuxSeekOutcome::Landed { landed_at, .. } if landed_at.abs_diff(head) < tolerance);
            assert_matches!(demuxer.next_frame().expect("head packet"), DemuxOutcome::Frame(frame) if frame.pts.abs_diff(head) < tolerance && frame.data == [first.to_le_bytes()[0]]);
        }
    }

    struct UnusedCodec;

    impl crate::codec::FrameCodec for UnusedCodec {
        fn decode_frame(
            &mut self,
            _frame: crate::demuxer::Frame<'_>,
            _metadata: crate::demuxer::PacketMetadata,
            _out: &mut kithara_bufpool::SampleBuffer,
        ) -> DecodeResult<crate::codec::DecodedPacket> {
            Err(DecodeError::InvalidData { detail: "unused" })
        }

        fn flush(&mut self) -> DecodeResult<()> {
            Ok(())
        }

        fn spec(&self) -> kithara_signal::AudioSpec {
            kithara_signal::AudioSpec::stereo(std::num::NonZeroU32::new(48_000).expect("rate"))
        }
    }

    struct CancelledSeek {
        inner: Cursor<Vec<u8>>,
        control: kithara_stream::ReaderControl,
        advanced: Arc<AtomicBool>,
        landed: Arc<AtomicU64>,
    }

    impl Read for CancelledSeek {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = self.inner.read(buf)?;
            if self.inner.position() > 0 {
                self.advanced.store(true, Ordering::Release);
            }
            Ok(read)
        }
    }

    impl Seek for CancelledSeek {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            if self.control.is_cancelled() && !self.control.retired_seek() {
                return Err(io::Error::new(
                    ErrorKind::ConnectionAborted,
                    "cancelled seek",
                ));
            }
            let at = self.inner.seek(pos)?;
            self.landed.store(at, Ordering::Release);
            Ok(at)
        }
    }

    impl Drop for CancelledSeek {
        fn drop(&mut self) {
            self.landed.store(self.inner.position(), Ordering::Release);
        }
    }

    #[cfg(any(apple_backend, feature = "symphonia"))]
    #[kithara::test(native)]
    fn he_aac_v2_profile_failure_restores_the_contract_origin() {
        let bytes = include_bytes!("../../tests/decode/fixtures/android-layout-2.aac").to_vec();
        let control = kithara_stream::ReaderControl::new(None);
        let advanced = Arc::new(AtomicBool::new(false));
        let landed = Arc::new(AtomicU64::new(u64::MAX));
        let source = Box::new(CancelledSeek {
            inner: Cursor::new(bytes),
            control: control.clone(),
            advanced: Arc::clone(&advanced),
            landed: Arc::clone(&landed),
        });
        let mut config: DecoderConfig<NoResamplerBackend, TestPools> =
            DecoderConfig::builder().pools(pools()).build();
        config.reader_control = Some(control);
        let opened = build_adts_decoder(source, config, |track| -> DecodeResult<UnusedCodec> {
            let _track = track_with_profile(track, AudioCodec::AacHeV2)?;
            Err(DecodeError::InvalidData {
                detail: "profile accepted",
            })
        });
        assert!(matches!(
            opened,
            Err(DecodeError::InvalidData { detail })
                if detail == "HE-AAC profile conflicts with the ADTS core"
        ));
        assert!(advanced.load(Ordering::Acquire));
        assert_eq!(landed.load(Ordering::Acquire), 0);
    }
}
