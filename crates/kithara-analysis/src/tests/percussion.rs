//! Immutable synthetic contract fixtures for multi-voice percussion observation.
//!
//! Provenance:
//! - Sample axes: `48_000 Hz` stereo (`22_050 Hz` / `96_000 Hz` / `192_000 Hz` rate checks, `8_000 Hz` negative control),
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
use rangemap::RangeSet;

use crate::{
    AnalysisDemand, AnalysisFingerprint, BeatArtifact, BeatSnapshot, BeatState, PercussionEvent,
    PercussionObservations, TrackAnalysis,
    analyzer::Extent,
    artifact::FitRegion,
    beat::{BeatDetector, GridParams, RawBeats},
    consts::{
        PERIOD_WITNESS_MAX_SPREAD_SECONDS, PERIOD_WITNESS_MIN_COHERENCE,
        PERIOD_WITNESS_MIN_WINDOW_BEATS, PERIOD_WITNESS_WINDOWS,
    },
};

const SR: u32 = 48_000;
const CH: usize = 2;
const CHUNK_FRAMES: usize = 4_096;
const PERIOD_NOMINAL: f64 = 0.5;
const PERIOD_REFINED: f64 = 0.499;
const PERIOD_LONG_TRUE: f64 = 0.4995;
const BPM_NOMINAL: f64 = 120.0;
const BPM_REFINED: f64 = 60.0 / PERIOD_REFINED;
const BPM_LONG_TRUE: f64 = 60.0 / PERIOD_LONG_TRUE;
const HIT_TOL_FRAMES: u64 = 1_440;
const ACCENT_SHAPE: (f64, f64, f64, f64) = (0.22, 180.0, 12.0, 165.0);
const UNIT_LR: (f64, f64) = (1.0, 1.0);
const WITNESS_TOKEN: &str = "witness-fixture";
const WITNESS_BEAT_TAG: &str = "perc-test:v1";
const WITNESS_REVISION: u64 = 1;
const WITNESS_BEATS_PER_BAR: usize = 4;
const WITNESS_MARK_CONFIDENCE: f32 = 0.95;
const WITNESS_KICK_AMP: f64 = 0.8;

type VoiceFn = fn(&PercussionEvent) -> f32;
type Mark = (u64, Option<f32>);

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
    ((x >> 11).to_f64().unwrap_or(0.0) / ((1_u64 << 53).to_f64().unwrap_or(1.0))).mul_add(2.0, -1.0)
}

fn frame_at(rate: u32, sec: f64) -> usize {
    (sec * f64::from(rate)).round().to_usize().unwrap_or(0)
}

fn u64_at(f: usize) -> u64 {
    u64::try_from(f).expect("frame")
}

fn add_lr(
    pcm: &mut [f32],
    rate: u32,
    start: usize,
    dur: f64,
    (gl, gr): (f64, f64),
    mut f: impl FnMut(f64) -> f64,
) {
    for i in 0..frame_at(rate, dur) {
        let idx = (start + i) * CH;
        if idx + 1 >= pcm.len() {
            break;
        }
        let s = f(i.to_f64().unwrap_or(0.0) / f64::from(rate));
        pcm[idx] += (s * gl).to_f32().unwrap_or(0.0);
        pcm[idx + 1] += (s * gr).to_f32().unwrap_or(0.0);
    }
}

fn add_kick(pcm: &mut [f32], rate: u32, start: usize, amp: f64, gain: (f64, f64)) {
    add_lr(pcm, rate, start, 0.14, gain, |t| {
        let body = (TAU * 110.0_f64.mul_add((-t * 42.0).exp(), 52.0) * t).sin() * (-t * 22.0).exp();
        amp * (body + (TAU * 2_200.0 * t).sin() * (-t * 320.0).exp() * 0.45)
    });
}

fn add_snare(pcm: &mut [f32], start: usize, amp: f64, seed: &mut u64) {
    let mut hp = 0.0_f64;
    add_lr(pcm, SR, start, 0.09, UNIT_LR, |t| {
        let w = next_noise(seed);
        let crisp = w - 0.55 * hp;
        hp = w;
        amp * ((TAU * 220.0 * t).sin() * (-t * 45.0).exp() * 0.7 + crisp * (-t * 52.0).exp() * 0.8)
    });
}

fn add_hat(pcm: &mut [f32], start: usize, amp: f64, seed: &mut u64) {
    let mut prev = 0.0_f64;
    add_lr(pcm, SR, start, 0.035, UNIT_LR, |t| {
        let w = next_noise(seed);
        let hp = w - 0.92 * prev;
        prev = w;
        amp * (hp * 0.7 + (TAU * 8_200.0 * t).sin() * 0.4) * (-t * 140.0).exp()
    });
}

fn add_chord(
    pcm: &mut [f32],
    rate: u32,
    start: usize,
    (dur, atk, dec, f0): (f64, f64, f64, f64),
    amp: f64,
) {
    add_lr(pcm, rate, start, dur, UNIT_LR, |t| {
        let env = (1.0 - (-t * atk).exp()) * (-t * dec).exp();
        let s = 0.4 * (TAU * f0 * t).sin()
            + 0.35 * (TAU * f0 * 2.0 * t).sin()
            + 0.3 * (TAU * f0 * 4.0 * t).sin()
            + 0.25 * (TAU * f0 * 8.0 * t).sin();
        amp * env * s
    });
}

fn analyse_pcm(pcm: &[f32], rate: u32, ch: usize, chunks: &[(usize, usize)]) -> TrackAnalysis {
    let (pools, sample_rate) = (pools(), NonZeroU32::new(rate).expect("rate"));
    // The empty beat detector needs no rate conversion. Percussion observes
    // the native source axis, independent of the detector's mono stream.
    let mut b = crate::AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
        .with_beat_config(
            crate::BeatAnalysisConfig::builder()
                .resampler_backend(RubatoBackend::default())
                .target_rate(rate)
                .build(),
        )
        .with_beat_detector(Box::new(EmptyDetector), GridParams::default());
    let (mut det, layout) = (
        b.take_detector().expect("the fixture detector builds"),
        if ch == 1 {
            ChannelLayout::MONO
        } else {
            ChannelLayout::STEREO
        },
    );
    let mut a = b
        .build(sample_rate, "perc".into(), 1, AnalysisDemand::BEAT)
        .expect("build");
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
            frame_offset: u64_at(from),
            media_origin: Some(Duration::ZERO),
            visible_origin: Some(Duration::ZERO),
            ..Default::default()
        };
        let buf = sample_buffer(&pools, &pcm[from * ch..to * ch]);
        a.push(&AudioChunk::new(info, buf), &mut extent, det.as_mut())
            .expect("push");
    }
    a.snapshot(det.as_mut(), true, Some(u64_at(pcm.len() / ch)))
        .expect("snap")
}

