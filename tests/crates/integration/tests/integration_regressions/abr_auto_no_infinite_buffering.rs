#![cfg(not(target_arch = "wasm32"))]
use std::{io::Read, num::NonZeroUsize};

use kithara::{
    abr::AbrMode,
    assets::{AssetStore, StorageBackend},
    hls::{Hls, HlsConfig},
    platform::{
        CancelToken,
        time::{Duration, sleep, timeout},
        tokio::task::spawn_blocking,
    },
    stream::Stream,
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper,
    bufpool_ext::{TestPools, pools},
    fixture_protocol::DelayRule,
    kithara,
};
use kithara_test_utils::cancel_token;
use url::Url;

const STORM_ROUNDS: usize = 10;
const VARIANT_COUNT: usize = 3;
const SEGMENTS_PER_VARIANT: usize = 12;
/// First media segment stays pending for this modeled delay so the ABR
/// mode/cap storm lands while the stream is still buffering. The delay is
/// flash-aware through the modeled downloader; it is not a wall readiness
/// wait and must not be confused with the rejected stalled-ABR
/// OutputAvailable readiness candidate.
const FIRST_SEGMENT_DELAY_MS: u64 = 2_000;
const BANDWIDTHS: [u64; VARIANT_COUNT] = [64_000, 192_000, 512_000];
const CAPS: [Option<u64>; VARIANT_COUNT] = [Some(96_000), Some(256_000), None];
const READ_DEADLINE: Duration = Duration::from_secs(30);

/// Toggling auto/manual ABR and bandwidth caps while the first
/// segment is buffering must not wedge the stream; a subsequent read must
/// still produce bytes.
#[kithara::test(tokio, timeout(Duration::from_secs(120)))]
async fn abr_mode_storm_does_not_wedge_loading(
    cancel_token: CancelToken,
    #[future(awt)] abr_source: (TestServerHelper, Url),
) {
    let (helper, url) = abr_source;
    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .cache_capacity(NonZeroUsize::new(64).expect("nonzero"))
        .build();
    let config = HlsConfig::for_url(url)
        .downloader(helper.modeled_downloader())
        .store(store)
        .pools(pools)
        .cancel(cancel_token)
        .initial_abr_mode(AbrMode::Auto(None))
        .build();
    let mut stream = Stream::<Hls<TestPools>>::new(config)
        .await
        .expect("create HLS stream");
    let handle = stream
        .abr_handle()
        .expect("HLS stream must expose an ABR handle");
    assert_eq!(
        handle.variants().len(),
        VARIANT_COUNT,
        "precondition: the ABR storm requires three variants"
    );

    for round in 0..STORM_ROUNDS {
        let variant = round % VARIANT_COUNT;
        let mode = if round % 2 == 0 {
            AbrMode::manual(variant)
        } else {
            AbrMode::Auto(None)
        };
        handle
            .set_mode(mode)
            .expect("storm variant must exist in the fixture");
        handle.set_max_bandwidth_bps(CAPS[variant]);
        sleep(Duration::from_millis(100)).await;
    }
    handle
        .set_mode(AbrMode::Auto(None))
        .expect("return to automatic ABR");
    handle.set_max_bandwidth_bps(None);

    // The storm lands while the stream is still fetching its delayed first
    // segment — the state the report describes. The assertion stays on the
    // reported symptom: a stream that never yields bytes.
    let bytes = timeout(
        READ_DEADLINE,
        spawn_blocking(move || {
            let mut buffer = [0u8; 64 * 1024];
            stream.read(&mut buffer)
        }),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the stream never yielded bytes within {READ_DEADLINE:?} after the \
             ABR mode and bitrate-cap storm — loading is wedged"
        )
    })
    .expect("read task panicked")
    .unwrap_or_else(|error| panic!("read after the ABR storm failed: {error}"));
    assert!(
        bytes > 0,
        "the stream reported end-of-input rather than audio after the ABR storm"
    );
}

#[kithara::fixture]
async fn abr_source() -> (TestServerHelper, Url) {
    let helper = TestServerHelper::new().await;
    let url = helper
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(VARIANT_COUNT)
                .segments_per_variant(SEGMENTS_PER_VARIANT)
                .variant_bandwidths(BANDWIDTHS.to_vec())
                .delay_rules(vec![DelayRule {
                    segment_eq: Some(0),
                    delay_ms: FIRST_SEGMENT_DELAY_MS,
                    ..Default::default()
                }]),
        )
        .await
        .expect("create HLS fixture")
        .master_url();

    (helper, url)
}
