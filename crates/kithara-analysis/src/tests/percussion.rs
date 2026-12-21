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

use crate::{
    AnalysisDemand, BeatSnapshot, PercussionEvent, PercussionObservations, TrackAnalysis,
    analyzer::Extent,
    beat::{BeatDetector, GridParams, RawBeats},
};

const SR: u32 = 48_000;
const CH: usize = 2;
const CHUNK_FRAMES: usize = 4_096;
const PERIOD_NOMINAL: f64 = 0.5;
const HIT_TOL_FRAMES: u64 = 1_440;
const ACCENT_SHAPE: (f64, f64, f64, f64) = (0.22, 180.0, 12.0, 165.0);
const UNIT_LR: (f64, f64) = (1.0, 1.0);

type VoiceFn = fn(&PercussionEvent) -> f32;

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
        b.take_detector(),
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