fn analyse_obs(
    pcm: &[f32],
    rate: u32,
    ch: usize,
    chunks: &[(usize, usize)],
) -> PercussionObservations {
    analyse_pcm(pcm, rate, ch, chunks)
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
    rate: u32,
    dur: f64,
    start: f64,
    beats: usize,
    mut place: impl FnMut(&mut [f32], usize, usize),
) -> (Vec<f32>, Vec<u64>) {
    let mut pcm = vec![0.0_f32; frame_at(rate, dur) * CH];
    let hits = (0..beats)
        .map(|beat| {
            let at = frame_at(rate, start + beat.to_f64().unwrap_or(0.0) * PERIOD_NOMINAL);
            place(&mut pcm, beat, at);
            u64_at(at)
        })
        .collect();
    (pcm, hits)
}

fn near_hit(
    events: &[PercussionEvent],
    target: u64,
    tol: u64,
    voice: impl Fn(&PercussionEvent) -> f32,
) -> f32 {
    events
        .iter()
        .filter(|e| e.frame().abs_diff(target) <= tol)
        .map(voice)
        .fold(0.0_f32, f32::max)
}

fn check_hits(obs: &PercussionObservations, fs: &[u64], voice: VoiceFn, min: f32) -> bool {
    fs.iter()
        .all(|&f| near_hit(obs.events(), f, HIT_TOL_FRAMES, voice) > min)
}

fn kick_snare_track(start_sec: f64, beats: usize, mut seed: u64) -> Vec<f32> {
    beat_track(SR, 6.0, start_sec, beats, |p, beat, at| {
        add_kick(p, SR, at, 0.7, UNIT_LR);
        if beat % 2 == 1 {
            add_snare(p, at, 0.6, &mut seed);
        }
    })
    .0
}

#[kithara::test(native)]
fn kickless_backbeat_with_hats_and_sustained_vowels_isolates_snare() {
    let (mut seed, mut snares, mut decoys) = (0x1234_5678_9abc_def0_u64, Vec::new(), Vec::new());
    let (pcm, _) = beat_track(SR, 9.0, 0.5, 16, |p, beat, at| {
        if beat % 4 == 1 || beat % 4 == 3 {
            add_snare(p, at, 0.7, &mut seed);
            snares.push(u64_at(at));
        } else {
            add_chord(p, SR, at, (0.35, 60.0, 1.2, 220.0), 0.45);
            decoys.push(u64_at(at));
        }
        let hat = at + frame_at(SR, 0.5 * PERIOD_NOMINAL);
        add_hat(p, hat, 0.75, &mut seed);
        decoys.push(u64_at(hat));
    });
    let obs = linear_obs(&pcm);
    let peak = |fs: &[u64], init, f: fn(f32, f32) -> f32| {
        fs.iter()
            .map(|&t| near_hit(obs.events(), t, HIT_TOL_FRAMES, PercussionEvent::snare))
            .fold(init, f)
    };
    let (min_s, max_d) = (
        peak(&snares, f32::INFINITY, f32::min),
        peak(&decoys, 0.0, f32::max),
    );
    assert!(
        obs.is_available() && min_s > 0.05 && max_d < min_s * 0.25,
        "{max_d} vs {min_s}"
    );
}

#[kithara::test(native)]
fn channel_layout_invariance_preserves_kick_snare_and_accent() {
    let mut seed = 0x55aa_1122_3344_5566_u64;
    let (mut k, mut s, mut a) = (Vec::new(), Vec::new(), Vec::new());
    let (src, _) = beat_track(SR, 9.0, 0.5, 16, |p, beat, at| {
        if beat % 4 == 0 {
            add_chord(p, SR, at, ACCENT_SHAPE, 0.8);
            a.push(u64_at(at));
        } else if beat % 2 == 1 {
            add_snare(p, at, 0.7, &mut seed);
            s.push(u64_at(at));
        } else {
            add_kick(p, SR, at, 0.75, UNIT_LR);
            k.push(u64_at(at));
        }
    });
    let mono: Vec<f32> = src.as_chunks::<CH>().0.iter().map(|p| p[0]).collect();
    let chunks = linear_chunks(mono.len(), CHUNK_FRAMES);
    let want = analyse_obs(&mono, SR, 1, &chunks);
    assert!(want.is_available() && check_hits(&want, &k, PercussionEvent::kick, 0.05));
    assert!(
        check_hits(&want, &s, PercussionEvent::snare, 0.05)
            && check_hits(&want, &a, PercussionEvent::accent, 0.05)
    );
    for (gl, gr) in [(1.0_f32, 1.0), (1.0, -1.0), (1.0, 0.0), (0.0, 1.0)] {
        let st: Vec<f32> = mono.iter().flat_map(|&v| [v * gl, v * gr]).collect();
        assert_eq!(analyse_obs(&st, SR, CH, &chunks), want);
    }
}

#[kithara::test(native)]
fn mixed_kick_and_snare_hit_preserves_both_voices_on_shared_axis() {
    let mut seed = 0xfeed_face_cafe_beef_u64;
    let (pcm, hits) = beat_track(SR, 5.0, 0.5, 6, |p, _, a| {
        add_kick(p, SR, a, 0.7, UNIT_LR);
        add_snare(p, a, 0.65, &mut seed);
    });
    let obs = linear_obs(&pcm);
    assert!(
        check_hits(&obs, &hits, PercussionEvent::kick, 0.03)
            && check_hits(&obs, &hits, PercussionEvent::snare, 0.03)
    );
}

