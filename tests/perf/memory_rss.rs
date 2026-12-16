#![expect(
    clippy::cast_precision_loss,
    reason = "RSS values in MB, f64 precision is sufficient"
)]

use hotpath::HotpathGuardBuilder;
use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioRead, AudioReadError, PendingReason, ReadOutcome},
    hls::{Hls, HlsConfig},
    platform::{
        time::{Duration, Instant},
        tokio::task::spawn_blocking,
    },
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
};
use kithara_integration_tests::{
    TestServerHelper, auto,
    bufpool_ext::{TestPools, pools},
    hls_fixture::create_test_downloader,
};
use kithara_test_utils::{TestTempDir, temp_dir};
use tracing::info;
use url::Url;

mod consts {
    use super::Duration;

    pub(super) const MB: usize = 1024 * 1024;
    pub(super) const BUDGET_RUNS: usize = 3;
    pub(super) const READ_FRAMES: usize = 4096;
    /// Upper bound on one drain. Nothing paces the reader, so a healthy drain
    /// ends far below this; it is here so a stalled stream fails the test
    /// instead of hanging it.
    pub(super) const DRAIN_LIMIT: Duration = Duration::from_secs(20);
    /// Share of a drain that counts as warmup. Measured 2026-08-31: RSS climbs
    /// from 43.7 MB to 47.0 MB and then stays flat, so a quarter of the drain
    /// clears the ramp as long as the ladder below is long enough.
    pub(super) const WARMUP_SHARE: usize = 4;
    /// Reads it took RSS to reach its plateau, measured 2026-08-31: 257, or
    /// about 12 s of audio. The ramp is a fixed startup cost - pools, decoder,
    /// first prefetch - and does not grow with the stream, so the warmup share
    /// has to clear it or warmup gets read off the ramp and every drain looks
    /// like a leak.
    pub(super) const SETTLE_READS: usize = 257;
    pub(super) const RSS_BUDGET_MB: usize = 30;
    pub(super) const LEAK_TOLERANCE_MB: usize = 5;
}

#[cfg(target_os = "linux")]
mod platform {
    pub(super) const RSS_SOURCE: &str = "proc-smaps-rollup";

    pub(super) fn physical_memory() -> Option<usize> {
        std::fs::read_to_string("/proc/self/smaps_rollup")
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("Rss:"))?
            .split_ascii_whitespace()
            .next()?
            .parse::<usize>()
            .ok()?
            .checked_mul(1024)
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use memory_stats::memory_stats;

    pub(super) const RSS_SOURCE: &str = "memory-stats-physical-mem";

    pub(super) fn physical_memory() -> Option<usize> {
        memory_stats().map(|stats| stats.physical_mem)
    }
}

/// Why a drain stopped.
///
/// Only [`Self::Eof`] leaves a complete measurement behind. Other endings
/// truncate it, and a truncated drain cannot say whether RSS settled.
enum DrainEnd {
    Eof,
    Failed(AudioReadError),
    Deadline,
    Unready {
        reason: PendingReason,
        position: Duration,
    },
}

/// RSS along one read of a stream to its end, and how that read finished.
struct Drain {
    samples: Vec<usize>,
    end: DrainEnd,
    elapsed: Duration,
}

impl Drain {
    /// RSS samples of a drain that reached the end of the stream.
    ///
    /// Panics on any other ending. A drain that stops early still produces
    /// numbers, and those numbers agree with any budget, so scoring one would
    /// leave the assertions below unable to fail.
    fn complete_samples(&self) -> &[usize] {
        match &self.end {
            DrainEnd::Eof => {}
            DrainEnd::Failed(error) => panic!(
                "drain failed after {:?} and {} reads: {error}",
                self.elapsed,
                self.samples.len(),
            ),
            DrainEnd::Unready { reason, position } => panic!(
                "drain requires blocking PCM reads: {reason:?} at {position:?} after {} reads",
                self.samples.len(),
            ),
            DrainEnd::Deadline => panic!(
                "drain reached its deadline after {:?} and {} reads",
                self.elapsed,
                self.samples.len(),
            ),
        }
        assert!(
            self.samples.len() / consts::WARMUP_SHARE > consts::SETTLE_READS,
            "drain produced {} reads, so its warmup share is {} and RSS needs {} \
             to settle - warmup would be read off the ramp",
            self.samples.len(),
            self.samples.len() / consts::WARMUP_SHARE,
            consts::SETTLE_READS,
        );
        &self.samples
    }
}

