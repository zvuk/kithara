use std::{future::Future, sync::mpsc};

use kithara::{
    assets::{AssetStore, FlushHub, FlushPolicy, StorageBackend},
    audio::{AudioConfig, AudioControl},
    hls::{AbrMode, Hls, HlsConfig},
    platform::{
        CancelToken, flash,
        thread::{active_named_thread_count, sleep as thread_sleep},
        time::{Duration, WallInstant},
        tokio::{runtime::Builder, sync::oneshot, task::spawn_blocking},
    },
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
};
use kithara_integration_tests::{
    TestServerHelper,
    bufpool_ext::{TestPools, pools},
    hls_fixture::create_test_downloader,
    hls_server::{packaged_ladder, packaged_ladder_encrypted},
    kithara,
    waits::wait_thread_count_quiesced,
};
use kithara_test_utils::{TestTempDir, temp_dir};
use tracing::info;

use super::consts::{QUIESCE_WATCHDOG, RUNTIME_THREADS};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::native;

fn run_with_bounded_runtime(test: impl Future<Output = ()>) {
    let runtime = Builder::new_multi_thread()
        .worker_threads(RUNTIME_THREADS)
        .max_blocking_threads(RUNTIME_THREADS)
        .thread_keep_alive(QUIESCE_WATCHDOG)
        .enable_all()
        .build()
        .expect("thread-budget runtime");
    runtime.block_on(async {
        {
            let _clock_io = flash::real_io();
            let mut jobs = Vec::new();
            let mut releases = Vec::new();
            for _ in 0..RUNTIME_THREADS {
                let (ready, started) = oneshot::channel();
                let (release, wait) = mpsc::channel();
                jobs.push(spawn_blocking(move || {
                    ready.send(()).expect("report blocking thread ready");
                    wait.recv().expect("release blocking thread");
                }));
                releases.push(release);
                started.await.expect("blocking thread must start");
            }
            for release in releases {
                release.send(()).expect("release warmed blocking thread");
            }
            for job in jobs {
                job.await.expect("blocking warm-up");
            }
            #[cfg(target_os = "macos")]
            spawn_blocking(native::warm_system_executor)
                .await
                .expect("system executor warm-up");
        }
        test.await;
    });
}

fn wait_for_named_threads(target: usize, timeout: Duration) -> usize {
    let deadline = WallInstant::now() + timeout;

    loop {
        let last_count = active_named_thread_count();
        if last_count == target {
            thread_sleep(Duration::from_millis(200));
            let stable_count = active_named_thread_count();
            if stable_count == target {
                return stable_count;
            }
        }

        if WallInstant::now() >= deadline {
            return last_count;
        }

        thread_sleep(Duration::from_millis(100));
    }
}

#[kithara::test(serial, flash(false))]
fn thread_budget_audio_worker_is_one_thread() {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let native = native::ThreadBudget::start();
    let before = active_named_thread_count();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools)
            .cancel(CancelToken::never())
            .build(),
    );
    let after = active_named_thread_count();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    native.observe();

    let delta = after.saturating_sub(before);
    drop(worker);
    assert_eq!(
        wait_for_named_threads(before, Duration::from_secs(30)),
        before,
        "playback worker must return to the named-thread baseline"
    );
    assert_eq!(
        delta, 1,
        "PlayWorker must spawn exactly 1 thread (got delta={delta}, before={before}, after={after})"
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    native.finish(1);
}

#[kithara::test(
    native,
    serial,
    flash(false),
    timeout(Duration::from_secs(15)),
    hang_timeout_secs(3)
)]
fn thread_budget_single_hls_pipeline(temp_dir: TestTempDir) {
    run_with_bounded_runtime(single_hls_pipeline(&temp_dir));
}

async fn single_hls_pipeline(temp_dir: &TestTempDir) {
    let hls = TestServerHelper::new()
        .await
        .create_hls(packaged_ladder())
        .await
        .expect("create packaged ladder");
    let cancel = CancelToken::never();

    let before = active_named_thread_count();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let native = spawn_blocking(native::ThreadBudget::start)
        .await
        .expect("start native sampler");

    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: temp_dir.path().into(),
        })
        .build();
    let hls_config = HlsConfig::for_url(hls.master_url())
        .downloader(create_test_downloader())
        .store(store)
        .pools(pools.clone())
        .cancel(cancel.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .build();
    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config).build();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
    let mut audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .expect("create hls audio");
    audio.preload().expect("preload must succeed");
    let after = active_named_thread_count();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let native = spawn_blocking(move || {
        native.observe();
        native
    })
    .await
    .expect("sample native pipeline threads");
    let delta = after.saturating_sub(before);
    info!(before, after, delta, "single HLS pipeline");

    drop(audio);
    drop(worker);
    cancel.cancel();
    wait_thread_count_quiesced(QUIESCE_WATCHDOG).await;

    assert!(
        delta <= 2,
        "Single pipeline budget: ≤2 kithara threads, got delta={delta} \
         (before={before}, after={after})"
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    spawn_blocking(move || native.finish(2))
        .await
        .expect("native pipeline thread budget");
}

