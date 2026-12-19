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

fn add_stereo(pcm: &mut [f32], start: usize, dur_sec: f64, mut f: impl FnMut(f64) -> f64) {
    for i in 0..frame_at_sec(dur_sec) {
        let idx = (start + i) * CH;
        if idx + 1 >= pcm.len() {
            break;
        }
        let s = f(i.to_f64().unwrap_or(0.0) / f64::from(SR))
            .to_f32()
            .unwrap_or(0.0);
        pcm[idx] += s;
        pcm[idx + 1] += s;
    }
}

fn add_kick(pcm: &mut [f32], start: usize, amp: f64) {
    add_stereo(pcm, start, 0.14, |t| {
        let body = (TAU * 110.0_f64.mul_add((-t * 42.0).exp(), 52.0) * t).sin() * (-t * 22.0).exp();
        amp * (body + (TAU * 2_200.0 * t).sin() * (-t * 320.0).exp() * 0.45)
    });
}

fn add_snare(pcm: &mut [f32], start: usize, amp: f64, seed: &mut u64) {
    let mut hp = 0.0_f64;
    add_stereo(pcm, start, 0.09, |t| {
        let w = next_noise(seed);
        let crisp = w - 0.55 * hp;
        hp = w;
        amp * ((TAU * 220.0 * t).sin() * (-t * 45.0).exp() * 0.7 + crisp * (-t * 52.0).exp() * 0.8)
    });
}

fn add_hat(pcm: &mut [f32], start: usize, amp: f64, seed: &mut u64) {
    let mut prev = 0.0_f64;
    add_stereo(pcm, start, 0.035, |t| {
        let w = next_noise(seed);
        let hp = w - 0.92 * prev;
        prev = w;
        amp * (hp * 0.7 + (TAU * 8_200.0 * t).sin() * 0.4) * (-t * 140.0).exp()
    });
}

fn add_chord(pcm: &mut [f32], start: usize, dur: f64, atk: f64, dec: f64, f0: f64, amp: f64) {
    add_stereo(pcm, start, dur, |t| {
        let env = (1.0 - (-t * atk).exp()) * (-t * dec).exp();
        let s = 0.4 * (TAU * f0 * t).sin()
            + 0.35 * (TAU * f0 * 2.0 * t).sin()
            + 0.3 * (TAU * f0 * 4.0 * t).sin()
            + 0.25 * (TAU * f0 * 8.0 * t).sin();
        amp * env * s
    });
}

fn analyse_pcm(
    pcm: &[f32],
    rate: u32,
    channels: usize,
    demand: AnalysisDemand,
    chunks: &[(usize, usize)],
) -> TrackAnalysis {
    let pools = pools();
    let sample_rate = NonZeroU32::new(rate).expect("rate");
    let mut b = crate::AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
        .with_beat_detector(Box::new(EmptyDetector), GridParams::default());
    let mut det = b.take_detector();
    let mut a = b
        .build(sample_rate, "perc".into(), 1, demand)
        .expect("build");
    let layout = if channels == 1 {
        ChannelLayout::MONO
    } else {
        ChannelLayout::STEREO
    };
    let (mut extent, spec) = (
        Extent::default(),
        AudioSpec {
            layout,
            sample_rate,
        },
    );
    for &(from, to) in chunks {
        let info = AudioChunkInfo {
            spec,
            frames: u32::try_from(to - from).expect("u32"),
            frame_offset: u64::try_from(from).expect("u64"),
            media_origin: Some(Duration::ZERO),
            visible_origin: Some(Duration::ZERO),
            ..Default::default()
        };
        let chunk = AudioChunk::new(
            info,
            sample_buffer(&pools, &pcm[from * channels..to * channels]),
        );
        a.push(&chunk, &mut extent, det.as_mut()).expect("push");
    }
    let total = u64::try_from(pcm.len() / channels).expect("u64");
    a.snapshot(det.as_mut(), true, Some(total)).expect("snap")
}

fn analyse_obs(
    pcm: &[f32],
    rate: u32,
    ch: usize,
    chunks: &[(usize, usize)],
) -> PercussionObservations {
    analyse_pcm(pcm, rate, ch, AnalysisDemand::BEAT, chunks)
        .beat()
        .and_then(BeatSnapshot::observations)
        .expect("obs")
        .clone()
}

fn linear_chunks(frames: usize, step: usize) -> Vec<(usize, usize)> {
    (0..frames)
        .step_by(step)
        .map(|s| (s, (s + step).min(frames)))
        .collect()
}

fn linear_obs(pcm: &[f32]) -> PercussionObservations {
    analyse_obs(pcm, SR, CH, &linear_chunks(pcm.len() / CH, CHUNK_FRAMES))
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
            add_chord(pcm, at, 0.35, 60.0, 1.2, 220.0, 0.45);
            decoys.push(u64::try_from(at).expect("vowel frame"));
        }
        let hat_at = at + frame_at_sec(0.5 * PERIOD_NOMINAL);
        add_hat(pcm, hat_at, 0.75, &mut seed);
        decoys.push(u64::try_from(hat_at).expect("hat frame"));
    });
    let obs = linear_obs(&pcm);
    assert!(obs.is_available());
    let peak = |fs: &[u64], init: f32, f: fn(f32, f32) -> f32| {
        fs.iter()
            .map(|&t| near_hit(obs.events(), t, PercussionEvent::snare))
            .fold(init, f)
    };
    let (min_snare, max_decoy) = (
        peak(&snares, f32::INFINITY, f32::min),
        peak(&decoys, 0.0, f32::max),
    );
    assert!(
        min_snare > 0.05 && max_decoy < min_snare * 0.25,
        "{max_decoy} vs {min_snare}"
    );
}

