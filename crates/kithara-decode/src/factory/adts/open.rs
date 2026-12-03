use std::io::{Read, Seek, SeekFrom};

use kithara_bufpool::HasPool;
use kithara_resampler::ResamplerBackend;
#[cfg(any(apple_backend, feature = "symphonia"))]
use kithara_stream::AudioCodec;
use symphonia_core::formats::FormatOptions;

use super::{
    super::{
        probe::{audio_specific_config, skip_id3_tags},
        reader::open_reader,
    },
    framing::AdtsFraming,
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
    super::super::build::finish(demuxer, codec, config)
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

#[cfg(test)]
mod tests {
    use std::{io::Cursor, sync::atomic::AtomicU64};

    use kithara_platform::{sync::Arc, time::Duration};
    use kithara_resampler::NoResamplerBackend;
    use kithara_test_fixtures::assets::signal_aac_sine440_60s;
    use kithara_test_utils::kithara;

    use super::{audio_specific_config, open_adts};
    use crate::{
        CodecPriming, DecoderConfig,
        demuxer::{DemuxOutcome, DemuxSeekOutcome, Demuxer},
        test_pools::{TestPools, pools},
    };

    #[kithara::test(native, flash(false))]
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
        assert_eq!(
            source_frame % 1024,
            0,
            "seek retains the access-unit sample grid"
        );
    }

    #[kithara::test(native, flash(false))]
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

    #[kithara::test(native, flash(false))]
    #[case::sync([0, 0xf1, 0x50, 0x80, 0, 0, 0])]
    #[case::frequency([0xff, 0xf1, 0x74, 0x80, 0, 0, 0])]
    fn invalid_adts_configuration_is_rejected(#[case] header: [u8; 7]) {
        assert!(audio_specific_config(header).is_err());
    }
    #[kithara::test(native)]
    #[case::zero(0)]
    #[case::retained_prefix(17)]
    fn per_segment_id3_payload_never_becomes_an_adts_access_unit(#[case] origin: u64) {
        let asset = signal_aac_sine440_60s();
        let bytes = asset.bytes();
        let length = (usize::from(bytes[3] & 3) << 11)
            | (usize::from(bytes[4]) << 3)
            | usize::from(bytes[5] >> 5);
        let frame = &bytes[..length];
        let mut encoded = vec![0; usize::try_from(origin).expect("origin")];
        encoded.extend_from_slice(frame);
        let size = u32::try_from(length).expect("frame length");
        encoded.extend_from_slice(&[
            b'I',
            b'D',
            b'3',
            3,
            0,
            0,
            ((size >> 21) & 127) as u8,
            ((size >> 14) & 127) as u8,
            ((size >> 7) & 127) as u8,
            (size & 127) as u8,
        ]);
        encoded.extend_from_slice(frame);
        encoded.extend_from_slice(frame);
        let mut config: DecoderConfig<NoResamplerBackend, TestPools> =
            DecoderConfig::builder().pools(pools()).build();
        let mut source = Cursor::new(encoded);
        source.set_position(origin);
        let (mut demuxer, _) =
            open_adts(Box::new(source), &mut config).expect("tagged ADTS stream");
        for _ in 0..2 {
            assert!(matches!(
                demuxer.next_frame().expect("audio frame"),
                DemuxOutcome::Frame(_)
            ));
        }
        assert!(
            !matches!(
                demuxer.next_frame().expect("end after two audio frames"),
                DemuxOutcome::Frame(_)
            ),
            "AAC-looking metadata bytes are not an audio access unit"
        );
        demuxer
            .seek(Duration::ZERO, CodecPriming::default())
            .expect("seek logical audio origin");
        assert!(matches!(
            demuxer.next_frame().expect("first frame again"),
            DemuxOutcome::Frame(_)
        ));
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
        assert!(matches!(
            demuxer.next_frame().expect("first access unit"),
            DemuxOutcome::Frame(_)
        ));
        let tail = demuxer.next_frame();
        if malformed {
            assert!(
                tail.is_err(),
                "incomplete or invalid data must not become natural EOF"
            );
        } else {
            assert!(
                matches!(tail, Ok(DemuxOutcome::Eof)),
                "a complete final tag permits EOF"
            );
        }
    }
}
