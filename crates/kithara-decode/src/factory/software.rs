use std::io::{Seek, SeekFrom};

use kithara_bufpool::{HasPool, PoolRegion, VecKey};
use kithara_platform::sync::Arc;
use kithara_resampler::{NoResamplerBackend, ResamplerBackend};
use kithara_signal::{Sample, SampleRepr};
use kithara_stream::{AudioCodec, ByteMap, ContainerFormat, ReaderControl};

#[cfg(feature = "ape")]
use super::build::create_ape;
use super::{
    build::finish,
    mpeg::build_mpeg_decoder,
    segment::{build_fmp4_segment_decoder, should_use_segment_aware},
};
use crate::{
    Admission, DecodeError, DecodeResult, Decoder, DecoderConfig, DecoderInput, TypedStream,
    demuxer::Demuxer,
    gapless::scoped_probe,
    probe::{ProbeHint, probe_source_hint, resolve_codec_container},
    symphonia::{FileOpen, SymphoniaCodec, SymphoniaConfig, SymphoniaDemuxer, TypedDecoder},
    traits::BoxedSource,
};

impl<T: SampleRepr, S> TypedStream<T, S>
where
    Sample<T>: Send,
    S: HasPool<u8> + HasPool<VecKey<Sample<T>, 8>>,
{
    /// # Errors
    /// Returns a probe, codec or precision error.
    pub fn open<I: DecoderInput + 'static>(
        source: I,
        pools: PoolRegion<S>,
        admission: Admission,
        variant: Option<usize>,
        revision: u64,
        control: ReaderControl,
    ) -> DecodeResult<Self> {
        let mut source: BoxedSource = Box::new(source);
        let hint = probe_source_hint(&mut source, &ProbeHint::default(), &pools)?;
        let (codec, container) = resolve_codec_container(&hint)?;
        let config = DecoderConfig::<NoResamplerBackend, S>::builder()
            .pools(pools)
            .reader_control(control.clone())
            .build();
        let (demuxer, hold) = open_file_demuxer(source, codec, container, &config)?;
        let decoder = TypedDecoder::<T>::new(
            &demuxer.native_params,
            admission,
            demuxer.track_info().gapless,
        )?;
        let stream =
            Self::new(demuxer, decoder, config.pools, control).with_epoch(variant, revision);
        hold.commit();
        Ok(stream)
    }
}

pub(super) fn create<B, S>(
    source: BoxedSource,
    codec: AudioCodec,
    container: Option<ContainerFormat>,
    config: DecoderConfig<B, S>,
) -> DecodeResult<Box<dyn Decoder>>
where
    B: ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    #[cfg(feature = "ape")]
    if codec == AudioCodec::Ape {
        return create_ape(source, config);
    }
    if matches!(
        codec,
        AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2
    ) && matches!(
        container,
        Some(ContainerFormat::Adts | ContainerFormat::MpegTs)
    ) {
        let symphonia_config = SymphoniaConfig::builder().gapless(config.gapless).build();
        let open = |track: &crate::demuxer::TrackInfo| {
            let track = super::adts::track_with_profile(track, codec)?;
            SymphoniaCodec::open_with_config(&track, &symphonia_config)
        };
        return if container == Some(ContainerFormat::MpegTs) {
            super::transport::build_transport_decoder(source, config, open)
        } else {
            super::adts::build_adts_decoder(source, config, open)
        };
    }
    if codec == AudioCodec::Mp3 && container == Some(ContainerFormat::Wav) {
        let gapless = config.gapless;
        let symphonia_config = SymphoniaConfig::builder().gapless(gapless).build();
        return build_mpeg_decoder(source, container, config, |demuxer| {
            SymphoniaCodec::open_with_config(demuxer.track_info(), &symphonia_config)
        });
    }
    if should_use_segment_aware(codec, container, &config)
        && let Some(layout) = config.byte_map.clone()
    {
        return create_segment(source, codec, layout, config);
    }
    create_file_symphonia_universal(source, codec, container, config)
}

fn create_file_symphonia_universal<B, S>(
    source: BoxedSource,
    codec: AudioCodec,
    container: Option<ContainerFormat>,
    config: DecoderConfig<B, S>,
) -> DecodeResult<Box<dyn Decoder>>
where
    B: ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    tracing::debug!(
        ?codec,
        ?container,
        "file-symphonia: dispatching to ComposedDecoder<SymphoniaDemuxer, SymphoniaCodec>"
    );

    let (demuxer, origin_hold) = open_file_demuxer(source, codec, container, &config)?;
    let symphonia_config = SymphoniaConfig::builder().gapless(config.gapless).build();
    let codec_impl = if SymphoniaCodec::supports(codec) {
        SymphoniaCodec::open_with_config(demuxer.track_info(), &symphonia_config)?
    } else {
        SymphoniaCodec::open_native(&demuxer.native_params)?
    };
    let decoder = finish(demuxer, codec_impl, config)?;
    origin_hold.commit();
    Ok(decoder)
}

