#![cfg(not(target_arch = "wasm32"))]

use std::num::NonZeroU32;

use ::kithara::{
    abr::{AbrMode, VariantIndex},
    assets::{AssetStore, StorageBackend},
    audio::{AudioDecoderConfig, ReadOutcome},
    decode::DecoderBackend,
    platform::{
        time::{Duration, Instant, timeout},
        tokio::task::spawn_blocking,
    },
    play::{Resource, ResourceConfig, ResourceSrc},
    worker::Wake,
};
use kithara_integration_tests::{
    PrivateTestServer,
    bufpool_ext::{TestPools, pools},
    hls_server::{aes128_encryption, startup_codec_ladder},
};
use kithara_test_utils::{TestTempDir, kithara, wait_until_blocking};

const CHANNELS: u16 = 2;
const SEGMENTS: usize = 8;
const TAIL: usize = 2;
const VARIANTS: usize = 4;
const STARTUP_LOAD_DEADLINE: Duration = Duration::from_secs(20);

#[kithara::test(native, tokio, multi_thread, timeout(Heavy))]
#[case::symphonia_plain(platform = not(android), DecoderBackend::Symphonia, false, 44_100)]
#[case::android_plain(platform = android, DecoderBackend::default(), false, 44_100)]
#[case::symphonia_aes(platform = not(android), DecoderBackend::Symphonia, true, 44_100)]
#[case::android_aes(platform = android, DecoderBackend::default(), true, 44_100)]
#[case::symphonia_plain_48k(platform = not(android), DecoderBackend::Symphonia, false, 48_000)]
#[case::android_plain_48k(platform = android, DecoderBackend::default(), false, 48_000)]
#[case::symphonia_aes_48k(platform = not(android), DecoderBackend::Symphonia, true, 48_000)]
#[case::android_aes_48k(platform = android, DecoderBackend::default(), true, 48_000)]
#[case::apple_plain(platform = apple, DecoderBackend::Apple, false, 44_100)]
#[case::apple_aes(platform = apple, DecoderBackend::Apple, true, 44_100)]
#[case::apple_plain_48k(platform = apple, DecoderBackend::Apple, false, 48_000)]
#[case::apple_aes_48k(platform = apple, DecoderBackend::Apple, true, 48_000)]
async fn mixed_auto_resource_decodes_pcm_before_the_tail_arrives(
    #[case] backend: DecoderBackend,
    #[case] encrypted: bool,
    #[case] host_rate: u32,
) {
    let server = PrivateTestServer::start().await;
    let helper = server.helper();
    let builder = startup_codec_ladder();
    let builder = if encrypted {
        builder.encryption(aes128_encryption())
    } else {
        builder
    };
    let source = helper
        .create_hls(builder)
        .await
        .expect("registered mixed-codec ladder");
    let manifest = reqwest::get(source.master_url())
        .await
        .expect("fixture manifest")
        .text()
        .await
        .expect("manifest body");
    assert!(
        manifest.contains("mp4a.40.29") && manifest.contains("\"flac\""),
        "fixture advertises HE-AAC v2 and FLAC"
    );
    let first = reqwest::get(source.segment_url(0, 0))
        .await
        .expect("fixture prefix");
    assert!(first.status().is_success());
    assert!(
        !first.bytes().await.expect("encoded prefix").is_empty(),
        "precondition: container bytes are available"
    );
    let tail: Vec<_> = (0..VARIANTS)
        .flat_map(|variant| {
            let helper = &helper;
            let source = &source;
            (TAIL..SEGMENTS)
                .map(move |segment| helper.register_segment_gate(source.token(), variant, segment))
        })
        .collect();
    let directory = TestTempDir::new();
    assert!(
        std::fs::read_dir(directory.path())
            .expect("empty store directory")
            .next()
            .is_none()
    );
    let pools = pools();
    let config: ResourceConfig<TestPools> =
        ResourceConfig::for_src(ResourceSrc::parse(source.master_url().as_str()).expect("HLS URL"))
            .store(
                AssetStore::builder(pools.clone())
                    .backend(StorageBackend::Disk {
                        root: directory.path().to_path_buf(),
                    })
                    .build(),
            )
            .downloader(helper.modeled_downloader())
            .initial_abr_mode(AbrMode::Auto(None))
            .decoder(AudioDecoderConfig::builder().backend(backend).build())
            .host_sample_rate(NonZeroU32::new(host_rate).expect("host rate"))
            .build();
    let began = Instant::now();
    let opened = timeout(
        STARTUP_LOAD_DEADLINE,
        Resource::open(config, Wake::default(), pools),
    )
    .await;
    let mut resource = match opened {
        Ok(Ok(resource)) => resource,
        other => {
            for gate in &tail {
                gate.release();
            }
            panic!(
                "container prefix is available but the Resource did not reach PCM readiness: {other:?}"
            );
        }
    };
    assert_eq!(resource.src().as_ref(), source.master_url().as_str());
    let abr = resource.abr_handle().expect("real Auto controller");
    assert_eq!(abr.mode(), Some(AbrMode::Auto(None)));
    assert_eq!(abr.variants().len(), VARIANTS);
    assert_eq!(resource.spec().sample_rate.get(), host_rate);
    assert_eq!(resource.spec().channels(), CHANNELS);
    let result = spawn_blocking(move || {
        let mut pcm = Vec::new();
        let mut buffer = [0.0; 16_384];
        let mut previous = Duration::ZERO;
        let mut terminal = None;
        let waiting = wait_until_blocking(
            STARTUP_LOAD_DEADLINE.saturating_sub(began.elapsed()),
            "decoded startup PCM from the available prefix",
            || {
                match resource.read(&mut buffer) {
                    Ok(ReadOutcome::Frames {
                        count, position, ..
                    }) => {
                        assert!(
                            position >= previous,
                            "source time cannot regress during startup"
                        );
                        previous = position;
                        pcm.extend_from_slice(&buffer[..count.get()]);
                    }
                    Ok(ReadOutcome::Pending { .. }) => {}
                    other => terminal = Some(format!("{other:?}")),
                }
                pcm.len() >= usize::try_from(host_rate).expect("rate fits") * usize::from(CHANNELS)
                    || terminal.is_some()
            },
        );
        let remained_auto = abr.mode() == Some(AbrMode::Auto(None));
        (waiting, pcm, previous, terminal, remained_auto)
    })
    .await
    .expect("Resource consumer returns");
    for gate in &tail {
        gate.release();
    }
    let (waiting, pcm, position, terminal, remained_auto) = result;
    waiting.expect("available container bytes must become decoded PCM");
    assert!(
        terminal.is_none(),
        "supported prefix terminated before startup PCM: {terminal:?}"
    );
    assert!(remained_auto, "startup cannot escape through Manual mode");
    assert!(pcm.len() >= usize::try_from(host_rate).expect("rate fits"));
    assert!(position >= Duration::from_millis(500));
    assert!(pcm.iter().all(|sample| sample.is_finite()));
    let nonzero = pcm.iter().filter(|sample| sample.abs() > 1e-6).count();
    assert!(
        nonzero >= pcm.len() / 4,
        "startup PCM is silent: {nonzero}/{}",
        pcm.len()
    );
}

