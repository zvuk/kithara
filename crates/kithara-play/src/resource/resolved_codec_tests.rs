#![cfg(all(
    not(target_arch = "wasm32"),
    feature = "symphonia",
    feature = "resample-rubato"
))]

use std::{num::NonZeroU32, path::PathBuf};

use kithara_assets::AssetStore;
use kithara_audio::{
    Audio, AudioConfig, AudioDecoderConfig, AudioEvent, AudioSource, DecoderEvent, Fetch,
    ResamplerKind, RubatoBackend, TrackStep,
};
use kithara_decode::DecoderBackend;
use kithara_events::EventBus;
use kithara_file::{File, FileConfig, FileSrc};
use kithara_platform::{sync::Arc, tokio::task::yield_runnable};
use kithara_signal::AudioChunk;
use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo, Stream, mock::NoopWorkerWake};
use kithara_test_fixtures::assets;
use kithara_test_utils::kithara;

use crate::{
    signal_path::{
        AlterationReason, DeviceStage, OutputMode, PathEvidence, PathInputs, ResamplerStage,
        SignalPathSnapshot, SignalPathVerdict, TransportOrigin,
    },
    test_pools::{TestPools, pools},
};

#[kithara::hang_watchdog]
async fn produced_audio(audio: &mut Audio<Stream<File<TestPools>>>) -> AudioChunk {
    loop {
        hang_tick!();
        let _ = audio.prepare_deferred();
        match audio.step_track() {
            TrackStep::Produced(Fetch::Data { data, .. }) => {
                hang_reset!();
                return data;
            }
            TrackStep::StateChanged => {
                hang_reset!();
            }
            TrackStep::Blocked(_) => {}
            _ => panic!("expected decoded output"),
        }
        audio.finish_deferred();
        yield_runnable().await;
    }
}

#[kithara::test(native, tokio, timeout(Long))]
#[case::mp4_aac(
    assets::signal_profile_m4a_aac_44100_2ch()
        .path()
        .expect("AAC M4A fixture"),
    ContainerFormat::Mp4,
    AudioCodec::AacLc,
    true
)]
#[case::mp4_alac(
    assets::signal_profile_m4a_alac_44100_2ch_16bit()
        .path()
        .expect("ALAC M4A fixture"),
    ContainerFormat::Mp4,
    AudioCodec::Alac,
    false
)]
#[case::flac(
    assets::signal_profile_flac_flac_44100_2ch_16bit()
        .path()
        .expect("FLAC fixture"),
    ContainerFormat::Flac,
    AudioCodec::Flac,
    false
)]
async fn local_files_publish_resolved_codec_and_native_rate_on_open_and_reinstall(
    #[case] path: PathBuf,
    #[case] expected_container: ContainerFormat,
    #[case] expected_codec: AudioCodec,
    #[case] lossy: bool,
) {
    const NATIVE_RATE: u32 = 44_100;
    const TARGET_RATE: u32 = 48_000;
    let pools = pools();
    let bus = EventBus::new(32);
    let mut decoder = bus.subscribe::<DecoderEvent>();
    let mut playback = bus.subscribe::<AudioEvent>();
    let stream = FileConfig::for_src(FileSrc::Local(path))
        .store(AssetStore::builder(pools.clone()).build())
        .events(bus)
        .build();
    let config = AudioConfig::<File<TestPools>, RubatoBackend>::for_stream(stream)
        .decoder(
            AudioDecoderConfig::builder()
                .backend(DecoderBackend::Symphonia)
                .build(),
        )
        .host_sample_rate(NonZeroU32::new(NATIVE_RATE).expect("host rate"))
        .build();
    let mut audio = Audio::prepare(config, Arc::new(NoopWorkerWake), pools)
        .await
        .expect("prepare local file");
    for rate in [NATIVE_RATE, TARGET_RATE] {
        audio.set_host_sample_rate(NonZeroU32::new(rate).expect("host rate"));
        let chunk = produced_audio(&mut audio).await;
        audio.finish_deferred();
        assert_eq!(chunk.spec().sample_rate.get(), rate);
        let decoder_events: Vec<_> = std::iter::from_fn(|| decoder.try_recv().ok())
            .map(|envelope| envelope.event)
            .collect();
        let changes: Vec<_> = decoder_events
            .iter()
            .filter_map(|event| match event {
                DecoderEvent::DecoderChanged {
                    codec, container, ..
                } => Some((*codec, *container)),
                _ => None,
            })
            .collect();
        let conversions: Vec<_> = decoder_events
            .iter()
            .filter_map(|event| match event {
                DecoderEvent::ResamplerConfigured {
                    backend,
                    input_rate,
                    output_rate,
                    bypassed,
                    ..
                } => Some((*backend, *input_rate, *output_rate, *bypassed)),
                _ => None,
            })
            .collect();
        assert_eq!(changes, [(Some(expected_codec), Some(expected_container))]);
        assert_eq!(
            conversions,
            [(
                ResamplerKind::Rubato,
                NATIVE_RATE,
                rate,
                rate == NATIVE_RATE
            )]
        );
        let stages: Vec<_> = std::iter::from_fn(|| playback.try_recv().ok())
            .filter_map(|envelope| match envelope.event {
                AudioEvent::PlaybackResamplerConfigured {
                    source_sample_rate,
                    host_sample_rate,
                    active,
                    ..
                } => Some((source_sample_rate, host_sample_rate, active)),
                _ => None,
            })
            .collect();
        assert_eq!(stages, [(rate, rate, false)]);
        let snapshot = SignalPathSnapshot::from(&PathInputs {
            transport: TransportOrigin::Local,
            media: MediaInfo::builder()
                .maybe_codec(changes[0].0)
                .maybe_container(changes[0].1)
                .sample_rate(conversions[0].1)
                .channels(2)
                .build(),
            source_bit_depth: None,
            source_bitrate_kbps: None,
            source_format: None,
            source_layout: None,
            loudness_trim_db: None,
            speed: 1.0,
            keylock: false,
            stretch_active: false,
            stretch_backend: None,
            eq_active: false,
            fx_active: false,
            limiter_active: false,
            crossfade_active: false,
            decoder_resampler: Some(ResamplerStage {
                input_rate_hz: Some(conversions[0].1),
                output_rate_hz: Some(conversions[0].2),
                bypassed: Some(conversions[0].3),
            }),
            playback_resampler: Some(ResamplerStage {
                input_rate_hz: Some(stages[0].0),
                output_rate_hz: Some(stages[0].1),
                bypassed: Some(!stages[0].2),
            }),
            os_resampler_active: None,
            device: DeviceStage {
                name: None,
                sample_rate_hz: Some(rate),
                block_frames: None,
                channels: Some(2),
                layout: None,
                sample_format: None,
                mode: OutputMode::SharedMixer,
            },
            evidence: PathEvidence::default(),
        });
        let expected = match (rate, lossy) {
            (NATIVE_RATE, true) => Some(SignalPathVerdict::Altered(vec![
                AlterationReason::LossyCodec,
            ])),
            (NATIVE_RATE, false) => Some(SignalPathVerdict::Shared),
            (TARGET_RATE, true) => Some(SignalPathVerdict::Altered(vec![
                AlterationReason::LossyCodec,
                AlterationReason::SampleRateConversion,
            ])),
            (TARGET_RATE, false) => Some(SignalPathVerdict::Altered(vec![
                AlterationReason::SampleRateConversion,
            ])),
            _ => panic!("unexpected host rate"),
        };
        assert_eq!(snapshot.verdict, expected);
    }
}