#[kithara::test(native)]
fn channel_layout_invariance_preserves_kick_snare_and_accent() {
    let mut seed = 0x55aa_1122_3344_5566_u64;
    let (mut kicks, mut snares, mut accents) = (Vec::new(), Vec::new(), Vec::new());
    let (stereo_src, _) = beat_track(9.0, 0.5, 16, |pcm, beat, at| {
        let f = u64::try_from(at).expect("frame");
        if beat % 4 == 0 {
            add_chord(pcm, at, 0.22, 180.0, 12.0, 165.0, 0.8);
            accents.push(f);
        } else if beat % 2 == 1 {
            add_snare(pcm, at, 0.7, &mut seed);
            snares.push(f);
        } else {
            add_kick(pcm, at, 0.75);
            kicks.push(f);
        }
    });
    let mono: Vec<f32> = stereo_src
        .as_chunks::<CH>()
        .0
        .iter()
        .map(|p| p[0])
        .collect();
    let chunks = linear_chunks(mono.len(), CHUNK_FRAMES);
    let want = analyse_obs(&mono, SR, 1, &chunks);
    assert!(want.is_available());
    for (hits, voice, name) in [
        (
            &kicks,
            PercussionEvent::kick as fn(&PercussionEvent) -> f32,
            "kick",
        ),
        (&snares, PercussionEvent::snare, "snare"),
        (&accents, PercussionEvent::accent, "accent"),
    ] {
        assert!(
            hits.iter()
                .all(|&f| near_hit(want.events(), f, voice) > 0.05),
            "missing mono {name}"
        );
    }
    for (label, gl, gr) in [
        ("dup", 1.0_f32, 1.0_f32),
        ("antiphase", 1.0, -1.0),
        ("left", 1.0, 0.0),
        ("right", 0.0, 1.0),
    ] {
        let stereo: Vec<f32> = mono.iter().flat_map(|&s| [s * gl, s * gr]).collect();
        assert_eq!(analyse_obs(&stereo, SR, CH, &chunks), want, "{label}");
    }
}

#[kithara::test(native)]
fn mixed_kick_and_snare_hit_preserves_both_voices_on_shared_axis() {
    let mut seed = 0xfeed_face_cafe_beef_u64;
    let (pcm, hits) = beat_track(5.0, 0.5, 6, |pcm, _, at| {
        add_kick(pcm, at, 0.7);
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
    let low_obs = analyse_obs(&low_pcm, LOW_SR, CH, &[(0, low_pcm.len() / CH)]);
    assert!(!low_obs.is_available() && low_obs.is_empty());

    let silent = vec![0.0_f32; frame_at_sec(26.0) * CH];
    let obs = linear_obs(&silent);
    assert!(obs.is_available() && obs.is_empty());
}

#[kithara::test(native)]
fn beat_only_demand_produces_percussion_without_energy_or_waveform() {
    let (pcm, _) = beat_track(5.0, 0.5, 6, |pcm, _, at| add_kick(pcm, at, 0.7));
    let doc = analyse_pcm(
        &pcm,
        SR,
        CH,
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

fn kick_snare_track(start_sec: f64, beats: usize, mut seed: u64) -> Vec<f32> {
    beat_track(6.0, start_sec, beats, |pcm, beat, at| {
        add_kick(pcm, at, 0.7);
        if beat % 2 == 1 {
            add_snare(pcm, at, 0.6, &mut seed);
        }
    })
    .0
}

#[kithara::test(native)]
fn chunk_size_and_arrival_order_preserve_bit_exact_percussion_observations() {
    let pcm = kick_snare_track(0.5, 8, 0x0f1e_2d3c_4b5a_6978_u64);
    let frames = pcm.len() / CH;
    let want = analyse_obs(&pcm, SR, CH, &[(0, frames)]);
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
            analyse_obs(&pcm, SR, CH, chunks),
            want,
            "{label}: observations differ"
        );
    }
}

#[kithara::test(native)]
fn long_right_run_before_short_left_run_matches_linear_delivery() {
    let pcm = kick_snare_track(0.25, 10, 0x9e37_79b9_7f4a_7c15_u64);
    let (frames, split) = (pcm.len() / CH, frame_at_sec(0.75));
    let want = analyse_obs(&pcm, SR, CH, &[(0, frames)]);
    assert!(!want.is_empty());
    assert_eq!(
        analyse_obs(&pcm, SR, CH, &[(split, frames), (0, split)]),
        want
    );
}

#[kithara::test(native)]
fn nonzero_start_long_run_flushes_left_edge_at_ending_snapshot() {
    let edge_kick = frame_at_sec(0.85);
    let (mut pcm, _) = beat_track(6.0, 1.5, 9, |pcm, _, at| add_kick(pcm, at, 0.7));
    add_kick(&mut pcm, edge_kick, 0.8);
    let obs = analyse_obs(&pcm, SR, CH, &[(frame_at_sec(0.75), pcm.len() / CH)]);
    assert!(
        near_hit(
            obs.events(),
            u64::try_from(edge_kick).expect("edge"),
            PercussionEvent::kick
        ) > 0.05,
        "deferred left-edge kick inside nonzero-start run must be flushed at ending snapshot"
    );
}
