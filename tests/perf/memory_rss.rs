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
    /// Linux RSS scans walk process page tables. Keep them out of most PCM reads.
    pub(super) const RSS_READ_INTERVAL: usize = 16;
    /// Upper bound on one drain. Nothing paces the reader, so healthy drains
    /// end fast. This fails stalled streams instead of hanging.
    pub(super) const DRAIN_LIMIT: Duration = Duration::from_secs(20);
    /// Share of a drain that counts as warmup. Measured 2026-08-31: RSS climbs
    /// from 43.7 MB to 47.0 MB and flattens. A quarter clears that ramp.
    pub(super) const WARMUP_SHARE: usize = 4;
    /// Reads it took RSS to reach its plateau, measured 2026-08-31: 257, or
    /// about 12 s of audio. Startup cost (pools, decoder, prefetch) is fixed.
    /// Warmup must clear it, or every drain looks like a leak.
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
    samples: Vec<(usize, usize)>,
    reads: usize,
    end: DrainEnd,
    elapsed: Duration,
}

/// Why a drain is not a complete measurement.
#[derive(Debug, derive_more::Display)]
enum Rejection<'a> {
    /// A read failed before the end of the stream.
    #[display("drain failed after {elapsed:?} and {reads} reads: {error}")]
    Failed {
        elapsed: Duration,
        reads: usize,
        error: &'a AudioReadError,
    },
    /// A read returned pending PCM. The drain needs blocking reads.
    #[display("drain requires blocking PCM reads: {reason:?} at {position:?} after {reads} reads")]
    Unready {
        reason: PendingReason,
        position: Duration,
        reads: usize,
    },
    /// The drain used its deadline, or ended after the deadline.
    #[display("drain reached its deadline after {elapsed:?} and {reads} reads")]
    Deadline { elapsed: Duration, reads: usize },
    /// The warmup share is too short to hold a settled RSS sample.
    #[display(
        "drain produced {reads} reads, so its warmup share is {warmup_reads} and RSS needs \
         {settle_reads} to settle - warmup would be read off the ramp",
        settle_reads = consts::SETTLE_READS
    )]
    Short { reads: usize, warmup_reads: usize },
    /// No RSS sample sits past the settle point inside the warmup share.
    #[display(
        "warmup has no RSS sample after settling at {settle_reads} reads",
        settle_reads = consts::SETTLE_READS
    )]
    UnsettledWarmup,
    /// The last RSS sample is not the terminal read.
    #[display("terminal RSS sample is missing after {reads} reads (last sample at {last_read:?})")]
    TerminalSample {
        last_read: Option<usize>,
        reads: usize,
    },
}

impl Drain {
    /// RSS samples of a complete drain, or the reason it is not one.
    ///
    /// An early stop still produces numbers that pass every budget, so the
    /// callers must not score an incomplete drain.
    fn checked_samples(&self) -> Result<&[(usize, usize)], Rejection<'_>> {
        match &self.end {
            DrainEnd::Eof if self.elapsed < consts::DRAIN_LIMIT => {}
            DrainEnd::Failed(error) => {
                return Err(Rejection::Failed {
                    elapsed: self.elapsed,
                    reads: self.reads,
                    error,
                });
            }
            DrainEnd::Unready { reason, position } => {
                return Err(Rejection::Unready {
                    reason: *reason,
                    position: *position,
                    reads: self.reads,
                });
            }
            DrainEnd::Eof | DrainEnd::Deadline => {
                return Err(Rejection::Deadline {
                    elapsed: self.elapsed,
                    reads: self.reads,
                });
            }
        }
        let warmup_reads = self.reads / consts::WARMUP_SHARE;
        if warmup_reads <= consts::SETTLE_READS {
            return Err(Rejection::Short {
                reads: self.reads,
                warmup_reads,
            });
        }
        if !self
            .samples
            .iter()
            .any(|&(read, _)| read > consts::SETTLE_READS && read <= warmup_reads)
        {
            return Err(Rejection::UnsettledWarmup);
        }
        let last_read = self.samples.last().map(|&(read, _)| read);
        if last_read != Some(self.reads) {
            return Err(Rejection::TerminalSample {
                last_read,
                reads: self.reads,
            });
        }
        Ok(&self.samples)
    }

    /// RSS samples of a drain that reached the end of the stream.
    ///
    /// Panics with the [`Rejection`] text on any other ending.
    fn complete_samples(&self) -> &[(usize, usize)] {
        match self.checked_samples() {
            Ok(samples) => samples,
            Err(rejection) => panic!("{rejection}"),
        }
    }
}