#[kithara::test(
    native,
    serial,
    flash(false),
    timeout(Duration::from_secs(20)),
    hang_timeout_secs(3)
)]
fn thread_budget_three_tracks_shared_worker(temp_dir: TestTempDir) {
    run_with_bounded_runtime(three_tracks_shared_worker(&temp_dir));
}

async fn three_tracks_shared_worker(temp_dir: &TestTempDir) {
    let server = TestServerHelper::new().await;
    let hls = server
        .create_hls(packaged_ladder())
        .await
        .expect("create packaged ladder");
    let drm = server
        .create_hls(packaged_ladder_encrypted())
        .await
        .expect("create encrypted packaged ladder");
    let cancel = CancelToken::never();
    let pools = pools();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let native = spawn_blocking(native::ThreadBudget::start)
        .await
        .expect("start native sampler");
    let shared_worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(CancelToken::never())
            .build(),
    );
    let shared_hub = FlushHub::new(cancel.child(), FlushPolicy::default());

    let before = wait_thread_count_quiesced(QUIESCE_WATCHDOG).await;
    let shared_store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: temp_dir.path().into(),
        })
        .flush_hub(shared_hub.clone())
        .build();

    let hls_config = HlsConfig::for_url(hls.master_url())
        .downloader(create_test_downloader())
        .store(shared_store.clone())
        .pools(pools.clone())
        .cancel(cancel.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .build();
    let config: AudioConfig<Hls<TestPools>> = AudioConfig::for_stream(hls_config).build();
    let mut loader = kithara_integration_tests::mock::LaneLoader::new(&shared_worker)
        .expect("start shared-worker dispatcher");
    let a1 = loader
        .load((config, TrackConfig::default()))
        .await
        .expect("open first shared-worker track");

    let hls_config2 = HlsConfig::for_url(hls.master_url())
        .downloader(create_test_downloader())
        .store(shared_store.clone())
        .pools(pools.clone())
        .cancel(cancel.clone())
        .initial_abr_mode(AbrMode::manual(1))
        .build();
    let config: AudioConfig<Hls<TestPools>> = AudioConfig::for_stream(hls_config2).build();
    let a2 = loader
        .load((config, TrackConfig::default()))
        .await
        .expect("open second shared-worker track");

    let drm_config = HlsConfig::for_url(drm.master_url())
        .downloader(create_test_downloader())
        .store(shared_store)
        .pools(pools)
        .cancel(cancel.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .build();
    let config: AudioConfig<Hls<TestPools>> = AudioConfig::for_stream(drm_config).build();
    let a3 = loader
        .load((config, TrackConfig::default()))
        .await
        .expect("open third shared-worker track");

    let mut audios = [a1, a2, a3];
    for audio in &mut audios {
        audio.preload().expect("preload shared-worker track");
    }
    let after = active_named_thread_count();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let native = spawn_blocking(move || {
        native.observe();
        native
    })
    .await
    .expect("sample native shared-worker threads");
    let delta = after.saturating_sub(before);
    info!(
        before,
        after,
        delta,
        tracks = audios.len(),
        "3 tracks shared worker"
    );

    drop(audios);
    drop(loader);
    cancel.cancel();
    drop(shared_worker);
    drop(shared_hub);
    wait_thread_count_quiesced(QUIESCE_WATCHDOG).await;

    assert_eq!(
        delta, 1,
        "3 tracks with a shared playback worker and a shared flush hub must add exactly 1 \
         kithara thread (the single shared flush-hub worker, started lazily on the first \
         store registration); it must not scale per track. got delta={delta} \
         (before={before}, after={after})"
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    spawn_blocking(move || native.finish(2))
        .await
        .expect("native shared-worker thread budget");
}

#[ignore = "requires isolated process-wide quiescence"]
#[kithara::test(serial)]
fn thread_budget_process_ceiling() {
    let count = wait_for_named_threads(0, Duration::from_secs(30));
    assert_eq!(
        count, 0,
        "Process has {count} active kithara threads with no active pipelines — \
         investigate leaked threads."
    );
}
