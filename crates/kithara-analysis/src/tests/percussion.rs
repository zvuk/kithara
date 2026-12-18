//! Immutable synthetic contract fixtures for multi-voice percussion observation.
//!
//! Provenance:
//! - Sample axes: `48_000 Hz` stereo (and `8_000 Hz` low-rate negative control),
//!   `Duration::ZERO` media origin, deterministic xorshift64 noise source.

use std::{f64::consts::TAU, num::NonZeroU32};

use kithara_platform::time::Duration;
use kithara_resampler::rubato::RubatoBackend;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout};
use kithara_test_utils::{
    bufpool::{pools, sample_buffer},
    kithara,
};
use num_traits::ToPrimitive;

use crate::{
    AnalysisDemand, BeatSnapshot, PercussionEvent, PercussionObservations, TrackAnalysis,
    analyzer::Extent,
    beat::{BeatDetector, GridParams, RawBeats},
};

const SR: u32 = 48_000;
const LOW_SR: u32 = 8_000;
const CH: usize = 2;
const CHUNK_FRAMES: usize = 4_096;
const PERIOD_NOMINAL: f64 = 0.5; // 120 BPM
const HIT_TOL_FRAMES: u64 = 1_440; // 30 ms at 48 kHz

struct EmptyDetector;

impl BeatDetector for EmptyDetector {
    fn detect(&self, _mono_window: &[f32]) -> Result<RawBeats, kithara_beat::BeatDetectError> {
        Ok(RawBeats::new(Vec::new(), Vec::new()))
    }
}

fn next_noise(state: &mut u64) -> f64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    let frac = (x >> 11).to_f64().unwrap_or(0.0) / ((1_u64 << 53).to_f64().unwrap_or(1.0));
    frac.mul_add(2.0, -1.0)
}

fn frame_at_sec(sec: f64) -> usize {
    (sec * f64::from(SR)).round().to_usize().unwrap_or(0)
}

fn add_stereo(pcm: &mut [f32], start: usize, dur_sec: f64, mut f: impl FnMut(f64) -> (f64, f64)) {
    for i in 0..frame_at_sec(dur_sec) {
        let idx = (start + i) * CH;
        if idx + 1 >= pcm.len() {
            break;
        }
        let (l, r) = f(i.to_f64().unwrap_or(0.0) / f64::from(SR));
        pcm[idx] += l.to_f32().unwrap_or(0.0);
        pcm[idx + 1] += r.to_f32().unwrap_or(0.0);
    }
}

fn add_kick(pcm: &mut [f32], start: usize, amp: f64, r_sign: f64, l_gain: f64, r_gain: f64) {
    add_stereo(pcm, start, 0.14, |t| {
        let pitch_env = 110.0_f64.mul_add((-t * 42.0).exp(), 52.0);
        let body = (TAU * pitch_env * t).sin() * (-t * 22.0).exp();
        let click = (TAU * 2_200.0 * t).sin() * (-t * 320.0).exp() * 0.45;
        let s = amp * (body + click);
        (s * l_gain, s * r_sign * r_gain)
    });
}

fn add_snare(pcm: &mut [f32], start: usize, amp: f64, seed: &mut u64) {
    let mut hp_prev = 0.0_f64;
    add_stereo(pcm, start, 0.09, |t| {
        let white = next_noise(seed);
        let crisp = white - 0.55 * hp_prev;
        hp_prev = white;
        let body = (TAU * 220.0 * t).sin() * (-t * 45.0).exp() * 0.7;
        let s = amp * (body + crisp * (-t * 52.0).exp() * 0.8);
        (s, s)
    });
}

fn add_hat(pcm: &mut [f32], start: usize, amp: f64, seed: &mut u64) {
    let mut prev = 0.0_f64;
    add_stereo(pcm, start, 0.035, |t| {
        let white = next_noise(seed);
        let hp = white - 0.92 * prev;
        prev = white;
        let tone = (TAU * 8_200.0 * t).sin() * 0.4;
        let s = amp * (hp * 0.7 + tone) * (-t * 140.0).exp();
        (s, s)
    });
}

fn add_vowel(pcm: &mut [f32], start: usize, dur_sec: f64, amp: f64) {
    add_stereo(pcm, start, dur_sec, |t| {
        let env = (1.0 - (-t * 60.0).exp()) * (-t * 1.2).exp();
        let sig = 0.4 * (TAU * 220.0 * t).sin()
            + 0.35 * (TAU * 440.0 * t).sin()
            + 0.25 * (TAU * 1_760.0 * t).sin()
            + 0.2 * (TAU * 2_640.0 * t).sin();
        let s = amp * env * sig;
        (s, s)
    });
}