/// Serves the build-cached production ladder and hands back its master URL.
///
/// Matches production: three AAC-LC variants under one FLAC variant.
/// `auto` crosses the same codec boundary, reallocating decoder state.
/// Only the length is ours.
fn ladder_url(server: &TestServerHelper) -> Url {
    server.asset("hls-rss/master.m3u8")
}

/// Read through natural EOF and sample RSS at a fixed read interval.
///
/// Include the first read and final partial interval. Keep warmup in read units.
/// Reject nonblocking fixtures: polling competes with the producer and measures
/// the diagnostic workload instead of playback. The total deadline stays fixed.
fn drain_sampling_rss<A: AudioRead>(
    audio: &mut A,
    mut physical_memory: impl FnMut() -> Option<usize>,
) -> Drain {
    let mut buf = vec![0f32; consts::READ_FRAMES];
    let mut samples = Vec::new();
    let mut reads = 0usize;
    let start = Instant::now();

    let end = loop {
        if start.elapsed() >= consts::DRAIN_LIMIT {
            break DrainEnd::Deadline;
        }
        match audio.read(&mut buf) {
            Ok(ReadOutcome::Eof { .. }) => {
                if reads > 0
                    && samples.last().is_none_or(|&(read, _)| read != reads)
                    && let Some(rss) = physical_memory()
                {
                    samples.push((reads, rss));
                }
                break DrainEnd::Eof;
            }
            Ok(ReadOutcome::Frames { .. }) => {}
            Ok(ReadOutcome::Pending { reason, position }) => {
                break DrainEnd::Unready { reason, position };
            }
            Err(error) => break DrainEnd::Failed(error),
        }
        reads += 1;
        if (reads == 1 || reads.is_multiple_of(consts::RSS_READ_INTERVAL))
            && let Some(rss) = physical_memory()
        {
            samples.push((reads, rss));
        }
    };

    Drain {
        samples,
        reads,
        end,
        elapsed: start.elapsed(),
    }
}