/// Opens a file through `SymphoniaDemuxer` with the container's encoder trim
/// and MP4 edit-list presentation applied. Every codec that decodes the
/// demuxer's packets shares this, so the decoded timeline does not depend on
/// the codec.
pub(crate) fn open_file_demuxer<B, S>(
    mut source: BoxedSource,
    codec: AudioCodec,
    container: Option<ContainerFormat>,
    config: &DecoderConfig<B, S>,
) -> DecodeResult<(SymphoniaDemuxer, super::origin::OriginHold)>
where
    S: HasPool<u8>,
{
    let entry = source.stream_position()?;
    let origin = if container == Some(ContainerFormat::Wav) {
        entry
    } else {
        0
    };
    let control = config
        .reader_control
        .clone()
        .unwrap_or_else(|| ReaderControl::new(None));
    let (source, origin_hold, probed_gapless, presentations) =
        if container == Some(ContainerFormat::Mp4) {
            let presentations = crate::mp4::probe_presentations(&mut *source, &config.pools)?;
            (
                source,
                super::origin::OriginHold::inactive(),
                None,
                presentations,
            )
        } else {
            let (mut source, origin_hold) =
                super::origin::hold_contract_origin(source, origin, &control);
            let probed_gapless = if config.gapless {
                let probed = scoped_probe(&mut *source, codec, &config.pools);
                source.seek(SeekFrom::Start(origin))?;
                probed?
            } else {
                source.seek(SeekFrom::Start(origin))?;
                None
            };
            (source, origin_hold, probed_gapless, Vec::new())
        };
    if let Some(flag) = origin_hold.restore_flag() {
        control.track_parser_restore(flag);
    }

    let (mut demuxer, _byte_len) = SymphoniaDemuxer::open_file(
        source,
        FileOpen {
            container,
            hint: config.hint.clone(),
            byte_len_handle: config.byte_len_handle.clone(),
            byte_map: config.byte_map.clone(),
            control,
        },
        &config.pools,
    )?;
    if let Some(declared) = probed_gapless {
        demuxer.set_gapless(Some(declared));
    }
    demuxer.set_mp4_presentations(presentations, config.gapless);
    Ok((demuxer, origin_hold))
}