#[kithara::test(native)]
fn low_rate_and_silent_sources_report_unavailable_or_empty_without_invention() {
    let low_pcm = vec![0.0_f32; 8_000 * 2 * CH];
    let low_obs = analyse_obs(&low_pcm, 8_000, CH, &[(0, low_pcm.len() / CH)]);
    assert!(!low_obs.is_available() && low_obs.is_empty());
    let obs = linear_obs(&vec![0.0_f32; frame_at(SR, 26.0) * CH]);
    assert!(obs.is_available() && obs.is_empty());
}

#[kithara::test(native)]
fn beat_only_demand_produces_percussion_without_energy_or_waveform() {
    let (pcm, _) = beat_track(SR, 5.0, 0.5, 6, |p, _, a| add_kick(p, SR, a, 0.7, UNIT_LR));
    let doc = analyse_pcm(&pcm, SR, CH, &linear_chunks(pcm.len() / CH, CHUNK_FRAMES));
    let obs = doc
        .beat()
        .and_then(BeatSnapshot::observations)
        .expect("obs");
    assert!(
        doc.waveform().is_none() && doc.energy().is_none() && obs.is_available() && !obs.is_empty()
    );
}

#[kithara::test(native)]
#[case::sequential(false, false)]
#[case::reverse(true, false)]
#[case::duplicates(false, true)]
fn chunk_size_and_arrival_order_preserve_bit_exact_percussion_observations(
    #[case] reverse: bool,
    #[case] duplicates: bool,
) {
    let pcm = kick_snare_track(0.5, 8, 0x0f1e_2d3c_4b5a_6978_u64);
    let frames = pcm.len() / CH;
    let want = analyse_obs(&pcm, SR, CH, &[(0, frames)]);
    let mut chunks = linear_chunks(frames, 1_537);
    if reverse {
        chunks.reverse();
    }
    if duplicates {
        chunks.extend_from_within(..6);
    }
    let got = analyse_obs(&pcm, SR, CH, &chunks);
    assert!(!want.is_empty() && !got.is_empty());
    assert_eq!(got, want);
}

#[kithara::test(native)]
fn long_right_run_before_short_left_run_matches_linear_delivery() {
    let pcm = kick_snare_track(0.25, 10, 0x9e37_79b9_7f4a_7c15_u64);
    let (frames, split) = (pcm.len() / CH, frame_at(SR, 0.75));
    let want = analyse_obs(&pcm, SR, CH, &[(0, frames)]);
    assert!(!want.is_empty() && analyse_obs(&pcm, SR, CH, &[(split, frames), (0, split)]) == want);
}

#[kithara::test(native)]
fn nonzero_start_long_run_flushes_left_edge_at_ending_snapshot() {
    let edge = frame_at(SR, 0.85);
    let (mut pcm, _) = beat_track(SR, 6.0, 1.5, 9, |p, _, a| add_kick(p, SR, a, 0.7, UNIT_LR));
    add_kick(&mut pcm, SR, edge, 0.8, UNIT_LR);
    let obs = analyse_obs(&pcm, SR, CH, &[(frame_at(SR, 0.75), pcm.len() / CH)]);
    assert!(check_hits(
        &obs,
        &[u64_at(edge)],
        PercussionEvent::kick,
        0.05
    ));
}

#[kithara::test(native)]
fn gain_ordering_avoids_saturation_across_voices() {
    let (mut seed, amps) = (0x2468_ace0_1357_9bdf_u64, [0.15_f64, 0.40, 0.80]);
    let mut pcm = vec![0.0_f32; frame_at(SR, 10.0) * CH];
    let hit = |i: usize| frame_at(SR, 0.5 + i.to_f64().unwrap_or(0.0));
    let [mut k, mut s, mut a] = [[0_u64; 3]; 3];
    for (i, &amp) in amps.iter().enumerate() {
        let (fk, fs, fa) = (hit(i), hit(i + 3), hit(i + 6));
        add_kick(&mut pcm, SR, fk, amp, UNIT_LR);
        add_snare(&mut pcm, fs, amp, &mut seed);
        add_chord(&mut pcm, SR, fa, ACCENT_SHAPE, amp);
        (k[i], s[i], a[i]) = (u64_at(fk), u64_at(fs), u64_at(fa));
    }
    let obs = linear_obs(&pcm);
    for (hits, voice) in [
        (k, PercussionEvent::kick as VoiceFn),
        (s, PercussionEvent::snare),
        (a, PercussionEvent::accent),
    ] {
        let v = hits.map(|f| near_hit(obs.events(), f, HIT_TOL_FRAMES, voice));
        assert!(
            v[0] > 0.0
                && v[0] < v[1]
                && v[1] < v[2]
                && v[2] < 3.5
                && v[1] > v[0] * 1.4
                && v[2] > v[1] * 1.3,
            "{v:?}"
        );
    }
}

#[kithara::test(native)]
fn equivalent_signals_match_across_supported_fft_lengths() {
    let measure = |rate: u32| {
        let (mut seed, ns) = (
            0x1357_2468_aaaa_5555_u64,
            (f64::from(rate) / f64::from(SR)).sqrt(),
        );
        let (mut k, mut s, mut a) = (Vec::new(), Vec::new(), Vec::new());
        let (pcm, _) = beat_track(rate, 9.0, 0.5, 16, |p, beat, at| {
            if beat % 4 == 0 {
                add_chord(p, rate, at, ACCENT_SHAPE, 0.7);
                a.push(u64_at(at));
            } else if beat % 2 == 1 {
                add_lr(p, rate, at, 0.09, UNIT_LR, |t| {
                    0.6 * ((TAU * 220.0 * t).sin() * (-t * 45.0).exp() * 0.7
                        + next_noise(&mut seed) * ns * (-t * 52.0).exp() * 0.8)
                });
                s.push(u64_at(at));
            } else {
                add_kick(p, rate, at, 0.7, UNIT_LR);
                k.push(u64_at(at));
            }
        });
        let obs = analyse_obs(&pcm, rate, CH, &linear_chunks(pcm.len() / CH, CHUNK_FRAMES));
        let tol = u64_at(frame_at(rate, 0.03));
        let avg = |fs: &[u64], v: VoiceFn| {
            fs.iter()
                .map(|&t| near_hit(obs.events(), t, tol, v))
                .sum::<f32>()
                / fs.len().to_f32().unwrap_or(1.0)
        };
        [
            avg(&k, PercussionEvent::kick),
            avg(&s, PercussionEvent::snare),
            avg(&a, PercussionEvent::accent),
        ]
    };
    let (r48, r96, r192) = (measure(48_000), measure(96_000), measure(192_000));
    for (rate, r) in [(22_050, measure(22_050)), (96_000, r96), (192_000, r192)] {
        for i in 0..3 {
            let rel = (r[i] - r48[i]).abs() / r48[i];
            assert!(
                r48[i] > 0.05 && r[i] > 0.05 && r[i] < 3.5 && rel <= 0.25,
                "{rate} v{i}: {r:?} vs {r48:?}"
            );
        }
    }
    assert!([r96, r192].iter().all(|r| {
        [0, 2]
            .iter()
            .all(|&i| (r[i] - r48[i]).abs() / r48[i] <= 0.10)
    }));
}

