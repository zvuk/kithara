#![cfg(feature = "dsp")]

mod common;

use common::{WINDOW, f_measure, fixture, load_golden, load_pcm_fixture, report};
use kithara_beat::{SpectralBeats, Tempo};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::cast::ToPrimitive;

const MIN_F: f64 = 0.85;

/// How far a beat's confidence may move and still match its reference.
const CONFIDENCE_TOLERANCE: f32 = 1e-3;

/// Set to record the spectral references instead of checking them.
const UPDATE_REFERENCE: &str = "KITHARA_BEAT_UPDATE_REFERENCE";

struct Pass;

impl Pass {
    const KEPT_SECONDS: usize = 28;
    const RATE: usize = 22_050;
    const READY_SECONDS: usize = 32;
    const WINDOW_SECONDS: usize = 30;
}

struct Window {
    beats: Vec<f32>,
    at: f64,
    until: f64,
    marks: Vec<(u32, f32)>,
}

fn seconds(frames: usize) -> f64 {
    frames.to_f64().unwrap_or(f64::MAX) / Pass::RATE.to_f64().unwrap_or(1.0)
}

fn tempo(beats: &[f32]) -> Option<f64> {
    let mut gaps: Vec<f64> = beats
        .windows(2)
        .map(|pair| f64::from(pair[1] - pair[0]))
        .collect();
    gaps.sort_by(f64::total_cmp);
    let median = gaps.get(gaps.len() / 2)?;
    (*median > 0.0).then(|| 60.0 / median)
}

fn between(beats: &[f32], from: f64, until: f64) -> Vec<f32> {
    beats
        .iter()
        .copied()
        .filter(|at| f64::from(*at) >= from && f64::from(*at) < until)
        .collect()
}

fn windows(pcm: &[f32], from: usize) -> Vec<Window> {
    let detector =
        SpectralBeats::new(pools(), Tempo::default()).expect("the novelty FFT length is supported");
    let mut out = Vec::new();
    let mut at = from;
    while at < pcm.len() {
        let available = pcm.len() - at;
        let full = available >= Pass::READY_SECONDS * Pass::RATE;
        let end = if full {
            at + Pass::WINDOW_SECONDS * Pass::RATE
        } else {
            pcm.len()
        };
        let kept = seconds(if full {
            Pass::KEPT_SECONDS * Pass::RATE
        } else {
            available
        });
        let raw = detector
            .analyze(&pcm[at..end])
            .expect("the analysis fits the region");
        assert!(
            raw.downbeats.is_empty(),
            "this tracker does not establish bar starts"
        );

        let start = seconds(at);
        out.push(Window {
            at: start,
            until: start + kept,
            beats: raw
                .beats
                .iter()
                .filter(|mark| mark.at.is_finite() && mark.at >= 0.0 && f64::from(mark.at) < kept)
                .map(|mark| mark.at + start.to_f32().unwrap_or(f32::MAX))
                .collect(),
            marks: raw
                .beats
                .iter()
                .map(|mark| (mark.at.to_bits(), mark.confidence))
                .collect(),
        });

        if !full {
            break;
        }
        at += Pass::KEPT_SECONDS * Pass::RATE;
    }
    out
}

fn shown(value: Option<f64>, digits: usize) -> String {
    value.map_or_else(|| "-".to_owned(), |value| format!("{value:.digits$}"))
}

fn offender(windows: &[Window], golden: &[f32]) -> Option<(f64, f64, f64)> {
    /// Tempo ratios that put the grid on a metrical level of its own.
    const MULTIPLES: [f64; 6] = [0.5, 2.0 / 3.0, 0.75, 4.0 / 3.0, 1.5, 2.0];

    /// How close to a ratio counts as being on that level.
    const NEAR: f64 = 0.05;

    let mut found = None;
    for window in windows {
        let reference = tempo(&between(golden, window.at, window.until));
        let measured = tempo(&window.beats);
        let level = measured
            .zip(reference)
            .map(|(measured, reference)| measured / reference);
        eprintln!(
            "  window at {:6.1}s: {:>7} BPM, reference {:>7} BPM, level {:>6}",
            window.at,
            shown(measured, 2),
            shown(reference, 2),
            shown(level, 3),
        );
        if let Some(level) = level
            && let Some(multiple) = MULTIPLES
                .into_iter()
                .find(|multiple| (level / multiple - 1.0).abs() <= NEAR)
            && found.is_none()
        {
            found = Some((window.at, level, multiple));
        }
    }
    found
}