/// Serves the build-cached production ladder and hands back its master URL.
///
/// The shape is the production one - three AAC-LC variants under a FLAC one -
/// so `auto` is offered the same codec boundary to cross that it is offered in
/// production, and a codec switch reallocates decoder state. Only the length is
/// ours.
fn ladder_url(server: &TestServerHelper) -> Url {
    server.asset("hls-rss/master.m3u8")
}

/// Reads `audio` to the end of the stream, sampling RSS after every read that
/// delivered frames.
///
/// The fixture must wait for producer PCM rather than return `Pending`: polling
/// an empty worker-backed reader competes with the producer and measures the
/// polling/diagnostic workload. Sample every successful read through natural EOF;
/// keep the existing total deadline and reject a nonblocking fixture immediately.
fn drain_sampling_rss<A: AudioRead>(audio: &mut A) -> Drain {
    let mut buf = vec![0f32; consts::READ_FRAMES];
    let mut samples = Vec::new();
    let start = Instant::now();

    let end = loop {
        if start.elapsed() >= consts::DRAIN_LIMIT {
            break DrainEnd::Deadline;
        }
        match audio.read(&mut buf) {
            Ok(ReadOutcome::Eof { .. }) => break DrainEnd::Eof,
            Ok(ReadOutcome::Frames { .. }) => {}
            Ok(ReadOutcome::Pending { reason, position }) => {
                break DrainEnd::Unready { reason, position };
            }
            Err(error) => break DrainEnd::Failed(error),
        }
        if let Some(rss) = platform::physical_memory() {
            samples.push(rss);
        }
    };

    Drain {
        samples,
        end,
        elapsed: start.elapsed(),
    }
}

/// Multi-run RSS measurement: peak RSS delta must stay within budget.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Duration::from_secs(90)),
    hang_timeout_secs(5)
)]
async fn test_hls_playback_rss_within_budget(
    temp_dir: TestTempDir,
    #[future(awt)] rss_source: (TestServerHelper, Url),
) {
    let _guard = HotpathGuardBuilder::new("rss_budget").build();
    let mut run_deltas = Vec::with_capacity(consts::BUDGET_RUNS);
    let (_server, url) = rss_source;

    for run in 0..consts::BUDGET_RUNS {
        let baseline_rss = platform::physical_memory().expect("RSS measurement unsupported");

        let pools = pools();
        let store = AssetStore::builder(pools.clone())
            .backend(StorageBackend::Disk {
                root: temp_dir.path().into(),
            })
            .build();
        let hls_config = HlsConfig::for_url(url.clone())
            .downloader(create_test_downloader())
            .store(store)
            .pools(pools.clone())
            .initial_abr_mode(auto(0))
            .build();
        let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config).build();
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
        let audio =
            kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
                .await
                .expect("audio creation");
        let mut audio = kithara_integration_tests::mock::with_blocking_reads(audio);

        let drain = spawn_blocking(move || drain_sampling_rss(&mut audio))
            .await
            .expect("spawn_blocking");

        let samples = drain.complete_samples();
        let peak_rss = samples
            .iter()
            .copied()
            .max()
            .expect("a complete drain has samples");
        let delta = peak_rss.saturating_sub(baseline_rss);
        run_deltas.push(delta);

        info!(
            "Run {run}: baseline={:.1}MB peak={:.1}MB delta={:.1}MB reads={} elapsed={:?}",
            baseline_rss as f64 / consts::MB as f64,
            peak_rss as f64 / consts::MB as f64,
            delta as f64 / consts::MB as f64,
            samples.len(),
            drain.elapsed,
        );
    }

    let min_delta = run_deltas.iter().copied().min().unwrap_or(0);
    let max_delta = run_deltas.iter().copied().max().unwrap_or(0);
    let mean_delta = run_deltas.iter().sum::<usize>() / run_deltas.len();

    info!(
        "RSS deltas (os={} arch={} source={}): min={:.1}MB mean={:.1}MB max={:.1}MB budget={}MB",
        std::env::consts::OS,
        std::env::consts::ARCH,
        platform::RSS_SOURCE,
        min_delta as f64 / consts::MB as f64,
        mean_delta as f64 / consts::MB as f64,
        max_delta as f64 / consts::MB as f64,
        consts::RSS_BUDGET_MB
    );

    assert!(
        max_delta < consts::RSS_BUDGET_MB * consts::MB,
        "RSS exceeded budget: max delta {:.1}MB > {}MB",
        max_delta as f64 / consts::MB as f64,
        consts::RSS_BUDGET_MB
    );
}