#[kithara::test(native, tokio, multi_thread, timeout(Heavy))]
#[case::symphonia_hq(platform = not(android), DecoderBackend::Symphonia, 2)]
#[case::symphonia_flac(platform = not(android), DecoderBackend::Symphonia, 3)]
#[case::android_hq(platform = android, DecoderBackend::default(), 2)]
#[case::android_flac(platform = android, DecoderBackend::default(), 3)]
#[case::apple_hq(platform = apple, DecoderBackend::Apple, 2)]
#[case::apple_flac(platform = apple, DecoderBackend::Apple, 3)]
async fn mixed_auto_resource_decodes_hq_and_flac_initial_variants(
    #[case] backend: DecoderBackend,
    #[case] initial_variant: usize,
) {
    let server = PrivateTestServer::start().await;
    let helper = server.helper();
    let source = helper
        .create_hls(startup_codec_ladder())
        .await
        .expect("registered mixed-codec ladder");
    let directory = TestTempDir::new();
    let pools = pools();
    let initial_index = VariantIndex::new(initial_variant);
    let initial_mode = AbrMode::Auto(Some(initial_index));
    let config: ResourceConfig<TestPools> =
        ResourceConfig::for_src(ResourceSrc::parse(source.master_url().as_str()).expect("HLS URL"))
            .store(
                AssetStore::builder(pools.clone())
                    .backend(StorageBackend::Disk {
                        root: directory.path().to_path_buf(),
                    })
                    .build(),
            )
            .downloader(helper.modeled_downloader())
            .initial_abr_mode(initial_mode)
            .decoder(AudioDecoderConfig::builder().backend(backend).build())
            .host_sample_rate(NonZeroU32::new(44_100).expect("host rate"))
            .build();
    let began = Instant::now();
    let mut resource = timeout(
        STARTUP_LOAD_DEADLINE,
        Resource::open(config, Wake::default(), pools),
    )
    .await
    .expect("cold-cache HQ/FLAC startup completes within deadline")
    .expect("cold-cache HQ/FLAC resource opens");
    let abr = resource.abr_handle().expect("real Auto controller");
    assert_eq!(abr.mode(), Some(initial_mode));
    assert_eq!(
        abr.current_variant().map(|variant| variant.variant_index),
        Some(initial_index),
        "cold-cache startup must apply the requested HQ/FLAC variant"
    );
    let (waiting, pcm, position, terminal, final_mode, final_variant) = spawn_blocking(move || {
        let mut pcm = Vec::new();
        let mut buffer = [0.0; 16_384];
        let mut position = Duration::ZERO;
        let mut terminal = None;
        let waiting = wait_until_blocking(
            STARTUP_LOAD_DEADLINE.saturating_sub(began.elapsed()),
            "decoded startup PCM for HQ/FLAC initial variant",
            || {
                match resource.read(&mut buffer) {
                    Ok(ReadOutcome::Frames {
                        count,
                        position: current,
                        ..
                    }) => {
                        assert!(
                            current >= position,
                            "source time cannot regress during HQ/FLAC startup"
                        );
                        position = current;
                        pcm.extend_from_slice(&buffer[..count.get()]);
                    }
                    Ok(ReadOutcome::Pending { .. }) => {}
                    other => terminal = Some(format!("{other:?}")),
                }
                pcm.len() >= 44_100 * usize::from(CHANNELS) || terminal.is_some()
            },
        );
        let final_mode = abr.mode();
        let final_variant = abr.current_variant().map(|variant| variant.variant_index);
        (waiting, pcm, position, terminal, final_mode, final_variant)
    })
    .await
    .expect("Resource consumer returns");
    waiting.expect("HQ/FLAC variant must produce decoded PCM");
    assert!(
        terminal.is_none(),
        "HQ/FLAC variant terminated early: {terminal:?}"
    );
    assert!(
        position >= Duration::from_millis(500),
        "HQ/FLAC playback position did not advance with PCM: {position:?}"
    );
    assert_eq!(
        final_mode,
        Some(initial_mode),
        "HQ/FLAC startup cannot escape the requested Auto mode"
    );
    assert!(
        final_variant.is_some_and(|variant| variant.get() < VARIANTS),
        "selected variant must remain valid after PCM is read: {final_variant:?}"
    );
    assert!(pcm.iter().all(|sample| sample.is_finite()));
    let nonzero = pcm.iter().filter(|sample| sample.abs() > 1e-6).count();
    assert!(
        nonzero >= pcm.len() / 4,
        "HQ/FLAC startup PCM is silent: {nonzero}/{}",
        pcm.len()
    );
}
