//! The real detector over a real track, driven the way the app drives it.
//!
//! `KITHARA_PROBE_PCM` names raw stereo f32 at `SR`; without it there is
//! nothing to read and the test stands down. No gate lane builds `beat-nn`,
//! so this runs when someone asks for it:
//!
//! ```text
//! ffmpeg -i assets/track.mp3 -f f32le -ac 2 -ar 44100 /tmp/track.f32le
//! KITHARA_PROBE_PCM=/tmp/track.f32le cargo nextest run -p kithara-analysis \
//!   --features analysis-beat,analysis-waveform,beat-nn --cargo-profile test-release \
//!   -E 'test(/a_real_track_reaches_its_end_whole/)'
//! ```

use std::num::{NonZeroU32, NonZeroUsize};

use kithara_platform::{
    CancelToken,
    sync::mpsc,
    time::{Duration, Instant},
    tokio::sync::watch,
};
use kithara_resampler::rubato::RubatoBackend;
use kithara_signal::{FrameCoverage, FrameSpan};
use kithara_test_utils::kithara;
use kithara_worker::TickResult;
use num_traits::cast::ToPrimitive;

use super::{
    super::{AnalysisDemand, analyzer::AnalyzerBuilder, producer::ring, worker::Job},
    fixtures::{self, spec},
    node::NodeHarness,
    track::Track,
};
use crate::{AnalysisProgress, consts};

#[kithara::fixture]
fn probe_pcm() -> Option<Vec<f32>> {
    let Ok(path) = std::env::var("KITHARA_PROBE_PCM") else {
        return None;
    };
    let bytes = std::fs::read(&path).expect("probe pcm");
    let pcm: Vec<f32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    Some(pcm)
}

/// The external real-track performance probe measures and reports wall-clock throughput.
#[kithara::test(native, flash(false))]
fn a_real_track_reaches_its_end_whole(probe_pcm: Option<Vec<f32>>) {
    let Some(pcm) = probe_pcm else {
        return;
    };
    let pools = kithara_test_utils::bufpool::pools();
    let track = Track::new(pools.clone(), spec(), consts::PROBE_CHUNK_FRAMES, pcm);
    let frames = track.frames();
    let rate = spec().sample_rate;

    let (jobs, receiver) = mpsc::channel();
    let (tx, results) = watch::channel::<Option<AnalysisProgress>>(None);
    let (_writer, ingest) = ring::open_for(&pools, rate).expect("test ring fits the pools");
    jobs.send(Job {
        tx,
        rate,
        ingest,
        token: "probe".into(),
        revision: 0,
        reader: Box::new(track),
        cancel: CancelToken::root(),
        resume: None,
        report: None,
        demand: AnalysisDemand::ALL,
    })
    .expect("node accepts the job");

    let mut node = NodeHarness::with_settings(
        AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
            .with_waveform(NonZeroU32::MIN)
            .with_beat(),
        receiver,
        NonZeroU32::new(16).expect("nonzero"),
        NonZeroUsize::new(8).expect("nonzero"),
        NonZeroU32::new(5).expect("nonzero"),
    );

    let started = Instant::now();
    let mut ticks = 0u64;
    while results.has_changed().is_ok() {
        if node.tick() == TickResult::Backpressured {
            kithara_platform::thread::yield_now();
        }
        ticks += 1;
        assert!(
            started.elapsed() < Duration::from_secs(600),
            "the pass did not finish in ten minutes after {ticks} ticks"
        );
    }
    let elapsed = started.elapsed();

    let progress = results.borrow().clone().expect("the pass publishes");
    let analysis = progress.analysis();
    let beat = analysis.beat().expect("the beat slot is filled");
    let lost: u64 = beat.unanalysed().iter().map(FrameSpan::frames).sum();
    eprintln!(
        "{:.1}s track, wall {:.1}s, {ticks} ticks, covered {} of {frames}, lost {lost}, bpm {:.4}, beats {}",
        frames.to_f64().unwrap_or(0.0) / f64::from(fixtures::consts::FIXTURES_SR),
        elapsed.as_secs_f64(),
        analysis.coverage().frames(),
        beat.artifact().bpm(),
        beat.artifact().beats().len(),
    );
    assert_eq!(lost, 0, "the real track lost {lost} frames");
}