#[kithara::test(native)]
fn mixed_antiphase_kick_and_inphase_snare_survive_together() {
    let (mut seed, mut snares) = (0xcafe_babe_0102_0304_u64, Vec::new());
    let (pcm, kicks) = beat_track(SR, 9.0, 0.5, 16, |p, beat, at| {
        add_kick(p, SR, at, 0.75, (1.0, -1.0));
        if beat % 2 == 1 {
            add_snare(p, at, 0.7, &mut seed);
            snares.push(u64_at(at));
        }
    });
    let obs = linear_obs(&pcm);
    assert!(
        check_hits(&obs, &kicks, PercussionEvent::kick, 0.05)
            && check_hits(&obs, &snares, PercussionEvent::snare, 0.05)
    );
}

#[kithara::test(native)]
fn unrelated_opposite_channel_low_and_attack_do_not_invent_kick() {
    let (mut pcm, _) = beat_track(SR, 9.0, 0.5, 16, |p, _, at| {
        add_lr(p, SR, at, 0.14, (1.0, 0.0), |t| {
            0.7 * ((TAU * 75.0 * t).sin() + 0.6 * (TAU * 180.0 * t).sin()) * (-t * 22.0).exp()
        });
        add_lr(p, SR, at, 0.05, (0.0, 1.0), |t| {
            0.45 * (TAU * 2_200.0 * t).sin() * (-t * 320.0).exp()
        });
    });
    add_lr(&mut pcm, SR, 0, 4.25, (0.0, 1.0), |t| {
        0.5 * (t / 0.25).min(1.0) * ((4.25 - t) / 0.25).min(1.0) * (TAU * 90.0 * t).sin()
    });
    let obs = linear_obs(&pcm);
    assert!(obs.is_available() && obs.events().iter().all(|e| e.kick() == 0.0));
}

#[kithara::test(native)]
fn unrelated_opposite_channel_tonal_and_noise_do_not_invent_snare() {
    let mut seed = 0x1234_5678_9abc_def0_u64;
    let (mut pcm, _) = beat_track(SR, 9.0, 0.5, 16, |p, _, at| {
        add_lr(p, SR, at, 0.09, (1.0, 0.0), |t| {
            0.7 * ((TAU * 220.0 * t).sin() * (-t * 45.0).exp() * 0.7
                + (TAU * 2_200.0 * t).sin() * (-t * 52.0).exp() * 0.8)
        });
    });
    add_lr(&mut pcm, SR, 0, 8.5, (0.0, 1.0), |t| {
        0.04 * (t / 0.25).min(1.0) * ((8.5 - t) / 0.25).min(1.0) * next_noise(&mut seed)
    });
    let obs = linear_obs(&pcm);
    assert!(obs.is_available() && obs.events().iter().all(|e| e.snare() == 0.0));
}

fn sec_frame(t: f64) -> u64 {
    u64_at(frame_at(SR, t))
}

fn beat_sec(i: usize, period: f64) -> f64 {
    0.5 + i.to_f64().unwrap_or(0.0) * period
}

fn steady_nn_beats_meter(
    count: usize,
    period: f64,
    beats_per_bar: usize,
    bias_sec: impl Fn(usize) -> f64,
) -> (Vec<Mark>, Vec<Mark>) {
    let beats: Vec<_> = (0..count)
        .map(|i| {
            (
                sec_frame(beat_sec(i, period) + bias_sec(i)),
                Some(WITNESS_MARK_CONFIDENCE),
            )
        })
        .collect();
    let downbeats: Vec<_> = beats.iter().step_by(beats_per_bar).copied().collect();
    (beats, downbeats)
}

fn steady_nn_beats(
    count: usize,
    period: f64,
    bias_sec: impl Fn(usize) -> f64,
) -> (Vec<Mark>, Vec<Mark>) {
    steady_nn_beats_meter(count, period, WITNESS_BEATS_PER_BAR, bias_sec)
}

fn kick_events(frames: impl IntoIterator<Item = u64>) -> Vec<PercussionEvent> {
    let amp = PercussionEvent::encode_amp(WITNESS_KICK_AMP);
    frames
        .into_iter()
        .map(|f| PercussionEvent::from_raw(f, [amp, 0, 0]))
        .collect()
}

fn triplet_kicks(count: usize, period: f64) -> Vec<PercussionEvent> {
    kick_events((0..count).flat_map(|i| {
        let b = beat_sec(i, period);
        [
            sec_frame(b + period / 3.0),
            sec_frame(b + 2.0 * period / 3.0),
        ]
    }))
}

struct WitnessCase {
    bpm: f64,
    beats: Vec<Mark>,
    downbeats: Vec<Mark>,
    events: Vec<PercussionEvent>,
    extent: u64,
    rate: u32,
    origin: Duration,
}

impl WitnessCase {
    fn new(
        beats: Vec<Mark>,
        downbeats: Vec<Mark>,
        events: Vec<PercussionEvent>,
        extent: u64,
    ) -> Self {
        Self {
            bpm: BPM_NOMINAL,
            beats,
            downbeats,
            events,
            extent,
            rate: SR,
            origin: Duration::ZERO,
        }
    }