/// RSS should stabilize after warmup — no sustained growth.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Duration::from_secs(30)),
    hang_timeout_secs(5)
)]
async fn test_hls_playback_no_rss_leak(
    temp_dir: TestTempDir,
    #[future(awt)] rss_source: (TestServerHelper, Url),
) {
    let _guard = HotpathGuardBuilder::new("rss_leak").build();
    let (_server, url) = rss_source;

    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: temp_dir.path().into(),
        })
        .build();
    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(store)
        .pools(pools.clone())
        .initial_abr_mode(auto(0))
        .build();
    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config).build();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .expect("audio creation");
    let mut audio = kithara_integration_tests::mock::with_blocking_reads(audio);

    let drain = spawn_blocking(move || drain_sampling_rss(&mut audio))
        .await
        .expect("spawn_blocking");

    let samples = drain.complete_samples();
    let warmup_reads = samples.len() / consts::WARMUP_SHARE;
    let warmup_rss = samples[..warmup_reads]
        .iter()
        .copied()
        .max()
        .expect("a complete drain has a warmup share");
    let final_rss = *samples.last().expect("a complete drain has samples");
    let growth = final_rss.saturating_sub(warmup_rss);

    info!(
        "Leak test (os={} arch={} source={}): warmup={:.1}MB final={:.1}MB growth={:.1}MB tolerance={}MB \
         reads={} warmup_reads={warmup_reads}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        platform::RSS_SOURCE,
        warmup_rss as f64 / consts::MB as f64,
        final_rss as f64 / consts::MB as f64,
        growth as f64 / consts::MB as f64,
        consts::LEAK_TOLERANCE_MB,
        samples.len(),
    );

    assert!(
        growth < consts::LEAK_TOLERANCE_MB * consts::MB,
        "RSS grew after warmup: {:.1}MB > {}MB (warmup={:.1}MB final={:.1}MB)",
        growth as f64 / consts::MB as f64,
        consts::LEAK_TOLERANCE_MB,
        warmup_rss as f64 / consts::MB as f64,
        final_rss as f64 / consts::MB as f64,
    );
}

#[kithara::fixture]
async fn rss_source() -> (TestServerHelper, Url) {
    let server = TestServerHelper::new().await;
    let url = ladder_url(&server);
    (server, url)
}

/// A nonblocking fixture fails before it can spin or produce a partial RSS score.
#[kithara::test(native)]
fn pending_pcm_is_not_polled_as_rss_playback() {
    use std::num::NonZeroU32;

    use kithara::signal::AudioSpec;

    struct PendingReader {
        reads: usize,
    }

    impl AudioRead for PendingReader {
        fn position(&self) -> Duration {
            Duration::ZERO
        }

        fn read(&mut self, _output: &mut [f32]) -> Result<ReadOutcome, AudioReadError> {
            self.reads += 1;
            Ok(ReadOutcome::Pending {
                reason: PendingReason::Buffering,
                position: self.position(),
            })
        }

        fn read_planar<'a>(
            &mut self,
            _output: &'a mut [&'a mut [f32]],
        ) -> Result<ReadOutcome, AudioReadError> {
            self.read(&mut [])
        }

        fn spec(&self) -> AudioSpec {
            AudioSpec::stereo(NonZeroU32::new(48_000).expect("test sample rate is nonzero"))
        }
    }

    let mut audio = PendingReader { reads: 0 };
    let drain = drain_sampling_rss(&mut audio);
    assert!(matches!(
        drain.end,
        DrainEnd::Unready {
            reason: PendingReason::Buffering,
            position: Duration::ZERO,
        }
    ));
    assert_eq!(audio.reads, 1, "pending PCM is never busy-polled");
    assert!(
        drain.samples.is_empty(),
        "pending reads are not RSS samples"
    );
}