fn analyse_pcm(
    pcm: &[f32],
    rate: u32,
    demand: AnalysisDemand,
    chunks: &[(usize, usize)],
) -> TrackAnalysis {
    let pools = pools();
    let sample_rate = NonZeroU32::new(rate).expect("fixture rate is non-zero");
    let mut builder = crate::AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
        .with_beat_detector(Box::new(EmptyDetector), GridParams::default());
    let mut detector = builder.take_detector();
    let mut analyzers = builder
        .build(sample_rate, "perc-fixture".into(), 1, demand)
        .expect("analysis buffers fit test region");
    let mut extent = Extent::default();
    let spec = AudioSpec {
        layout: ChannelLayout::STEREO,
        sample_rate,
    };
    for &(from, to) in chunks {
        let chunk = AudioChunk::new(
            AudioChunkInfo {
                spec,
                frames: u32::try_from(to - from).expect("chunk fits u32"),
                frame_offset: u64::try_from(from).expect("offset fits u64"),
                media_origin: Some(Duration::ZERO),
                visible_origin: Some(Duration::ZERO),
                ..Default::default()
            },
            sample_buffer(&pools, &pcm[from * CH..to * CH]),
        );
        analyzers
            .push(&chunk, &mut extent, detector.as_mut())
            .expect("push succeeds");
    }
    let total_frames = u64::try_from(pcm.len() / CH).expect("frames fit u64");
    analyzers
        .snapshot(detector.as_mut(), true, Some(total_frames))
        .expect("snapshot succeeds")
}

fn analyse_obs(pcm: &[f32], rate: u32, chunks: &[(usize, usize)]) -> PercussionObservations {
    analyse_pcm(pcm, rate, AnalysisDemand::BEAT, chunks)
        .beat()
        .and_then(BeatSnapshot::observations)
        .expect("observations present")
        .clone()
}

fn linear_chunks(frames: usize, step: usize) -> Vec<(usize, usize)> {
    (0..frames)
        .step_by(step)
        .map(|s| (s, (s + step).min(frames)))
        .collect()
}

fn linear_obs(pcm: &[f32]) -> PercussionObservations {
    analyse_obs(pcm, SR, &linear_chunks(pcm.len() / CH, CHUNK_FRAMES))
}

fn beat_track(
    dur_sec: f64,
    start_sec: f64,
    beats: usize,
    mut place: impl FnMut(&mut [f32], usize, usize),
) -> (Vec<f32>, Vec<u64>) {
    let mut pcm = vec![0.0_f32; frame_at_sec(dur_sec) * CH];
    let hits = (0..beats)
        .map(|beat| {
            let at = frame_at_sec(start_sec + beat.to_f64().unwrap_or(0.0) * PERIOD_NOMINAL);
            place(&mut pcm, beat, at);
            u64::try_from(at).expect("hit frame")
        })
        .collect();
    (pcm, hits)
}

fn near_hit(
    events: &[PercussionEvent],
    target: u64,
    voice: impl Fn(&PercussionEvent) -> f32,
) -> f32 {
    events
        .iter()
        .filter(|e| e.frame().abs_diff(target) <= HIT_TOL_FRAMES)
        .map(voice)
        .fold(0.0_f32, f32::max)
}

#[kithara::test(native)]
fn kickless_backbeat_with_hats_and_sustained_vowels_isolates_snare() {
    let mut seed = 0x1234_5678_9abc_def0_u64;
    let (mut snares, mut decoys) = (Vec::new(), Vec::new());
    let (pcm, _) = beat_track(9.0, 0.5, 16, |pcm, beat, at| {
        if beat % 4 == 1 || beat % 4 == 3 {
            add_snare(pcm, at, 0.7, &mut seed);
            snares.push(u64::try_from(at).expect("snare frame"));
        } else {
            add_vowel(pcm, at, 0.35, 0.45);
            decoys.push(u64::try_from(at).expect("vowel frame"));
        }
        let hat_at = at + frame_at_sec(0.5 * PERIOD_NOMINAL);
        add_hat(pcm, hat_at, 0.75, &mut seed);
        decoys.push(u64::try_from(hat_at).expect("hat frame"));
    });
    let obs = linear_obs(&pcm);
    assert!(obs.is_available());
    let min_snare = snares
        .iter()
        .map(|&f| near_hit(obs.events(), f, PercussionEvent::snare))
        .fold(f32::INFINITY, f32::min);
    let max_decoy = decoys
        .iter()
        .map(|&f| near_hit(obs.events(), f, PercussionEvent::snare))
        .fold(0.0_f32, f32::max);
    assert!(min_snare > 0.05, "missing snare hits: {min_snare}");
    assert!(
        max_decoy < min_snare * 0.25,
        "decoy leakage: {max_decoy} vs {min_snare}"
    );
}

#[kithara::test(native)]
fn antiphase_stereo_kick_survives_post_measurement_combination() {
    let mut seed = 0x55aa_1122_3344_5566_u64;
    let (pcm, kicks) = beat_track(6.0, 0.5, 8, |pcm, beat, at| {
        add_kick(pcm, at, 0.7, -1.0, 1.0, 1.0);
        if beat % 2 == 1 {
            add_snare(pcm, at, 0.55, &mut seed);
        }
    });
    let obs = linear_obs(&pcm);
    assert!(
        obs.is_available()
            && kicks
                .iter()
                .all(|&f| near_hit(obs.events(), f, PercussionEvent::kick) > 0.05)
    );
}