    fn build(&self, cov: RangeSet<u64>, regions: Vec<FitRegion>) -> TrackAnalysis {
        let art = if regions.is_empty() {
            BeatArtifact::new(self.bpm, self.beats.clone(), self.downbeats.clone())
        } else {
            BeatArtifact::with_regions(
                self.bpm,
                self.beats.clone(),
                self.downbeats.clone(),
                regions,
            )
        };
        let mut snap = BeatSnapshot::new(art, BeatState::Final, Vec::new());
        snap.set_observations(Some(PercussionObservations::new(
            self.events.clone(),
            self.extent,
            true,
        )));
        TrackAnalysis::builder()
            .token(WITNESS_TOKEN.into())
            .revision(WITNESS_REVISION)
            .source_sample_rate(NonZeroU32::new(self.rate).expect("nonzero"))
            .media_origin(self.origin)
            .extent(self.extent)
            .coverage(cov)
            .settled(true)
            .fingerprint(
                AnalysisFingerprint::builder()
                    .beat(WITNESS_BEAT_TAG)
                    .build(),
            )
            .beat(snap)
            .build()
    }

    fn full(&self) -> TrackAnalysis {
        self.build(std::iter::once(0..self.extent).collect(), Vec::new())
    }

    fn gap(&self, split: u64, gap: u64) -> TrackAnalysis {
        let mut cov: RangeSet<u64> = std::iter::once(0_u64..split).collect();
        if split + gap < self.extent {
            cov.insert(split + gap..self.extent);
        }
        self.build(cov, Vec::new())
    }

    fn split(&self, split: u64) -> TrackAnalysis {
        self.build(
            std::iter::once(0..self.extent).collect(),
            vec![
                FitRegion::new(0, split, 1.0),
                FitRegion::new(split, self.extent, 1.0),
            ],
        )
    }
}

fn period_witness(doc: &TrackAnalysis) -> Option<&crate::PeriodWitness> {
    doc.beat().and_then(BeatSnapshot::period_witness)
}

fn beat_at(doc: &TrackAnalysis, ordinal: i64) -> f64 {
    doc.grid()
        .expect("grid")
        .as_raw()
        .beats
        .iter()
        .find(|b| b.ordinal == ordinal)
        .expect("anchor beat")
        .at
}

fn central_anchor_beat(doc: &TrackAnalysis, count: usize) -> kithara_beat::GridBeat {
    let grid = doc.grid().expect("grid");
    let phase = grid
        .as_raw()
        .meter
        .expect("meter")
        .origin_beat_ordinal
        .rem_euclid(4);
    let measured: Vec<_> = grid
        .as_raw()
        .beats
        .iter()
        .copied()
        .filter(|b| b.ordinal >= 0 && b.ordinal < i64::try_from(count).expect("count"))
        .collect();
    let mid_2x = measured.first().expect("first").at + measured.last().expect("last").at;
    measured
        .windows(16)
        .filter(|w| w[0].ordinal.rem_euclid(4) == phase)
        .min_by(|a, b| {
            let da = (a[0].at + a[15].at - mid_2x).abs();
            let db = (b[0].at + b[15].at - mid_2x).abs();
            da.total_cmp(&db)
                .then_with(|| a[0].ordinal.cmp(&b[0].ordinal))
        })
        .expect("central bar window")[0]
}

#[kithara::test(native)]
fn witness_fixture_states_its_synthetic_source_provenance() {
    let count = 48_usize;
    let extent = sec_frame(26.0);
    let (beats, downbeats) = steady_nn_beats(count, PERIOD_NOMINAL, |_| 0.0);
    let events = kick_events((0..count).map(|i| sec_frame(beat_sec(i, PERIOD_REFINED))));
    let case = WitnessCase::new(beats.clone(), downbeats.clone(), events.clone(), extent);

    let beat_frames = frame_at(SR, PERIOD_NOMINAL);
    let marks: Vec<Mark> = (1..=count)
        .map(|i| (u64_at(i * beat_frames), Some(WITNESS_MARK_CONFIDENCE)))
        .collect();
    assert_eq!(beats, marks);
    let bar_frames: Vec<u64> = (0..count / WITNESS_BEATS_PER_BAR)
        .map(|bar| u64_at((bar * WITNESS_BEATS_PER_BAR + 1) * beat_frames))
        .collect();
    assert_eq!(
        downbeats
            .iter()
            .map(|&(frame, _)| frame)
            .collect::<Vec<_>>(),
        bar_frames
    );

    let event_frames: Vec<u64> = events.iter().map(PercussionEvent::frame).collect();
    assert_eq!(event_frames.len(), count);
    assert_eq!(event_frames.first(), Some(&24_000));
    assert_eq!(event_frames.last(), Some(&1_149_744));
    assert_eq!(sec_frame(beat_sec(1, PERIOD_REFINED)), 47_952);
    let kick_voice = PercussionEvent::encode_amp(WITNESS_KICK_AMP);
    assert!(
        events
            .iter()
            .all(|event| event.raw_voices() == [kick_voice, 0, 0])
    );

    let full = case.full();
    assert_eq!(full.source_sample_rate().get(), SR);
    assert_eq!(full.media_origin(), Some(Duration::ZERO));
    assert_eq!(full.extent(), Some(extent));
    assert_eq!(full.token().as_str(), WITNESS_TOKEN);
    assert_eq!(full.revision(), WITNESS_REVISION);
    assert_eq!(full.fingerprint().beat(), Some(WITNESS_BEAT_TAG));
    assert!(full.is_settled() && full.is_complete());
    assert!(full.missing().is_empty());

    let artifact = full.beat().expect("beat artifact").artifact();
    assert_eq!(artifact.bpm(), BPM_NOMINAL);
    let mark_frames: Vec<u64> = marks.iter().map(|&(frame, _)| frame).collect();
    assert_eq!(artifact.beats().to_vec(), mark_frames);
    assert_eq!(artifact.downbeats().to_vec(), bar_frames);
    let observations = full
        .beat()
        .expect("beat artifact")
        .observations()
        .expect("percussion observations");
    assert!(observations.is_available());
    assert_eq!(observations.observed_frames(), extent);
    assert_eq!(observations.events(), events.as_slice());

    let split = sec_frame(beat_sec(32, PERIOD_REFINED));
    let gap_doc = case.gap(split, 100);
    assert!(!gap_doc.is_complete());
    assert_eq!(gap_doc.missing(), vec![split..split + 100]);
    let split_doc = case.split(split);
    assert!(split_doc.missing().is_empty());
    let regions = split_doc
        .beat()
        .expect("beat artifact")
        .artifact()
        .regions();
    assert_eq!(regions.len(), 2);
    assert_eq!(
        (regions[0].start_frame(), regions[0].end_frame()),
        (0, split)
    );
    assert_eq!(
        (regions[1].start_frame(), regions[1].end_frame()),
        (split, extent)
    );

    assert_eq!(PERIOD_WITNESS_WINDOWS * PERIOD_WITNESS_MIN_WINDOW_BEATS, 48);
    assert_eq!(PERIOD_WITNESS_MIN_COHERENCE, 0.80);
    assert_eq!(PERIOD_WITNESS_MAX_SPREAD_SECONDS, 0.010);
}

