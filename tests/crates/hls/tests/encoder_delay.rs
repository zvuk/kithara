use std::{io::Cursor, num::NonZeroU32};

use kithara::{
    assets::{AssetStore, StorageBackend},
    decode::{
        Decoder, DecoderBackend, DecoderConfig, DecoderFactory,
        delay::{DelayLevel, EncoderDelays},
    },
    hls::{AbrMode, Hls, HlsConfig},
    platform::{time::Duration, tokio::task::spawn_blocking},
    resampler::NoResamplerBackend,
    stream::{AudioCodec, ConstructionGate, OpenedReader, ReaderControl, Stream},
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper,
    bufpool_ext::{TestPools, pools},
    fixture_protocol::{
        GaplessEncoding, PackagedAudioRequest, PackagedAudioSource, PackagedSignal,
    },
    hls_fixture::create_test_downloader,
};

#[kithara::test(native, tokio, timeout(Duration::from_secs(30)), platform = not(android))]
#[case::declared(true, DecoderBackend::Symphonia)]
#[case::undeclared(false, DecoderBackend::Symphonia)]
#[case::declared_apple(platform = apple, true, DecoderBackend::Apple)]
#[case::undeclared_apple(platform = apple, false, DecoderBackend::Apple)]
async fn encoder_delay_he_v2_ladder_uses_declared_or_measured_content_zero(
    #[case] declared: bool,
    #[case] backend: DecoderBackend,
) {
    let helper = TestServerHelper::new().await;
    let fixture = helper
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(3)
                .segments_per_variant(4)
                .segment_duration_secs(2.0)
                .packaged_audio(PackagedAudioRequest {
                    codec: AudioCodec::AacHeV2,
                    gapless_encoding: if declared {
                        GaplessEncoding::Edts
                    } else {
                        GaplessEncoding::None
                    },
                    bit_rate: Some(64_000),
                    encoder_delay: if declared {
                        NonZeroU32::new(2_112)
                    } else {
                        None
                    },
                    start_frame: None,
                    timescale: Some(48_000),
                    trailing_delay: None,
                    source: PackagedAudioSource::Signal(PackagedSignal::Sweep {
                        start_hz: 700.0,
                        end_hz: 9_000.0,
                    }),
                    variant_overrides: Vec::new(),
                    channels: 2,
                    sample_rate: 48_000,
                })
                .override_variant_codec(2, AudioCodec::Flac),
        )
        .await
        .expect("HE v2 and FLAC ladder");
    let unused = helper.register_segment_gate(fixture.token(), 1, 0);
    let anchor0 = helper.register_segment_gate(fixture.token(), 2, 0);
    let anchor1 = helper.register_segment_gate(fixture.token(), 2, 1);
    unused.release();
    anchor0.release();
    anchor1.release();
    let pools = pools();
    let config = HlsConfig::for_url(fixture.master_url())
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .build(),
        )
        .pools(pools.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .build();
    let stream = Stream::<Hls<TestPools>>::new(config)
        .await
        .expect("HLS source");
    let variants = stream.variant_control().expect("adaptive source");
    let control = ReaderControl::new(stream.cancel_token());
    let gate = ConstructionGate::default();
    gate.arm();
    let active = variants.bind_active_reader(OpenedReader::new(
        Cursor::new(Vec::<u8>::new()),
        stream.len(),
        stream.byte_map(),
        Some(gate),
        control.clone(),
        None,
    ));
    let (delay, origin) = spawn_blocking(move || {
        let _keep_source_alive = stream;
        let open =
            |mut reader: OpenedReader| -> Result<Box<dyn Decoder>, kithara::decode::DecodeError> {
                let config = DecoderConfig::<NoResamplerBackend, _>::builder()
                    .pools(pools.clone())
                    .backend(backend)
                    .maybe_byte_map(reader.byte_map())
                    .maybe_construction_gate(reader.construction_gate())
                    .reader_control(reader.control())
                    .maybe_hooks(reader.take_event_sink())
                    .build();
                DecoderFactory::create_with_probe(reader.into_inner(), None, config)
            };
        let mut playing = open(active).expect("active decoder");
        let record = EncoderDelays::default();
        record
            .resolve(
                &mut *playing,
                0,
                Some(&*variants),
                &control,
                |reader, _info| open(reader),
            )
            .expect("resolve actual ladder");
        let delay = record.get(0).expect("settled track delay");
        let origin = playing.media_origin().expect("content zero");
        assert_eq!(
            playing
                .track_info()
                .gapless
                .expect("resolved trim")
                .leading_frames,
            delay.frames
        );
        (delay, origin)
    })
    .await
    .expect("decoder preparation");
    let expected = if declared { 8_256 } else { 6_144 };
    assert!(
        delay.frames.abs_diff(expected) <= 1,
        "actual encoder delay: {delay:?}"
    );
    assert!((origin.as_nanos() * 48_000 / 1_000_000_000).abs_diff(u128::from(delay.frames)) <= 1);
    assert_eq!(
        delay.level,
        if declared {
            DelayLevel::Declared
        } else {
            DelayLevel::Measured { anchor: 2 }
        }
    );
    assert_eq!(
        unused.requested(),
        0,
        "unselected candidate receives no media request"
    );
    if declared {
        assert_eq!(
            anchor0.requested(),
            0,
            "declared playback must not acquire an anchor"
        );
        assert_eq!(anchor1.requested(), 0);
    } else {
        assert!(anchor0.requested() > 0);
        assert!(
            anchor1.requested() > 0,
            "three-second head spans two media assets"
        );
    }
}