pub(super) fn create_segment<B, S>(
    source: BoxedSource,
    codec: AudioCodec,
    layout: Arc<dyn ByteMap>,
    config: DecoderConfig<B, S>,
) -> DecodeResult<Box<dyn Decoder>>
where
    B: ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    tracing::debug!(
        ?codec,
        "fmp4_segment: dispatching to segment-aware Symphonia path"
    );
    match codec {
        AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2 | AudioCodec::Flac => {
            let symphonia_config = SymphoniaConfig::builder().gapless(config.gapless).build();
            build_fmp4_segment_decoder(source, layout, config, |track| {
                SymphoniaCodec::open_with_config(track, &symphonia_config)
            })
        }
        other => Err(DecodeError::UnsupportedCodec { codec: other }),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::{io::Cursor, num::NonZeroU32};

    #[cfg(feature = "resample-rubato")]
    use kithara_resampler::rubato::RubatoBackend;
    use kithara_signal::AudioSpec;
    use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo};
    use kithara_test_fixtures::{assets, without_xing_frame};
    use kithara_test_utils::kithara;

    #[cfg(feature = "resample-rubato")]
    use crate::DecoderResamplerConfig;
    use crate::{
        DecoderBackend, DecoderConfig, DecoderFactory,
        demuxer::Demuxer,
        test_pools::{TestPools, pools},
    };

    #[kithara::test]
    fn software_factory_estimates_headerless_mp3_duration() {
        let bytes = without_xing_frame(assets::signal_mp3_track_sine440_187s().bytes());
        let config: DecoderConfig<kithara_resampler::NoResamplerBackend, TestPools> =
            DecoderConfig::builder()
                .backend(DecoderBackend::Symphonia)
                .pools(pools())
                .build();
        let mut decoder =
            DecoderFactory::create_with_probe(Cursor::new(bytes), Some("mp3"), config)
                .expect("headerless MP3 opens through the software factory");
        let crate::DecoderDuration::RawLength(duration) = decoder
            .duration()
            .expect("headerless MP3 needs bitrate estimation during reader construction")
        else {
            panic!("standalone MP3 duration must describe a raw span");
        };
        assert!((180.0..190.0).contains(&duration.as_secs_f64()));
        let origin = decoder.spec().duration_for(529).expect("MP3 decoder delay");
        assert_eq!(decoder.media_origin(), Some(origin));
        let crate::DecoderChunkOutcome::Chunk(first) =
            decoder.next_chunk().expect("headerless PCM")
        else {
            panic!("in-memory headerless source produces PCM");
        };
        assert_eq!(first.meta.timestamp, kithara_platform::time::Duration::ZERO);
        assert_eq!(first.meta.frame_offset, 0);
        assert_eq!(first.meta.media_origin, Some(origin));
    }

    #[kithara::test]
    fn file_demuxer_places_mp4_media_by_its_edit_list() {
        let bytes = assets::signal_profile_m4a_aac_44100_2ch().bytes().to_vec();
        let config: DecoderConfig<kithara_resampler::NoResamplerBackend, TestPools> =
            DecoderConfig::builder()
                .backend(DecoderBackend::Symphonia)
                .pools(pools())
                .build();
        let (demuxer, origin_hold) = super::open_file_demuxer(
            Box::new(Cursor::new(bytes)),
            AudioCodec::AacLc,
            Some(ContainerFormat::Mp4),
            &config,
        )
        .expect("the AAC M4A fixture opens through the shared file demuxer");
        origin_hold.commit();

        let rate = NonZeroU32::new(44_100).expect("non-zero rate");
        let priming = AudioSpec::stereo(rate)
            .duration_for(1024)
            .expect("AAC priming duration");
        assert_eq!(demuxer.media_origin(), Some(priming));
        assert!(matches!(
            demuxer.track_info().duration,
            Some(crate::DecoderDuration::MediaEnd(end))
                if end == kithara_platform::time::Duration::from_secs(6)
        ));
    }

    #[kithara::test]
    #[case::mp4_aac(assets::signal_profile_m4a_aac_44100_2ch().bytes(), ContainerFormat::Mp4, AudioCodec::AacLc)]
    #[case::mp4_alac(assets::signal_profile_m4a_alac_44100_2ch_16bit().bytes(), ContainerFormat::Mp4, AudioCodec::Alac)]
    #[case::ogg_vorbis(assets::signal_profile_ogg_vorbis_44100_2ch().bytes(), ContainerFormat::Ogg, AudioCodec::Vorbis)]
    fn container_only_media_info_resolves_codec(
        #[case] bytes: &'static [u8],
        #[case] container: ContainerFormat,
        #[case] expected_codec: AudioCodec,
    ) {
        const NATIVE_RATE: u32 = 44_100;
        let info = MediaInfo::builder().container(container).build();
        let config: DecoderConfig<kithara_resampler::NoResamplerBackend, TestPools> =
            DecoderConfig::builder()
                .backend(DecoderBackend::Symphonia)
                .pools(pools())
                .build();
        let decoder =
            DecoderFactory::create_from_media_info(Cursor::new(bytes.to_vec()), &info, config)
                .expect("container-only media info opens");
        assert_eq!(decoder.codec(), Some(expected_codec));
        assert_eq!(decoder.native_sample_rate().get(), NATIVE_RATE);
    }

    #[kithara::test(feature = "resample-rubato")]
    #[case::mp4_aac(assets::signal_profile_m4a_aac_44100_2ch().bytes(), ContainerFormat::Mp4, AudioCodec::AacLc)]
    #[case::mp4_alac(assets::signal_profile_m4a_alac_44100_2ch_16bit().bytes(), ContainerFormat::Mp4, AudioCodec::Alac)]
    #[case::ogg_vorbis(assets::signal_profile_ogg_vorbis_44100_2ch().bytes(), ContainerFormat::Ogg, AudioCodec::Vorbis)]
    fn container_only_media_info_resolves_codec_after_resampling(
        #[case] bytes: &'static [u8],
        #[case] container: ContainerFormat,
        #[case] expected_codec: AudioCodec,
    ) {
        const NATIVE_RATE: u32 = 44_100;
        const TARGET_RATE: u32 = 48_000;
        let info = MediaInfo::builder().container(container).build();
        let config: DecoderConfig<RubatoBackend, TestPools> = DecoderConfig::builder()
            .backend(DecoderBackend::Symphonia)
            .pools(pools())
            .maybe_resampler(Some(
                DecoderResamplerConfig::builder()
                    .target_sample_rate(NonZeroU32::new(TARGET_RATE).expect("rate"))
                    .backend(RubatoBackend::default())
                    .build(),
            ))
            .build();
        let resampled =
            DecoderFactory::create_from_media_info(Cursor::new(bytes.to_vec()), &info, config)
                .expect("container-only media info opens with resampling");
        assert_eq!(resampled.codec(), Some(expected_codec));
        assert_eq!(resampled.native_sample_rate().get(), NATIVE_RATE);
        assert_eq!(resampled.spec().sample_rate.get(), TARGET_RATE);
    }
}