#[kithara::test(native)]
fn period_witness_refines_steady_clock_within_one_percent_without_moving_central_anchor() {
    let count = 64_usize;
    let extent = sec_frame(36.0);
    let (beats, downbeats) = steady_nn_beats(count, PERIOD_NOMINAL, |_| 0.0);
    let events = kick_events((0..count).map(|i| sec_frame(beat_sec(i, PERIOD_REFINED))));
    let base = WitnessCase::new(beats.clone(), downbeats.clone(), Vec::new(), extent).full();
    let base_grid = base.grid().expect("base grid");
    assert!((base_grid.as_raw().bpm - BPM_NOMINAL).abs() < 0.01);
    let base_meter = base_grid.as_raw().meter.expect("base meter");
    let base_anchor = central_anchor_beat(&base, count);

    let doc = WitnessCase::new(beats, downbeats, events, extent).full();
    let witness = period_witness(&doc).expect("witness confirmed");
    assert!(f64::from(witness.coherence()) >= 0.80);
    assert!(f64::from(witness.spread_seconds()) <= 0.010);
    assert_eq!(witness.harmonic(), 1);
    let grid = doc.grid().expect("refined grid");
    assert!(
        (grid.as_raw().bpm - BPM_REFINED).abs() < 0.02,
        "got bpm {}",
        grid.as_raw().bpm
    );
    assert_eq!(grid.as_raw().meter, Some(base_meter));
    assert_eq!(beat_at(&doc, base_anchor.ordinal), base_anchor.at);
}

#[kithara::test(native)]
fn strong_central_window_only_does_not_confirm_global_period() {
    let count = 96_usize;
    let extent = sec_frame(52.0);
    let (beats, downbeats) = steady_nn_beats(count, PERIOD_NOMINAL, |_| 0.0);
    let events = kick_events((0..count).map(|i| {
        let off = if (32..64).contains(&i) {
            0.0
        } else if i % 2 == 0 {
            0.11
        } else {
            -0.11
        };
        sec_frame(beat_sec(i, PERIOD_NOMINAL) + off)
    }));
    let doc = WitnessCase::new(beats, downbeats, events, extent).full();
    assert_eq!(period_witness(&doc), None);
}

#[kithara::test(native)]
fn forty_eight_regular_quarters_confirm_the_period_that_forty_seven_cannot() {
    let extent = sec_frame(26.0);
    let (beats47, downbeats47) = steady_nn_beats(47, PERIOD_NOMINAL, |_| 0.0);
    let (beats48, downbeats48) = steady_nn_beats(48, PERIOD_NOMINAL, |_| 0.0);
    let hits47 = kick_events((0..47).map(|i| sec_frame(beat_sec(i, PERIOD_NOMINAL))));
    let hits48 = kick_events((0..48).map(|i| sec_frame(beat_sec(i, PERIOD_NOMINAL))));

    let quiet47 = WitnessCase::new(beats47.clone(), downbeats47.clone(), Vec::new(), extent);
    let base47 = quiet47.full();
    let doc47 = WitnessCase::new(beats47, downbeats47, hits47, extent).full();
    assert_eq!(period_witness(&doc47), None);
    let base_raw47 = base47.grid().expect("base grid").as_raw();
    let raw47 = doc47.grid().expect("grid").as_raw();
    assert_eq!(raw47.bpm, base_raw47.bpm);
    assert_eq!(raw47.meter, base_raw47.meter);
    assert_eq!(raw47.beats, base_raw47.beats);

    let quiet48 = WitnessCase::new(beats48.clone(), downbeats48.clone(), Vec::new(), extent);
    let base48 = quiet48.full();
    let base_raw48 = base48.grid().expect("base grid").as_raw();
    let anchor = central_anchor_beat(&base48, 48);
    let doc48 = WitnessCase::new(beats48, downbeats48, hits48, extent).full();
    let witness = period_witness(&doc48).expect("witness confirmed");
    assert_eq!(witness.harmonic(), 1);
    assert!(f64::from(witness.coherence()) >= PERIOD_WITNESS_MIN_COHERENCE);
    assert!(f64::from(witness.spread_seconds()) <= PERIOD_WITNESS_MAX_SPREAD_SECONDS);
    assert!((witness.bpm() - BPM_NOMINAL).abs() < 0.01);
    let raw48 = doc48.grid().expect("refined grid").as_raw();
    assert!((raw48.bpm - BPM_NOMINAL).abs() < 0.01);
    assert_eq!(raw48.meter, base_raw48.meter);
    assert_eq!(beat_at(&doc48, anchor.ordinal), anchor.at);
}

#[kithara::test(native)]
fn drifting_tempo_does_not_confirm_global_period() {
    let count = 96_usize;
    let extent = sec_frame(54.0);
    let (beats, downbeats) = steady_nn_beats(count, PERIOD_NOMINAL, |_| 0.0);
    let mut t = 0.5_f64;
    let kick_times: Vec<_> = (0..count)
        .map(|i| {
            let f = sec_frame(t);
            let frac = i.to_f64().unwrap_or(0.0) / count.to_f64().unwrap_or(1.0);
            t += 60.0 / (118.0 + 4.0 * frac);
            f
        })
        .collect();
    let doc = WitnessCase::new(beats, downbeats, kick_events(kick_times), extent).full();
    assert_eq!(period_witness(&doc), None);
}