/// Multi-run RSS measurement: peak RSS delta must stay within budget.
#[kithara::test(native, tokio, serial, timeout(Heavy), hang_timeout_secs(5))]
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

        let drain =
            spawn_blocking(move || drain_sampling_rss(&mut audio, platform::physical_memory))
                .await
                .expect("spawn_blocking");

        let samples = drain.complete_samples();
        let peak_rss = samples
            .iter()
            .map(|&(_, rss)| rss)
            .max()
            .expect("a complete drain has samples");
        let delta = peak_rss.saturating_sub(baseline_rss);
        run_deltas.push(delta);

        info!(
            "Run {run}: baseline={:.1}MB peak={:.1}MB delta={:.1}MB reads={} scans={} elapsed={:?}",
            baseline_rss as f64 / consts::MB as f64,
            peak_rss as f64 / consts::MB as f64,
            delta as f64 / consts::MB as f64,
            drain.reads,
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

/// RSS must stabilize after warmup - no sustained growth.
#[kithara::test(native, tokio, serial, timeout(Long), hang_timeout_secs(5))]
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

    let drain = spawn_blocking(move || drain_sampling_rss(&mut audio, platform::physical_memory))
        .await
        .expect("spawn_blocking");

    let samples = drain.complete_samples();
    let warmup_reads = drain.reads / consts::WARMUP_SHARE;
    let warmup_rss = samples
        .iter()
        .filter(|&&(read, _)| read <= warmup_reads)
        .map(|&(_, rss)| rss)
        .max()
        .expect("a complete drain has a warmup share");
    let final_rss = samples.last().expect("a complete drain has samples").1;
    let growth = final_rss.saturating_sub(warmup_rss);

    info!(
        "Leak test (os={} arch={} source={}): warmup={:.1}MB final={:.1}MB growth={:.1}MB tolerance={}MB \
         reads={} scans={} warmup_reads={warmup_reads}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        platform::RSS_SOURCE,
        warmup_rss as f64 / consts::MB as f64,
        final_rss as f64 / consts::MB as f64,
        growth as f64 / consts::MB as f64,
        consts::LEAK_TOLERANCE_MB,
        drain.reads,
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
    let drain = drain_sampling_rss(&mut audio, platform::physical_memory);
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

/// RSS scans have a fixed read cadence and include the final partial interval.
#[kithara::test(native)]
fn rss_sampling_does_not_scan_each_pcm_read() {
    use std::num::{NonZeroU32, NonZeroUsize};

    use kithara::signal::AudioSpec;

    struct FramesReader {
        remaining: usize,
    }

    impl AudioRead for FramesReader {
        fn position(&self) -> Duration {
            Duration::ZERO
        }

        fn read(&mut self, _output: &mut [f32]) -> Result<ReadOutcome, AudioReadError> {
            if self.remaining == 0 {
                return Ok(ReadOutcome::Eof {
                    position: self.position(),
                });
            }
            self.remaining -= 1;
            Ok(ReadOutcome::Frames {
                count: NonZeroUsize::new(1).expect("one sample"),
                position: self.position(),
                source_span: None,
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

    let mut audio = FramesReader { remaining: 1203 };
    let mut scans = 0;
    let drain = drain_sampling_rss(&mut audio, || {
        scans += 1;
        Some(scans)
    });
    assert!(matches!(drain.end, DrainEnd::Eof));
    assert_eq!(audio.remaining, 0, "sampling preserves natural EOF");
    assert_eq!(scans, 77, "sample the first read, each 16th read, and EOF");
    let samples = drain.complete_samples();
    assert_eq!(drain.reads, 1203, "warmup counts PCM reads, not scans");
    assert_eq!(samples[0], (1, 1));
    assert_eq!(samples[1], (16, 2));
    assert_eq!(samples.last(), Some(&(1203, 77)));
}

/// A read count alone cannot show that a sparse warmup clears the RSS ramp.
///
/// The contract tests match a typed rejection, not a panic message. A panic
/// makes the hook symbolize a backtrace under `RUST_BACKTRACE=1`. The
/// harness bills that cold cost to the wall budget of the test.
#[kithara::test(native)]
fn sparse_warmup_must_contain_a_settled_rss_sample() {
    let drain = Drain {
        samples: vec![(1, 0), (256, 0), (1032, 1)],
        reads: 1032,
        end: DrainEnd::Eof,
        elapsed: Duration::ZERO,
    };
    let rejection = drain
        .checked_samples()
        .expect_err("a sparse warmup is not a complete measurement");
    assert!(
        matches!(rejection, Rejection::UnsettledWarmup),
        "{rejection}"
    );
}

/// The terminal RSS scan stays inside the same drain deadline.
#[kithara::test(native)]
fn terminal_rss_sample_does_not_extend_the_deadline() {
    let drain = Drain {
        samples: vec![(288, 1), (1203, 1)],
        reads: 1203,
        end: DrainEnd::Eof,
        elapsed: consts::DRAIN_LIMIT,
    };
    let rejection = drain
        .checked_samples()
        .expect_err("a drain at its deadline is not a complete measurement");
    assert!(
        matches!(rejection, Rejection::Deadline { reads: 1203, .. }),
        "{rejection}"
    );
}

#[kithara::test(native)]
fn a_failed_terminal_rss_scan_cannot_reuse_an_earlier_sample() {
    let drain = Drain {
        samples: vec![(288, 1), (1200, 1)],
        reads: 1203,
        end: DrainEnd::Eof,
        elapsed: Duration::ZERO,
    };
    let rejection = drain
        .checked_samples()
        .expect_err("a drain without a terminal RSS sample is not a complete measurement");
    let Rejection::TerminalSample { last_read, reads } = rejection else {
        panic!("{rejection}");
    };
    assert_eq!((last_read, reads), (Some(1200), 1203));
}
