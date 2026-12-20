#![forbid(unsafe_code)]

use std::error::Error;

use kithara::{
    decode::DecodeError,
    hls::{Hls, HlsConfig},
    net::NetError,
    platform::time::Duration,
    play::{Resource, ResourceConfig, ResourceSrc},
    stream::{SourceError, Stream},
    worker::Wake,
};
use kithara_integration_tests::{
    CreatedHls, TestServerHelper,
    bufpool_ext::{TestPools, pools},
    fixture_protocol::{HlsRouteKind, HttpErrorRule},
    hls_fixture::create_test_downloader,
    hls_server::packaged_ladder_encrypted,
};
use kithara_test_utils::{TestTempDir, temp_dir};

#[kithara::test(
    tokio,
    timeout(Long),
    hang_timeout_secs(1),
    tracing("kithara_hls=debug,kithara_stream=info,warn")
)]
async fn prefetch_403_returns_err_quickly(
    temp_dir: TestTempDir,
    #[future(awt)] denied_key: CreatedHls,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let url = denied_key.master_url();
    let pools = pools();
    let store = crate::stores::disk_store(pools.clone(), temp_dir.path());
    let config = HlsConfig::for_url(url.clone())
        .downloader(create_test_downloader())
        .store(store.clone())
        .pools(pools.clone())
        .build();

    let started = kithara::platform::time::Instant::now();
    let result = kithara::platform::time::timeout(
        Duration::from_secs(1),
        Stream::<Hls<TestPools>>::new(config),
    )
    .await
    .map_err(
        |_| "Stream::<Hls<TestPools>>::new did not return within 1s - silent hang regression",
    )?;
    let elapsed = started.elapsed();

    let Err(err) = result else {
        panic!(
            "Stream::<Hls<TestPools>>::new must fail when key server returns 403; got Ok in {elapsed:?}"
        );
    };
    assert!(
        matches!(err, SourceError::Net(NetError::Status { status, .. }) if status.get() == 403),
        "expected the key server's typed 403, got {err:?}"
    );

    let config: ResourceConfig<TestPools> = ResourceConfig::for_src(ResourceSrc::Url(url))
        .downloader(create_test_downloader())
        .store(store)
        .build();
    let result = kithara::platform::time::timeout(
        Duration::from_secs(1),
        Resource::open(config, Wake::default(), pools),
    )
    .await
    .expect("a permanent key refusal cannot leave Resource waiting for PCM");
    let Err(DecodeError::Io { source }) = result else {
        panic!("Resource must preserve the key refusal before producing PCM: {result:?}");
    };
    assert!(
        matches!(
            source.get_ref().and_then(|error| error.downcast_ref::<SourceError>()),
            Some(SourceError::Net(NetError::Status { status, .. })) if status.get() == 403
        ),
        "the typed terminal source cause survives Resource composition: {source:?}"
    );

    Ok(())
}

#[kithara::fixture]
async fn denied_key() -> CreatedHls {
    TestServerHelper::new()
        .await
        .create_hls(packaged_ladder_encrypted().error_rules(vec![HttpErrorRule {
            kind: HlsRouteKind::Key,
            status: 403,
            body: Some("{\"detail\":\"User not registered\"}".to_string()),
            ..Default::default()
        }]))
        .await
        .expect("create the encrypted packaged ladder")
}