#[kithara::test(native)]
fn multimodal_thirty_ms_dispersion_is_rejected_even_with_equal_window_means() {
    let count = 96_usize;
    let extent = sec_frame(52.0);
    let (beats, downbeats) = steady_nn_beats(count, PERIOD_NOMINAL, |_| 0.0);
    let events = kick_events((0..count).map(|i| {
        let jitter = if i % 2 == 0 { 0.030 } else { -0.030 };
        sec_frame(beat_sec(i, PERIOD_NOMINAL) + jitter)
    }));
    let doc = WitnessCase::new(beats, downbeats, events, extent).full();
    assert_eq!(period_witness(&doc), None);
}

#[kithara::test(native)]
fn triplet_and_swung_harmonics_refine_period_without_changing_octave_or_anchor() {
    let count = 64_usize;
    let extent = sec_frame(36.0);
    let (beats, downbeats) = steady_nn_beats(count, PERIOD_NOMINAL, |_| 0.0);
    let events = triplet_kicks(count, PERIOD_REFINED);
    let base = WitnessCase::new(beats.clone(), downbeats.clone(), Vec::new(), extent).full();
    let base_grid = base.grid().expect("base grid");
    assert!((base_grid.as_raw().bpm - BPM_NOMINAL).abs() < 0.01);
    let base_meter = base_grid.as_raw().meter.expect("meter");
    let base_anchor = central_anchor_beat(&base, count);

    let doc = WitnessCase::new(beats, downbeats, events, extent).full();
    let witness = period_witness(&doc).expect("triplet witness");
    assert!(
        matches!(witness.harmonic(), 3 | 6),
        "got harmonic {}",
        witness.harmonic()
    );
    assert!(
        (witness.bpm() - BPM_REFINED).abs() < 0.05,
        "got bpm {}",
        witness.bpm()
    );
    let grid = doc.grid().expect("refined grid");
    assert!(
        (grid.as_raw().bpm - BPM_REFINED).abs() < 0.05,
        "got bpm {}",
        grid.as_raw().bpm
    );
    assert_eq!(grid.as_raw().meter, Some(base_meter));
    assert_eq!(beat_at(&doc, base_anchor.ordinal), base_anchor.at);
}

#[kithara::test(native)]
fn unknown_meter_confirms_quarter_period_without_inventing_bar_anchor() {
    let count = 64_usize;
    let extent = sec_frame(36.0);
    let (beats, _) = steady_nn_beats(count, PERIOD_NOMINAL, |_| 0.0);
    let events = kick_events((0..count).map(|i| sec_frame(beat_sec(i, PERIOD_REFINED))));
    let doc = WitnessCase::new(beats, Vec::new(), events, extent).full();
    let witness = period_witness(&doc).expect("witness without meter");
    assert!((witness.bpm() - BPM_REFINED).abs() < 0.02);
    assert_eq!(doc.grid().expect("grid").as_raw().meter, None);
}

#[kithara::test(native)]
fn fit_region_split_and_coverage_gap_block_cross_boundary_confirmation() {
    let count = 64_usize;
    let extent = sec_frame(36.0);
    let (beats, downbeats) = steady_nn_beats(count, PERIOD_REFINED, |_| 0.0);
    let events = kick_events((0..count).map(|i| sec_frame(beat_sec(i, PERIOD_REFINED))));
    let mid = sec_frame(beat_sec(32, PERIOD_REFINED));
    let case = WitnessCase::new(beats, downbeats, events, extent);
    assert_eq!(period_witness(&case.gap(mid, 100)), None);
    assert_eq!(period_witness(&case.split(mid)), None);
}

#[kithara::test(native)]
fn long_span_high_harmonic_confirms_period_without_lobe_aliasing() {
    let count = 360_usize;
    let extent = sec_frame(185.0);
    let (beats, downbeats) = steady_nn_beats(count, PERIOD_LONG_TRUE, |i| {
        let frac = i.to_f64().unwrap_or(0.0) / (count - 1).to_f64().unwrap_or(1.0);
        0.012 * (1.0 - 2.0 * frac)
    });
    let doc = WitnessCase::new(
        beats,
        downbeats,
        triplet_kicks(count, PERIOD_LONG_TRUE),
        extent,
    )
    .full();
    let witness = period_witness(&doc).expect("long-span triplet witness");
    assert!(
        matches!(witness.harmonic(), 3 | 6),
        "got harmonic {}",
        witness.harmonic()
    );
    let grid = doc.grid().expect("refined grid");
    assert!(
        (grid.as_raw().bpm - BPM_LONG_TRUE).abs() < 0.01,
        "got bpm {} vs {BPM_LONG_TRUE}",
        grid.as_raw().bpm
    );
}

#[kithara::test(native)]
fn long_split_stretch_with_conflicting_second_segment_does_not_confirm_global_period() {
    let count = 112_usize;
    let extent = sec_frame(60.0);
    let (beats, downbeats) = steady_nn_beats(count, PERIOD_NOMINAL, |_| 0.0);
    let events = kick_events((0..count).map(|i| {
        let off = if i < 64 {
            0.0
        } else if i % 2 == 0 {
            0.11
        } else {
            -0.11
        };
        sec_frame(beat_sec(i, PERIOD_LONG_TRUE) + off)
    }));
    let split = sec_frame(beat_sec(64, PERIOD_NOMINAL));
    let case = WitnessCase::new(beats, downbeats, events, extent);
    let (doc_gap, doc_split) = (case.gap(split, 100), case.split(split));
    assert_eq!(period_witness(&doc_gap), None);
    assert!((doc_gap.grid().expect("gap grid").as_raw().bpm - BPM_NOMINAL).abs() < 0.01);
    assert_eq!(period_witness(&doc_split), None);
    assert!((doc_split.grid().expect("split grid").as_raw().bpm - BPM_NOMINAL).abs() < 0.01);

    let var_extent = sec_frame(50.0);
    let p_fast = 60.0 / 128.0;
    let var_t = |i: usize| {
        if i < 64 {
            beat_sec(i, PERIOD_NOMINAL)
        } else {
            beat_sec(64, PERIOD_NOMINAL) + (i - 64).to_f64().unwrap_or(0.0) * p_fast
        }
    };
    let var_beats: Vec<_> = (0..96_usize)
        .map(|i| (sec_frame(var_t(i)), Some(0.95_f32)))
        .collect();
    let var_downbeats: Vec<_> = var_beats.iter().step_by(4).copied().collect();
    let var_events = kick_events((0..96_usize).map(|i| {
        let off = if i < 64 {
            0.0
        } else if i % 2 == 0 {
            0.11
        } else {
            -0.11
        };
        sec_frame(var_t(i) + off)
    }));
    let doc_multi = WitnessCase::new(var_beats, var_downbeats, var_events, var_extent).full();
    assert_eq!(period_witness(&doc_multi), None);
}