fn parity(pcm: &[f32], name: &str, from_seconds: usize) {
    let golden = load_golden(&fixture(name));
    assert!(
        golden.downbeats.is_empty(),
        "this reference records beats alone"
    );
    let windows = windows(pcm, from_seconds * Pass::RATE);
    let covered = windows.last().map_or(0.0, |window| window.until);

    let detected: Vec<f32> = windows
        .iter()
        .flat_map(|w| w.beats.iter().copied())
        .collect();
    let reference = between(&golden.beats, seconds(from_seconds * Pass::RATE), covered);

    let score = f_measure(&reference, &detected, WINDOW);
    report("beats", &score);
    let offender = offender(&windows, &golden.beats);

    if let Some((at, level, multiple)) = offender {
        panic!(
            "the window at {at:.1}s reads {level:.3} times the reference tempo there, its {multiple:.3} multiple"
        );
    }
    assert!(
        score.f_measure >= MIN_F,
        "beat F-measure {:.4} < {MIN_F} @ {WINDOW}s vs {name}",
        score.f_measure,
    );
}

/// Checks every window's raw beats against `name`: positions bit for bit,
/// confidence within [`CONFIDENCE_TOLERANCE`]. With [`UPDATE_REFERENCE`] set it
/// records the reference instead.
fn reference(pcm: &[f32], name: &str, from_seconds: usize) {
    let marks: Vec<Vec<(u32, f32)>> = windows(pcm, from_seconds * Pass::RATE)
        .into_iter()
        .map(|window| window.marks)
        .collect();
    let path = fixture(name);
    if std::env::var_os(UPDATE_REFERENCE).is_some() {
        let text = serde_json::to_string(&marks).expect("beat marks serialize");
        std::fs::write(&path, text)
            .unwrap_or_else(|error| panic!("failed to write {}: {error}", path.display()));
        return;
    }

    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read reference {}: {error}", path.display()));
    let expected: Vec<Vec<(u32, f32)>> = serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("failed to parse reference {}: {error}", path.display()));
    assert_eq!(
        marks.len(),
        expected.len(),
        "window count differs from {name}"
    );
    for (index, (got, want)) in marks.iter().zip(&expected).enumerate() {
        let positions = |marks: &[(u32, f32)]| marks.iter().map(|(at, _)| *at).collect::<Vec<_>>();
        assert_eq!(
            positions(got),
            positions(want),
            "beat positions differ in window {index} of {name}"
        );
        for ((_, confidence), (_, recorded)) in got.iter().zip(want) {
            assert!(
                (confidence - recorded).abs() <= CONFIDENCE_TOLERANCE,
                "confidence {confidence} differs from {recorded} in window {index} of {name}"
            );
        }
    }
}

#[kithara::test(native, flash(false))]
fn degara_parity(beat_pcm: Vec<f32>) {
    parity(&beat_pcm, "golden_degara_windowed.json", 0);
}

#[kithara::test(native, flash(false))]
#[case::the_metrical_level("golden_degara_track_windowed.json", 0)]
#[case::at_another_alignment("golden_degara_track_windowed_from7.json", 7)]
fn degara_parity_holds(track_pcm: Vec<f32>, #[case] golden: &str, #[case] from_seconds: usize) {
    parity(&track_pcm, golden, from_seconds);
}

#[kithara::test(native)]
fn spectral_beats_match_the_reference(beat_pcm: Vec<f32>) {
    reference(&beat_pcm, "reference_spectral_beat.json", 0);
}

#[kithara::test(native)]
#[case::the_track("reference_spectral_track.json", 0)]
#[case::at_another_alignment("reference_spectral_track_from7.json", 7)]
fn spectral_beats_on_the_track_match_the_reference(
    track_pcm: Vec<f32>,
    #[case] name: &str,
    #[case] from_seconds: usize,
) {
    reference(&track_pcm, name, from_seconds);
}

#[kithara::fixture]
fn beat_pcm() -> Vec<f32> {
    load_pcm_fixture("beat_test_mono_22050.f32le")
}

#[kithara::fixture]
fn track_pcm() -> Vec<f32> {
    load_pcm_fixture("track_excerpt_mono_22050.f32le")
}
