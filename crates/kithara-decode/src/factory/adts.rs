use std::io::{Read, Seek, SeekFrom};

use kithara_bufpool::HasPool;
use kithara_resampler::ResamplerBackend;
#[cfg(apple_backend)]
use kithara_stream::AudioCodec;
use symphonia_codec_aac::AdtsReader;
use symphonia_core::{formats::FormatOptions, io::ReadBytes};

use super::{
    probe::{audio_specific_config, skip_id3_tags},
    reader::open_reader,
};
#[cfg(any(apple_backend, android_backend))]
use crate::demuxer::TrackInfo;
use crate::{
    DecodeError, DecodeResult, DecoderConfig, symphonia::SymphoniaDemuxer, traits::BoxedSource,
};

#[cfg(apple_backend)]
pub(super) fn track_with_profile(track: &TrackInfo, codec: AudioCodec) -> DecodeResult<TrackInfo> {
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

#[cfg(any(apple_backend, android_backend))]
pub(super) fn build_adts_decoder<B, S, C>(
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
    let audio_start = skip_id3_tags(&mut source)?;
    let mut header = [0; 7];
    source.read_exact(&mut header)?;
    let config_bytes = audio_specific_config(header)?;
    source.seek(SeekFrom::Start(0))?;
    let demuxer = open_reader(source, config, None, |mut stream| {
        stream
            .ignore_bytes(audio_start)
            .map_err(DecodeError::backend)?;
        Ok(Box::new(
            AdtsReader::try_new(stream, FormatOptions::default()).map_err(DecodeError::backend)?,
        ))
    })?;
    Ok((demuxer, config_bytes))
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
}