#[kithara::test(native)]
fn right_boundary_observation_on_uncovered_or_next_region_frame_is_excluded() {
    let count = 64_usize;
    let extent = sec_frame(36.0);
    let (beats, downbeats) = steady_nn_beats(count, PERIOD_NOMINAL, |_| 0.0);
    let quiet = PercussionEvent::encode_amp(0.25);
    let loud = PercussionEvent::encode_amp(3.5);
    let mut events: Vec<_> = (0..count)
        .map(|i| PercussionEvent::from_raw(sec_frame(beat_sec(i, PERIOD_REFINED)), [quiet, 0, 0]))
        .collect();
    let boundary = beats[count - 1].0 + sec_frame(0.25 * PERIOD_REFINED);
    events.push(PercussionEvent::from_raw(boundary, [loud, 0, 0]));
    let case = WitnessCase::new(beats, downbeats, events, extent);
    assert_eq!(period_witness(&case.full()), None);
    assert!(period_witness(&case.gap(boundary, extent)).is_some());
    assert!(period_witness(&case.split(boundary)).is_some());
}

#[kithara::test(native)]
fn period_witness_rejects_retiming_when_retained_original_inliers_drop_below_three_quarters() {
    let count = 48_usize;
    let extent = sec_frame(28.0);
    let p_nom = PERIOD_NOMINAL;
    let p_new = 0.4956;
    let pin = 24_i64;
    let pin_at = beat_sec(24, p_nom);
    let new_t = |i: usize| {
        let d = i64::try_from(i).expect("ord") - pin;
        pin_at + d.to_f64().unwrap_or(0.0) * p_new
    };
    let beats: Vec<_> = (0..count)
        .map(|i| {
            let t = if i < 6 {
                new_t(i) + 0.018
            } else if i < 42 {
                beat_sec(i, p_nom)
            } else {
                new_t(i) - 0.018
            };
            (sec_frame(t), Some(0.95_f32))
        })
        .collect();
    let base = WitnessCase::new(beats.clone(), Vec::new(), Vec::new(), extent).full();
    let base_grid = base.grid().expect("base grid");
    assert!(
        (base_grid.as_raw().bpm - BPM_NOMINAL).abs() < 0.01,
        "got bpm {}",
        base_grid.as_raw().bpm
    );
    let rate = f64::from(SR);
    let (mut old_inliers, mut new_inliers, mut retained) = (0_usize, 0_usize, 0_usize);
    for (idx, (&(frame, _), beat)) in beats.iter().zip(&base_grid.as_raw().beats).enumerate() {
        let obs = frame.to_f64().unwrap_or(0.0) / rate;
        let was_in = (obs - beat.at).abs() <= 0.04;
        let is_in = (obs - new_t(idx)).abs() <= 0.04;
        old_inliers += usize::from(was_in);
        new_inliers += usize::from(is_in);
        retained += usize::from(was_in && is_in);
    }
    assert_eq!(old_inliers, 36);
    assert_eq!(new_inliers, 31);
    assert_eq!(retained, 19);

    let events = kick_events((0..count).map(|i| sec_frame(new_t(i))));
    let doc = WitnessCase::new(beats, Vec::new(), events, extent).full();
    assert_eq!(period_witness(&doc), None);
}

#[kithara::test(native)]
fn period_witness_generalizes_across_meters_tempos_swing_and_ghost_notes() {
    let count = 60_usize;
    let strong = PercussionEvent::encode_amp(1.0);
    let ghost = PercussionEvent::encode_amp(0.15);

    let cases: &[(usize, f64, f64, u8, bool)] = &[
        (2, 72.0, 72.108, 1, false),
        (3, 96.0, 95.856, 2, true),
        (5, 148.0, 148.222, 1, false),
        (4, 174.0, 173.739, 3, false),
    ];
    for &(meter_num, bpm_nom, bpm_true, expected_h, ghost_eighths) in cases {
        let p_nom = 60.0 / bpm_nom;
        let p_true = 60.0 / bpm_true;
        let extent = sec_frame(1.0 + count.to_f64().unwrap_or(0.0) * p_nom);
        let (beats, downbeats) = steady_nn_beats_meter(count, p_nom, meter_num, |_| 0.0);
        let mut events = Vec::new();
        let mut push = |t, a| events.push(PercussionEvent::from_raw(sec_frame(t), [a, 0, 0]));
        for i in 0..count {
            let base_t = beat_sec(i, p_true);
            push(base_t, strong);
            if ghost_eighths {
                push(base_t + 0.31 * p_true, ghost);
                push(base_t + 0.5 * p_true, strong);
            } else if expected_h == 3 {
                push(base_t + (2.0 / 3.0) * p_true, strong);
            }
        }
        events.sort_by_key(PercussionEvent::frame);

        let mut case = WitnessCase::new(beats, downbeats, Vec::new(), extent);
        case.bpm = bpm_nom;
        let base = case.full();
        let base_anchor = (meter_num == 4).then(|| central_anchor_beat(&base, count));
        case.events = events;
        let doc = case.full();
        let witness = period_witness(&doc)
            .unwrap_or_else(|| panic!("witness expected for {meter_num}/4 @ {bpm_nom}"));
        assert_eq!(witness.harmonic(), expected_h, "meter {meter_num}/4");
        assert!(
            (witness.bpm() - bpm_true).abs() < 0.02 && (witness.bpm() - bpm_nom).abs() > 0.05,
            "meter {meter_num}/4 got bpm {} vs {bpm_true} (nom {bpm_nom})",
            witness.bpm()
        );
        let grid = doc.grid().expect("grid");
        assert_eq!(
            grid.as_raw().meter.expect("meter").beats_per_bar.get(),
            u16::try_from(meter_num).expect("meter u16")
        );
        if let Some(anchor) = base_anchor {
            assert_eq!(beat_at(&doc, anchor.ordinal), anchor.at);
        }
    }
}
