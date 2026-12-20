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
        time::{Duration, timeout},
        tokio::task::spawn_blocking,
    },
    stream::Stream,
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper,
    bufpool_ext::{TestPools, pools},
    hls_server::startup_codec_ladder,
    kithara,
    test_server::SegmentGateHandle,
};
use kithara_test_utils::{CancelOnDrop, cancel_token, wait_until};
use url::Url;

const STORM_ROUNDS: usize = 10;
const VARIANT_COUNT: usize = 3;
const CAPS: [Option<u64>; VARIANT_COUNT] = [Some(96_000), Some(256_000), None];
const ENCODED_CAPS: [Option<u64>; 4] = [Some(96_000), Some(192_000), Some(512_000), None];
const READ_DEADLINE: Duration = Duration::from_secs(30);

/// Toggling auto/manual ABR and bandwidth caps while the first
/// segment is buffering must not wedge the stream; a subsequent read must
/// still produce bytes.
#[kithara::test(tokio, timeout(Heavy))]
#[case::legacy(false)]
#[case::encoded_ladder(true)]
async fn abr_mode_storm_does_not_wedge_loading(
    cancel_token: CancelToken,
    #[case] encoded_ladder: bool,
) {
    let (helper, url, first_segment_gates) = abr_source(encoded_ladder).await;
    let caps = if encoded_ladder {
        ENCODED_CAPS.as_slice()
    } else {
        CAPS.as_slice()
    };
    let stream = open_stream(&helper, url, cancel_token).await;
    let handle = stream
        .abr_handle()
        .expect("HLS stream must expose an ABR handle");
    assert_eq!(
        handle.variants().len(),
        caps.len(),
        "precondition: the ABR storm requires its declared variants"
    );

    let loading_in_flight = || first_segment_gates.iter().any(|gate| gate.requested() > 0);
    // Every first segment is withheld, so the fetch the storm races against
    // is provably parked before the first switch fires.
    wait_until(
        READ_DEADLINE,
        "a first-segment GET parked at its gate before the ABR storm",
        loading_in_flight,
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));

    for round in 0..STORM_ROUNDS {
        let variant = (round / 2) % caps.len();
        let mode = if round % 2 == 0 {
            AbrMode::manual(variant)
        } else {
            AbrMode::Auto(None)
        };
        handle
            .set_mode(mode)
            .expect("storm variant must exist in the fixture");
        handle.set_max_bandwidth_bps(caps[variant]);
    }
    handle
        .set_mode(AbrMode::Auto(None))
        .expect("return to automatic ABR");
    handle.set_max_bandwidth_bps(None);
    for gate in &first_segment_gates {
        gate.release();
    }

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

async fn abr_source(encoded_ladder: bool) -> (TestServerHelper, Url, Vec<SegmentGateHandle>) {
    const SEGMENTS_PER_VARIANT: usize = 12;
    const BANDWIDTHS: [u64; VARIANT_COUNT] = [64_000, 192_000, 512_000];

    let variants = if encoded_ladder {
        ENCODED_CAPS.len()
    } else {
        VARIANT_COUNT
    };
    let builder = if encoded_ladder {
        startup_codec_ladder()
    } else {
        HlsFixtureBuilder::new()
            .variant_count(VARIANT_COUNT)
            .segments_per_variant(SEGMENTS_PER_VARIANT)
            .variant_bandwidths(BANDWIDTHS.to_vec())
    };
    let helper = TestServerHelper::new().await;
    let source = helper
        .create_hls(builder)
        .await
        .expect("create HLS fixture");
    let gates = (0..variants)
        .map(|variant| helper.register_segment_gate(source.token(), variant, 0))
        .collect();

    (helper, source.master_url(), gates)
}
