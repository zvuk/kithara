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
use kithara_events::{EventBus, EventReceiver};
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

type DecoderChanges = Vec<(Option<AudioCodec>, Option<ContainerFormat>)>;
type DecoderConversions = Vec<(ResamplerKind, u32, u32, bool)>;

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

fn decoder_observations(
    decoder: &mut EventReceiver<DecoderEvent>,
) -> (DecoderChanges, DecoderConversions) {
    let events: Vec<_> = std::iter::from_fn(|| decoder.try_recv().ok())
        .map(|envelope| envelope.event)
        .collect();
    let changes = events
        .iter()
        .filter_map(|event| match event {
            DecoderEvent::DecoderChanged {
                codec, container, ..
            } => Some((*codec, *container)),
            _ => None,
        })
        .collect();
    let conversions = events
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
    (changes, conversions)
}

fn playback_observations(playback: &mut EventReceiver<AudioEvent>) -> Vec<(u32, u32, bool)> {
    std::iter::from_fn(|| playback.try_recv().ok())
        .filter_map(|envelope| match envelope.event {
            AudioEvent::PlaybackResamplerConfigured {
                source_sample_rate,
                host_sample_rate,
                active,
                ..
            } => Some((source_sample_rate, host_sample_rate, active)),
            _ => None,
        })
        .collect()
}

fn local_path_snapshot(
    media: MediaInfo,
    host_rate: u32,
    decoder: ResamplerStage,
    playback: ResamplerStage,
) -> SignalPathSnapshot {
    SignalPathSnapshot::from(&PathInputs {
        media,
        transport: TransportOrigin::Local,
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
        decoder_resampler: Some(decoder),
        playback_resampler: Some(playback),
        os_resampler_active: None,
        device: DeviceStage {
            name: None,
            sample_rate_hz: Some(host_rate),
            block_frames: None,
            channels: Some(2),
            layout: None,
            sample_format: None,
            mode: OutputMode::SharedMixer,
        },
        evidence: PathEvidence::default(),
    })
}

fn expected_verdict(same_rate: bool, lossy: bool) -> SignalPathVerdict {
    match (same_rate, lossy) {
        (true, true) => SignalPathVerdict::Altered(vec![AlterationReason::LossyCodec]),
        (true, false) => SignalPathVerdict::Shared,
        (false, true) => SignalPathVerdict::Altered(vec![
            AlterationReason::LossyCodec,
            AlterationReason::SampleRateConversion,
        ]),
        (false, false) => SignalPathVerdict::Altered(vec![AlterationReason::SampleRateConversion]),
    }
}

#[kithara::test(native, tokio, timeout(Long))]
#[case::mp4_aac(
    assets::signal_profile_m4a_aac_44100_2ch()
        .path()
        .expect("AAC M4A fixture"),
    ContainerFormat::Mp4,
    AudioCodec::AacLc,
    true,
    44_100
)]
#[case::mp4_alac(
    assets::signal_profile_m4a_alac_44100_2ch_16bit()
        .path()
        .expect("ALAC M4A fixture"),
    ContainerFormat::Mp4,
    AudioCodec::Alac,
    false,
    44_100
)]
#[case::flac(
    assets::signal_profile_flac_flac_44100_2ch_16bit()
        .path()
        .expect("FLAC fixture"),
    ContainerFormat::Flac,
    AudioCodec::Flac,
    false,
    44_100
)]
#[case::flac_48k(
    assets::signal_profile_flac_flac_48000_2ch_16bit()
        .path()
        .expect("FLAC 48 kHz fixture"),
    ContainerFormat::Flac,
    AudioCodec::Flac,
    false,
    48_000
)]
async fn local_files_publish_resolved_codec_and_native_rate_on_open_and_reinstall(
    #[case] path: PathBuf,
    #[case] expected_container: ContainerFormat,
    #[case] expected_codec: AudioCodec,
    #[case] lossy: bool,
    #[case] native_rate: u32,
) {
    const RATE_44: u32 = 44_100;
    const RATE_48: u32 = 48_000;
    let convert_rate = [RATE_48, RATE_44][usize::from(native_rate == RATE_48)];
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
        .host_sample_rate(NonZeroU32::new(native_rate).expect("host rate"))
        .build();
    let mut audio = Audio::prepare(config, Arc::new(NoopWorkerWake), pools)
        .await
        .expect("prepare local file");
    for rate in [native_rate, convert_rate] {
        audio.set_host_sample_rate(NonZeroU32::new(rate).expect("host rate"));
        let chunk = produced_audio(&mut audio).await;
        audio.finish_deferred();
        assert_eq!(chunk.spec().sample_rate.get(), rate);
        let (changes, conversions) = decoder_observations(&mut decoder);
        assert_eq!(changes, [(Some(expected_codec), Some(expected_container))]);
        assert_eq!(
            conversions,
            [(
                ResamplerKind::Rubato,
                native_rate,
                rate,
                rate == native_rate
            )]
        );
        let stages = playback_observations(&mut playback);
        assert_eq!(stages, [(native_rate, rate, rate != native_rate)]);
        let chunk_rate = chunk.spec().sample_rate.get();
        let host_rate = stages[0].1;
        let snapshot = local_path_snapshot(
            MediaInfo::builder()
                .maybe_codec(changes[0].0)
                .maybe_container(changes[0].1)
                .sample_rate(conversions[0].1)
                .channels(2)
                .build(),
            rate,
            ResamplerStage {
                input_rate_hz: Some(conversions[0].1),
                output_rate_hz: Some(conversions[0].2),
                bypassed: Some(conversions[0].3),
            },
            ResamplerStage {
                input_rate_hz: Some(chunk_rate),
                output_rate_hz: Some(host_rate),
                bypassed: Some(chunk_rate == host_rate),
            },
        );
        assert_eq!(
            snapshot.verdict,
            Some(expected_verdict(rate == native_rate, lossy))
        );
    }
}