#[kithara::test(native)]
fn single_active_channel_stereo_preserves_percussion_without_penalty() {
    let (pcm, kicks) = beat_track(6.0, 0.5, 8, |pcm, _, at| {
        add_kick(pcm, at, 0.7, 1.0, 1.0, 0.0);
    });
    let obs = linear_obs(&pcm);
    assert!(
        kicks
            .iter()
            .all(|&f| near_hit(obs.events(), f, PercussionEvent::kick) > 0.05)
    );
}

#[kithara::test(native)]
fn mixed_kick_and_snare_hit_preserves_both_voices_on_shared_axis() {
    let mut seed = 0xfeed_face_cafe_beef_u64;
    let (pcm, hits) = beat_track(5.0, 0.5, 6, |pcm, _, at| {
        add_kick(pcm, at, 0.7, 1.0, 1.0, 1.0);
        add_snare(pcm, at, 0.65, &mut seed);
    });
    let obs = linear_obs(&pcm);
    assert!(hits.iter().all(|&f| {
        near_hit(obs.events(), f, PercussionEvent::kick) > 0.03
            && near_hit(obs.events(), f, PercussionEvent::snare) > 0.03
    }));
}

#[kithara::test(native)]
fn low_rate_and_silent_sources_report_unavailable_or_empty_without_invention() {
    let low_pcm = vec![0.0_f32; usize::try_from(LOW_SR).expect("sr") * 2 * CH];
    let low_obs = analyse_obs(&low_pcm, LOW_SR, &[(0, low_pcm.len() / CH)]);
    assert!(!low_obs.is_available() && low_obs.is_empty());

    let silent = vec![0.0_f32; frame_at_sec(26.0) * CH];
    let obs = linear_obs(&silent);
    assert!(obs.is_available() && obs.is_empty());
}

#[kithara::test(native)]
fn beat_only_demand_produces_percussion_without_energy_or_waveform() {
    let (pcm, _) = beat_track(5.0, 0.5, 6, |pcm, _, at| {
        add_kick(pcm, at, 0.7, 1.0, 1.0, 1.0);
    });
    let doc = analyse_pcm(
        &pcm,
        SR,
        AnalysisDemand::BEAT,
        &linear_chunks(pcm.len() / CH, CHUNK_FRAMES),
    );
    assert!(doc.waveform().is_none() && doc.energy().is_none());
    let obs = doc
        .beat()
        .and_then(BeatSnapshot::observations)
        .expect("obs");
    assert!(obs.is_available() && !obs.is_empty());
}

#[kithara::test(native)]
fn chunk_size_and_arrival_order_preserve_bit_exact_percussion_observations() {
    let mut seed = 0x0f1e_2d3c_4b5a_6978_u64;
    let (pcm, _) = beat_track(6.0, 0.5, 8, |pcm, beat, at| {
        add_kick(pcm, at, 0.7, 1.0, 1.0, 1.0);
        if beat % 2 == 1 {
            add_snare(pcm, at, 0.6, &mut seed);
        }
    });
    let frames = pcm.len() / CH;
    let want = analyse_obs(&pcm, SR, &[(0, frames)]);
    let small = linear_chunks(frames, 1_537);
    let mut shuffled = small.clone();
    shuffled.reverse();
    let mut duplicated = small.clone();
    duplicated.extend(small.iter().take(6).copied());
    assert!(!want.is_empty());
    for (label, chunks) in [
        ("small", &small),
        ("shuffled", &shuffled),
        ("duplicated", &duplicated),
    ] {
        assert_eq!(
            analyse_obs(&pcm, SR, chunks),
            want,
            "{label}: observations differ"
        );
    }
}

#[kithara::test(native)]
fn long_right_run_before_short_left_run_matches_linear_delivery() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let (pcm, _) = beat_track(6.0, 0.25, 10, |pcm, beat, at| {
        add_kick(pcm, at, 0.7, 1.0, 1.0, 1.0);
        if beat % 2 == 1 {
            add_snare(pcm, at, 0.6, &mut seed);
        }
    });
    let (frames, split) = (pcm.len() / CH, frame_at_sec(0.75));
    let want = analyse_obs(&pcm, SR, &[(0, frames)]);
    assert!(!want.is_empty());
    assert_eq!(analyse_obs(&pcm, SR, &[(split, frames), (0, split)]), want);
}

#[kithara::test(native)]
fn nonzero_start_long_run_flushes_left_edge_at_ending_snapshot() {
    let edge_kick = frame_at_sec(0.85);
    let (mut pcm, _) = beat_track(6.0, 1.5, 9, |pcm, _, at| {
        add_kick(pcm, at, 0.7, 1.0, 1.0, 1.0);
    });
    add_kick(&mut pcm, edge_kick, 0.8, 1.0, 1.0, 1.0);
    let obs = analyse_obs(&pcm, SR, &[(frame_at_sec(0.75), pcm.len() / CH)]);
    assert!(
        near_hit(
            obs.events(),
            u64::try_from(edge_kick).expect("edge"),
            PercussionEvent::kick
        ) > 0.05,
        "deferred left-edge kick inside nonzero-start run must be flushed at ending snapshot"
    );
}
