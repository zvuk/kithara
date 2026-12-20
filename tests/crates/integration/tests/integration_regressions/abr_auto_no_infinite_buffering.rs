#![cfg(not(target_arch = "wasm32"))]
use std::{
    io::{self, Read},
    num::NonZeroUsize,
};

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
use kithara_test_utils::{CancelOnDrop, cancel_token, wait_until};
use url::Url;

const STORM_ROUNDS: usize = 10;
const VARIANT_COUNT: usize = 3;
const FIRST_SEGMENT_DELAY_MS: u64 = 2_000;
const READ_DEADLINE: Duration = Duration::from_secs(30);

#[kithara::test(tokio, timeout(Heavy))]
async fn abr_mode_storm_does_not_wedge_loading(
    cancel_token: CancelToken,
    #[future(awt)] abr_source: (TestServerHelper, Url),
) {
    const CAPS: [Option<u64>; VARIANT_COUNT] = [Some(96_000), Some(256_000), None];

    let (helper, url) = abr_source;
    let stream = open_stream(&helper, url, cancel_token).await;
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

    let bytes = read_with_deadline(stream, READ_DEADLINE)
        .await
        .unwrap_or_else(|error| panic!("read after the ABR storm failed: {error}"));
    assert!(
        bytes > 0,
        "the stream reported end-of-input rather than audio after the ABR storm"
    );
}

async fn open_stream(
    helper: &TestServerHelper,
    url: Url,
    cancel: CancelToken,
) -> Stream<Hls<TestPools>> {
    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .cache_capacity(NonZeroUsize::new(64).expect("nonzero"))
        .build();
    let config = HlsConfig::for_url(url)
        .downloader(helper.modeled_downloader())
        .store(store)
        .pools(pools)
        .cancel(cancel)
        .initial_abr_mode(AbrMode::Auto(None))
        .build();
    Stream::<Hls<TestPools>>::new(config)
        .await
        .expect("create HLS stream")
}

async fn read_with_deadline(
    mut stream: Stream<Hls<TestPools>>,
    budget: Duration,
) -> io::Result<usize> {
    let cancel = stream.cancel_token().expect("HLS stream cancel owner");
    let mut read = spawn_blocking(move || {
        let mut buffer = [0u8; 64 * 1024];
        stream.read(&mut buffer)
    });
    match timeout(budget, &mut read).await {
        Ok(bytes) => bytes.expect("read task panicked"),
        Err(_) => {
            cancel.cancel();
            let _ = read.await.expect("cancelled read task panicked");
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the stream never yielded bytes within {budget:?} - loading is wedged"),
            ))
        }
    }
}

#[kithara::test(tokio, timeout(Long))]
async fn read_deadline_cancels_a_withheld_segment() {
    let helper = TestServerHelper::new().await;
    let fixture = helper
        .create_hls(HlsFixtureBuilder::new().variant_count(1))
        .await
        .expect("create withheld HLS fixture");
    let gate = helper.register_segment_gate(fixture.token(), 0, 0);
    let parent = CancelOnDrop::new();
    let stream = open_stream(&helper, fixture.master_url(), parent.token()).await;
    let cancel = stream.cancel_token().expect("HLS stream cancel owner");
    wait_until(Duration::from_secs(5), "withheld segment request", || {
        gate.requested() > 0
    })
    .await
    .expect("the only variant must request the withheld segment");

    let error = read_with_deadline(stream, Duration::from_millis(100))
        .await
        .expect_err("a withheld first segment cannot yield bytes");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(
        cancel.is_cancelled(),
        "the expired read must stop its source"
    );
    assert!(
        !parent.token().is_cancelled(),
        "read cancellation must remain inside the stream subtree"
    );
    gate.release();
}

#[kithara::fixture]
async fn abr_source() -> (TestServerHelper, Url) {
    const SEGMENTS_PER_VARIANT: usize = 12;
    const BANDWIDTHS: [u64; VARIANT_COUNT] = [64_000, 192_000, 512_000];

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
