use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{Router, routing::head};
use kithara_net::NetOptions;
use kithara_platform::{sync::Arc, time::Duration, tokio::task::spawn as tokio_spawn};
use kithara_test_utils::{TestHttpServer, kithara};

use super::core::{MockPeer, test_client_with_options, test_config};
use crate::{Downloader, DownloaderConfig, FetchCmd};

const PORT_STRESS_TIMEOUT_SECS: u64 = 60;

/// Verify that Downloaders sharing a single [`HttpClient`] reuse the same
/// keep-alive pool across **successive** Downloader lifetimes: tracks come and
/// go, ABR `switch_variant` rebuilds Downloaders, and the queue advances.
///
/// Contract:
/// - The caller builds one [`HttpClient`] and hands a clone to every
///   Downloader via [`DownloaderConfig::client`]. `reqwest::Client` is
///   internally `Arc`'d so all clones share one connection pool.
/// - When a Downloader is dropped, its keep-alive connections stay in the
///   shared pool's idle list and are picked up by the next Downloader.
/// - With `WAVES` rounds x `PARALLEL_DLS` parallel Downloaders, the
///   client-observed opened connection count stays close to a small number of
///   waves, independent of total request count.
///
/// A regression that reverts to a per-Downloader client multiplies the opened
/// connection count by `WAVES`, immediately tripping the assertion.
#[kithara::test(tokio, timeout(Duration::from_secs(PORT_STRESS_TIMEOUT_SECS)))]
async fn shared_client_keepalive_bounds_connection_count() {
    const PARALLEL_DLS: usize = 8;
    const WAVES: usize = 25;
    const REQUESTS_PER_DL: usize = 114;
    const MAX_CONCURRENT: usize = 5;
    /// Client-observed opened connections are a churn sentinel. Correct
    /// shared-pool behavior stays close to a few waves; per-Downloader pools
    /// produce `WAVES * PARALLEL_DLS * MAX_CONCURRENT` (about 1000) connections.
    const MAX_CLIENT_CONNECTIONS: usize = PARALLEL_DLS * MAX_CONCURRENT * 5;

    let total_served = Arc::new(AtomicUsize::new(0));
    let total_served_c = Arc::clone(&total_served);

    let app = Router::new().route(
        "/data",
        head(move || {
            total_served_c.fetch_add(1, Ordering::Relaxed);
            async { "" }
        }),
    );

    let server = TestHttpServer::new(app).await;
    let url = server.url("/data");
    let shared_client = test_client_with_options(
        NetOptions::builder()
            .pool_max_idle_per_host(PARALLEL_DLS * MAX_CONCURRENT)
            .build(),
    );

    let mut total_ok = 0;
    let mut all_failures: Vec<String> = Vec::new();
    let mut connection_history: Vec<String> = Vec::with_capacity(WAVES);
    let total_dls = WAVES * PARALLEL_DLS;
    for wave in 0..WAVES {
        let mut tasks = Vec::with_capacity(PARALLEL_DLS);
        for slot in 0..PARALLEL_DLS {
            let url = url.clone();
            let client = shared_client.clone();
            let dl_idx = wave * PARALLEL_DLS + slot;
            tasks.push(tokio_spawn(async move {
                let config = DownloaderConfig {
                    client,
                    max_concurrent: MAX_CONCURRENT,
                    ..test_config()
                };
                let dl = Downloader::new(config);
                let handle = dl.register(Arc::new(MockPeer::new()), None);
                let cmds: Vec<FetchCmd> = (0..REQUESTS_PER_DL)
                    .map(|_| FetchCmd::head(url.clone()).build())
                    .collect();
                let results = handle.batch(cmds).await;
                let failures: Vec<String> = results
                    .iter()
                    .filter_map(|r| r.as_ref().err().map(|e| format!("{e}")))
                    .collect();
                (dl_idx, results.len(), failures)
            }));
        }
        for task in tasks {
            let (dl_idx, count, failures) = task.await.expect("task should not panic");
            total_ok += count - failures.len();
            if !failures.is_empty() {
                all_failures.push(format!(
                    "dl[{dl_idx}]: {}/{count} failed, first: {}",
                    failures.len(),
                    failures[0]
                ));
            }
        }
        connection_history.push(format!(
            "wave {wave}: client_connections={}, served={}, ok={total_ok}",
            shared_client.connection_count(),
            total_served.load(Ordering::SeqCst)
        ));
    }

    let expected = total_dls * REQUESTS_PER_DL;
    let connection_count = shared_client.connection_count();
    assert!(
        all_failures.is_empty(),
        "shared client should not produce HTTP failures: {total_ok}/{expected} ok, \
         {} downloaders had failures (client_connections={connection_count}):\n{}",
        all_failures.len(),
        all_failures.join("\n")
    );
    assert!(
        connection_count <= MAX_CLIENT_CONNECTIONS,
        "shared keep-alive regression: client opened {connection_count} connections \
         for {expected} requests \
         across {WAVES} waves of {PARALLEL_DLS} downloaders \
         (expected <= {MAX_CLIENT_CONNECTIONS}). Successive Downloaders should reuse sockets \
         from the shared pool; this many indicates per-Downloader clients or severe churn. \
         Per-wave opened-connection history:\n{}",
        connection_history.join("\n")
    );
}
