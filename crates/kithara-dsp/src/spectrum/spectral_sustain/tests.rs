use std::f32::consts::TAU;

use kithara_test_fixtures::{
    portable::sine_440,
    signal::{peak, rms},
};
use kithara_test_utils::{
    bufpool::{pools, pools_with_budget},
    kithara,
};
use num_complex::Complex;
use num_traits::ToPrimitive;
use rustfft::FftPlanner;

use super::{HopFraction, SpectralSustain};
use crate::spectrum::{Fft, FftLen, SpectrumError, oracle};

const BIAS: f32 = 0.4;
const CORRELATION_LIMIT: f64 = 0.06;
const DC_LIMIT: f32 = 1.0e-6;
const FIRST_HOP_DB: f64 = 1.5;
const HIGH_BIN: usize = 128;
const HOP_SPAN: usize = 8;
const LOW_BIN: usize = 16;
const LOUDNESS_DB: f64 = 1.0;
const MEAN_LIMIT: f64 = 0.02;
const MOMENT_LIMIT: f64 = 0.05;
const N_2048: usize = 2048;
const N_4096: usize = 4096;
const N_8192: usize = 8192;
const NYQUIST_BAND: usize = 1008;
const NYQUIST_BIN: usize = 1024;
const NYQUIST_SHARE: f64 = 0.95;
const OCTANT_COUNT: usize = 8;
const OCTANT_SHARE: f64 = 0.125;
const OCTANT_TOLERANCE: f64 = 0.03;
const OTHER_SEED: u64 = 2;
const PEAK_LIMIT: f32 = 8.0;
const SEED: u64 = 1;
const SILENCE_FRAMES: usize = 8192;
const SOURCE: usize = 16_384;
const SOURCE_HALF: usize = 8192;
const SPAN: usize = 6144;
const TONE_PERIOD: usize = 2048;
const UNEVEN_BLOCKS: [usize; 11] = [0, 1, 7, 3, 256, 1, 1024, 13, 64, 0, 511];
const ZERO_CROSSING_MIN: f64 = 0.98;

fn fft(len: usize) -> Fft {
    Fft::new(FftLen::new(len).expect("the test lengths are FFT lengths"))
        .expect("every FFT length builds")
}

fn kernel(len: usize, hop_fraction: HopFraction, seed: u64) -> SpectralSustain {
    SpectralSustain::new(fft(len), hop_fraction, seed, &pools())
        .expect("the kernel fits the region")
}

fn bits(values: &[f32]) -> Vec<u32> {
    values.iter().map(|value| value.to_bits()).collect()
}

fn mean(samples: &[f32]) -> f64 {
    let count = samples.len().to_f64().unwrap_or(f64::NAN);
    samples.iter().map(|sample| f64::from(*sample)).sum::<f64>() / count
}

fn ac_rms(samples: &[f32]) -> f64 {
    let centre = mean(samples);
    let count = samples.len().to_f64().unwrap_or(f64::NAN);
    let energy = samples.iter().fold(0.0, |sum, sample| {
        let delta = f64::from(*sample) - centre;
        delta.mul_add(delta, sum)
    });
    (energy / count).sqrt()
}

fn rms_delta_db(got: f64, want: f64) -> f64 {
    20.0 * (got / want).log10()
}

fn render(kernel: &mut SpectralSustain, window: &[f32], frames: usize) -> Vec<f32> {
    let mut output = vec![0.0; frames];
    kernel
        .process(window, &mut output)
        .expect("the analysis window matches the FFT");
    output
}

fn render_uneven(kernel: &mut SpectralSustain, window: &[f32], frames: usize) -> Vec<f32> {
    let mut output = vec![0.0; frames];
    let mut written = 0_usize;
    let mut blocks = UNEVEN_BLOCKS.iter().copied().cycle();
    while written < frames {
        let want = blocks.next().unwrap_or(0);
        let take = want.min(frames.saturating_sub(written));
        let end = written.saturating_add(take);
        let Some(dst) = output.get_mut(written..end) else {
            break;
        };
        kernel
            .process(window, dst)
            .expect("the analysis window matches the FFT");
        written = end;
    }
    output
}

fn tone_at(len: usize, bin: usize) -> Vec<f32> {
    let step = TAU * bin.to_f32().unwrap_or(f32::NAN) / TONE_PERIOD.to_f32().unwrap_or(f32::NAN);
    (0..len)
        .map(|n| (step * n.to_f32().unwrap_or(f32::NAN)).sin())
        .collect()
}

fn split_source() -> Vec<f32> {
    let mut source = tone_at(SOURCE_HALF, LOW_BIN);
    source.extend(tone_at(SOURCE_HALF, HIGH_BIN));
    source
}

fn scrub_start(global: usize, window: usize) -> usize {
    let travel = SOURCE.saturating_sub(window);
    global
        .saturating_mul(travel)
        .checked_div(SPAN)
        .unwrap_or(0)
        .min(travel)
}

fn write_window(source: &[f32], start: usize, dst: &mut [f32]) {
    for (slot, sample) in dst.iter_mut().zip(
        source
            .iter()
            .copied()
            .skip(start)
            .chain(std::iter::repeat(0.0)),
    ) {
        *slot = sample;
    }
}

fn render_scrub(
    kernel: &mut SpectralSustain,
    source: &[f32],
    frames: usize,
    blocks: Option<&[usize]>,
) -> Vec<f32> {
    let mut output = vec![0.0; frames];
    let mut emitted = 0_usize;
    let window = kernel.size().get();
    match blocks {
        None => {
            kernel
                .process_with(&mut output, |offset, dst| {
                    write_window(
                        source,
                        scrub_start(emitted.saturating_add(offset), window),
                        dst,
                    );
                })
                .expect("the analysis callback fills one FFT frame");
        }
        Some(lengths) => {
            let mut cycle = lengths.iter().copied().cycle();
            while emitted < frames {
                let want = cycle.next().unwrap_or(0);
                let take = want.min(frames.saturating_sub(emitted));
                let end = emitted.saturating_add(take);
                let Some(dst) = output.get_mut(emitted..end) else {
                    break;
                };
                kernel
                    .process_with(dst, |offset, frame| {
                        write_window(
                            source,
                            scrub_start(emitted.saturating_add(offset), window),
                            frame,
                        );
                    })
                    .expect("the analysis callback fills one FFT frame");
                emitted = end;
            }
        }
    }
    output
}

fn bin_energy(bins: &[(f64, f64)], bin: usize) -> f64 {
    bins.get(bin)
        .map_or(0.0, |(re, im)| re.mul_add(*re, im * im))
}

fn zero_crossing_rate(samples: &[f32]) -> f64 {
    let mut crossings = 0_usize;
    let mut previous = 0.0_f32;
    let mut seen = false;
    for sample in samples {
        if seen && previous.signum() != sample.signum() && *sample != 0.0 {
            crossings = crossings.saturating_add(1);
        }
        previous = *sample;
        seen = true;
    }
    crossings.to_f64().unwrap_or(f64::NAN) / samples.len().to_f64().unwrap_or(f64::NAN)
}

fn overlap_hops(hop_fraction: HopFraction) -> usize {
    match hop_fraction {
        HopFraction::Half => 2,
        HopFraction::Quarter => 4,
    }
}

fn doubled_mix_8192() -> Vec<f32> {
    let half = oracle::mix(N_4096);
    let mut full = Vec::with_capacity(N_8192);
    full.extend_from_slice(&half);
    full.extend_from_slice(&half);
    full
}

fn mix_stimulus(len: usize) -> Vec<f32> {
    if len == N_8192 {
        doubled_mix_8192()
    } else {
        oracle::mix(len)
    }
}

fn sine_stimulus(len: usize) -> Vec<f32> {
    sine_440()
        .get(..len)
        .expect("prepared harmonic extent")
        .to_vec()
}

fn transient(len: usize, start: usize) -> Vec<f32> {
    let pair = oracle::nyquist(2);
    let mut window = vec![0.0; len];
    window
        .get_mut(start..start.saturating_add(pair.len()))
        .expect("the transient fits the window")
        .copy_from_slice(&pair);
    window
}

fn band_energy(bins: &[(f64, f64)], start: usize, end: usize) -> f64 {
    (start..=end).map(|bin| bin_energy(bins, bin)).sum()
}

fn interior_phases(bins: &[Complex<f64>; N_2048]) -> Vec<f64> {
    bins.get(1..NYQUIST_BIN)
        .expect("interior bins")
        .iter()
        .map(|bin| bin.im.atan2(bin.re).rem_euclid(std::f64::consts::TAU))
        .collect()
}

fn circular_resultant(phases: &[f64], harmonic: f64) -> f64 {
    let count = phases.len().to_f64().unwrap_or(f64::NAN);
    let (sum_re, sum_im) = phases.iter().fold((0.0, 0.0), |(sum_re, sum_im), phase| {
        let angle = harmonic * *phase;
        (sum_re + angle.cos(), sum_im + angle.sin())
    });
    (sum_re / count).hypot(sum_im / count)
}

fn adjacent_phase_deltas(phases: &[f64]) -> Vec<f64> {
    phases
        .windows(2)
        .map(|pair| {
            let left = pair.first().copied().expect("left phase");
            let right = pair.get(1).copied().expect("right phase");
            right - left
        })
        .collect()
}

fn paired_phase_deltas(left: &[f64], right: &[f64]) -> Vec<f64> {
    left.iter()
        .zip(right)
        .map(|(left_phase, right_phase)| *right_phase - *left_phase)
        .collect()
}

fn octant_index(phase: f64) -> usize {
    let width = std::f64::consts::TAU / OCTANT_COUNT.to_f64().unwrap_or(f64::NAN);
    (phase / width)
        .floor()
        .to_usize()
        .unwrap_or(0)
        .min(OCTANT_COUNT.saturating_sub(1))
}

fn octant_shares(phases: &[f64]) -> [f64; OCTANT_COUNT] {
    let mut counts = [0_usize; OCTANT_COUNT];
    for phase in phases {
        if let Some(count) = counts.get_mut(octant_index(*phase)) {
            *count = count.saturating_add(1);
        }
    }
    let total = phases.len().to_f64().unwrap_or(f64::NAN);
    counts.map(|count| count.to_f64().unwrap_or(f64::NAN) / total)
}

fn assert_loudness_and_flatness(
    label: &str,
    window: &[f32],
    hop_fraction: HopFraction,
    seed: u64,
    hops: usize,
) {
    let len = window.len();
    let mut sustain = kernel(len, hop_fraction, seed);
    let hop = sustain.hop();
    let output = render(&mut sustain, window, hop.saturating_mul(hops));
    let want = ac_rms(window);
    let overall = f64::from(rms(&output));
    let overall_delta = rms_delta_db(overall, want).abs();
    assert!(
        overall_delta <= LOUDNESS_DB,
        "{label} {len} {hop_fraction:?} seed {seed}: overall RMS {overall_delta} dB"
    );
    let quarter = hop.checked_div(4).expect("quarter hop");
    let first = output.get(..quarter).expect("first quarter hop");
    let first_delta = rms_delta_db(f64::from(rms(first)), want).abs();
    assert!(
        first_delta <= FIRST_HOP_DB,
        "{label} {len} {hop_fraction:?} seed {seed}: first quarter-hop RMS {first_delta} dB"
    );
    let count = quarter.to_f64().expect("quarter hop fits f64");
    let mut energy: f64 = first.iter().map(|&x| f64::from(x).powi(2)).sum();
    let reference = overall.powi(2) * count;
    let ratio = 10.0_f64.powf(FIRST_HOP_DB / 10.0);
    let range = (reference / ratio)..=(reference * ratio);
    for (start, &outgoing) in output.iter().enumerate() {
        assert!(
            range.contains(&energy),
            "{label} {len} {hop_fraction:?} seed {seed}: segment {start} RMS {} dB",
            rms_delta_db((energy / count).sqrt(), overall)
        );
        let Some(&incoming) = output.get(start.saturating_add(quarter)) else {
            break;
        };
        energy += f64::from(incoming).powi(2) - f64::from(outgoing).powi(2);
    }
}

#[kithara::test]
fn hop_fractions_and_thread_safety_hold() {
    fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<SpectralSustain>();
    send_and_sync::<HopFraction>();
    assert_eq!(HopFraction::default(), HopFraction::Half);
    for len in [N_2048, N_4096, N_8192] {
        let half = kernel(len, HopFraction::Half, SEED);
        let quarter = kernel(len, HopFraction::Quarter, SEED);
        assert_eq!(half.size().get(), len);
        assert_eq!(quarter.size().get(), len);
        assert_eq!(
            half.hop(),
            len.checked_div(2).expect("half of an FFT length")
        );
        assert_eq!(
            quarter.hop(),
            len.checked_div(4).expect("quarter of an FFT length")
        );
        assert_eq!(half.hop(), HopFraction::Half.frames(half.size()));
        assert_eq!(quarter.hop(), HopFraction::Quarter.frames(quarter.size()));
    }
}

#[kithara::test]
fn pool_region_accounts_for_buffers_and_refuses_tight_budget() {
    let min_bytes = N_2048.saturating_mul(5).saturating_mul(size_of::<f32>());
    let region = pools();
    let before = region.stats().allocated_bytes;
    let first = SpectralSustain::new(fft(N_2048), HopFraction::Half, SEED, &region)
        .expect("the kernel fits the region");
    let held = region.stats().allocated_bytes;
    assert!(
        held >= before.saturating_add(min_bytes),
        "the region accounts for the kernel buffers"
    );
    drop(first);
    assert_eq!(
        region.stats().allocated_bytes,
        held,
        "returned buffers stay retained in the pool"
    );
    for _ in 0..8 {
        drop(
            SpectralSustain::new(fft(N_2048), HopFraction::Half, SEED, &region)
                .expect("returned buffers fit the same region"),
        );
    }
    let settled = region.stats().allocated_bytes;
    let settled_peak = region.stats().peak_allocated_bytes;
    drop(
        SpectralSustain::new(fft(N_2048), HopFraction::Half, SEED, &region)
            .expect("returned buffers fit the same region"),
    );
    assert_eq!(
        region.stats().allocated_bytes,
        settled,
        "settled reuse adds zero allocated bytes"
    );
    assert_eq!(
        region.stats().peak_allocated_bytes,
        settled_peak,
        "settled reuse raises no peak byte mark"
    );
    let tight = pools_with_budget(settled_peak);
    for _ in 0..4 {
        drop(
            SpectralSustain::new(fft(N_2048), HopFraction::Half, SEED, &tight)
                .expect("returned buffers fit the settled budget"),
        );
        assert!(
            tight.stats().allocated_bytes <= settled_peak,
            "tight reuse stays within the settled byte budget"
        );
        assert!(
            tight.stats().peak_allocated_bytes <= settled_peak,
            "tight reuse stays within the settled peak byte mark"
        );
    }
    let live = SpectralSustain::new(fft(N_2048), HopFraction::Half, SEED, &tight)
        .expect("one live kernel fits settled budget");
    assert!(
        SpectralSustain::new(fft(N_2048), HopFraction::Half, SEED, &tight).is_err(),
        "a second live kernel exceeds the single-kernel budget"
    );
    drop(live);
    assert!(
        SpectralSustain::new(fft(N_2048), HopFraction::Half, SEED, &tight).is_ok(),
        "dropped kernel buffers are reusable under the single-kernel budget"
    );
    assert!(
        SpectralSustain::new(
            fft(N_2048),
            HopFraction::Half,
            SEED,
            &pools_with_budget(min_bytes.checked_div(2).expect("half budget")),
        )
        .is_err(),
        "a region without room for the kernel buffers refuses the kernel"
    );
}

#[kithara::test]
fn shape_errors_reject_mismatched_windows_without_corrupting_state() {
    let window = oracle::mix(N_2048);
    let short = window
        .get(..N_2048.saturating_sub(1))
        .expect("short analysis window");
    let mut long = window.clone();
    long.push(0.0);
    let mut probed = kernel(N_2048, HopFraction::Half, SEED);
    let mut output = [0.0; 8];
    assert_eq!(
        probed.process(short, &mut output),
        Err(SpectrumError::Shape)
    );
    assert_eq!(
        probed.process(&long, &mut output),
        Err(SpectrumError::Shape)
    );
    assert_eq!(probed.step_hop(short), Err(SpectrumError::Shape));
    assert_eq!(probed.step_hop(&long), Err(SpectrumError::Shape));
    assert_eq!(probed.process(&window, &mut []), Ok(()));
    assert_eq!(probed.process_with(&mut [], |_, _| {}), Ok(()));
    let got = render(&mut probed, &window, N_2048);
    let want = render(
        &mut kernel(N_2048, HopFraction::Half, SEED),
        &window,
        N_2048,
    );
    assert_eq!(bits(&got), bits(&want));
}

#[kithara::test]
fn silence_produces_exact_zero_output() {
    let window = [0.0; N_2048];
    for hop_fraction in [HopFraction::Half, HopFraction::Quarter] {
        let output = render(
            &mut kernel(N_2048, hop_fraction, SEED),
            &window,
            SILENCE_FRAMES,
        );
        assert!(
            output.iter().all(|sample| *sample == 0.0),
            "{hop_fraction:?}: silence stays silent"
        );
    }
}

#[kithara::test]
fn constant_and_biased_inputs_never_freeze_at_dc() {
    let dc = oracle::dc(N_2048);
    let mix = oracle::mix(N_2048);
    let mut biased = mix.clone();
    for sample in &mut biased {
        *sample += BIAS;
    }
    let want_rms = ac_rms(&mix);
    for hop_fraction in [HopFraction::Half, HopFraction::Quarter] {
        let hop = hop_fraction.frames(FftLen::new(N_2048).expect("2048 is an FFT length"));
        let frames = hop.saturating_mul(HOP_SPAN);
        let dc_out = render(&mut kernel(N_2048, hop_fraction, SEED), &dc, frames);
        assert!(peak(&dc_out) < DC_LIMIT, "{hop_fraction:?}: DC peak");
        assert!(
            mean(&dc_out).abs() < f64::from(DC_LIMIT),
            "{hop_fraction:?}: DC mean"
        );
        let ac_out = render(&mut kernel(N_2048, hop_fraction, SEED), &biased, frames);
        assert!(
            mean(&ac_out).abs() < MEAN_LIMIT,
            "{hop_fraction:?}: biased mean {}",
            mean(&ac_out)
        );
        let delta = rms_delta_db(f64::from(rms(&ac_out)), want_rms).abs();
        assert!(
            delta <= LOUDNESS_DB,
            "{hop_fraction:?}: biased RMS {delta} dB"
        );
    }
}

#[kithara::test]
fn loudness_and_envelope_flatness_hold_from_frame_zero() {
    const LONG_HOPS: usize = 128;

    for len in [N_2048, N_4096, N_8192] {
        let mix = mix_stimulus(len);
        let sine = sine_stimulus(len);
        let windows = [("mix", mix.as_slice()), ("sine", sine.as_slice())];
        for (label, window) in windows {
            for fraction in [HopFraction::Half, HopFraction::Quarter] {
                assert_loudness_and_flatness(label, window, fraction, SEED, HOP_SPAN);
            }
        }
        if len == N_2048 {
            let quarter = HopFraction::Quarter;
            for (label, window) in windows {
                assert_loudness_and_flatness(label, window, quarter, 3, HOP_SPAN);
                assert_loudness_and_flatness(label, window, quarter, SEED, LONG_HOPS);
            }
            assert_loudness_and_flatness("mix", &mix, quarter, 144, HOP_SPAN);
            assert_loudness_and_flatness("sine", &sine, quarter, 267, HOP_SPAN);
            for seed in [15, 750] {
                assert_loudness_and_flatness("mix", &mix, quarter, seed, LONG_HOPS);
            }
            for seed in [19, 417, 891] {
                assert_loudness_and_flatness("sine", &sine, quarter, seed, LONG_HOPS);
            }
        }
    }
}

#[kithara::test]
fn transient_loudness_holds_at_both_edges_and_the_center() {
    for len in [N_2048, N_4096, N_8192] {
        for start in [0, len / 2, len.saturating_sub(2)] {
            let window = transient(len, start);
            let want = ac_rms(&window);
            for fraction in [HopFraction::Half, HopFraction::Quarter] {
                let mut sustain = kernel(len, fraction, SEED);
                let frames = sustain.hop().saturating_mul(HOP_SPAN);
                let output = render(&mut sustain, &window, frames);
                let delta = rms_delta_db(f64::from(rms(&output)), want).abs();
                assert!(
                    delta <= LOUDNESS_DB,
                    "{len} {fraction:?} transient at {start}: RMS {delta} dB"
                );
            }
        }
    }
}

#[kithara::test]
fn first_tone_hop_after_an_edge_transient_preserves_level() {
    let pair = transient(N_2048, 0);
    let sine = sine_stimulus(N_2048);
    let want = ac_rms(&sine);
    for fraction in [HopFraction::Half, HopFraction::Quarter] {
        for seed in [SEED, 88] {
            let mut sustain = kernel(N_2048, fraction, seed);
            let hop = sustain.hop();
            let prior = render(&mut sustain, &pair, hop.saturating_mul(2));
            assert!(rms(&prior) > 0.0, "{fraction:?} seed {seed}: silent pair");
            let first = render(&mut sustain, &sine, hop);
            let level = peak(&first);
            let delta = rms_delta_db(f64::from(rms(&first)), want).abs();
            assert!(level < PEAK_LIMIT, "{fraction:?} seed {seed}: peak {level}");
            assert!(
                delta <= FIRST_HOP_DB,
                "{fraction:?} seed {seed}: RMS {delta} dB"
            );
        }
    }
}

#[kithara::test]
fn invalid_and_extreme_samples_do_not_poison_later_hops() {
    let clean = sine_stimulus(N_2048);
    let want = ac_rms(&clean);
    for sample in [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::MIN_POSITIVE / 2.0,
        f32::MAX,
        f32::MIN,
    ] {
        let mut window = vec![0.0; N_2048];
        *window.get_mut(N_2048 / 2).expect("center sample") = sample;
        for fraction in [HopFraction::Half, HopFraction::Quarter] {
            let mut sustain = kernel(N_2048, fraction, SEED);
            let hop = sustain.hop();
            let initial = render(&mut sustain, &window, hop);
            assert!(initial.iter().all(|value| value.is_finite()));
            if !sample.is_normal() {
                assert!(initial.iter().all(|value| *value == 0.0));
            }
            let output = render(&mut sustain, &clean, hop.saturating_mul(HOP_SPAN));
            assert!(output.iter().all(|value| value.is_finite()));
            let last = output.rchunks_exact(hop).next().expect("last clean hop");
            let delta = rms_delta_db(f64::from(rms(last)), want).abs();
            assert!(
                delta <= LOUDNESS_DB,
                "{fraction:?} after {sample}: RMS {delta} dB"
            );
        }
    }
}

#[kithara::test]
fn phase_randomization_decorrelates_hops_and_differentiates_seeds() {
    let window = oracle::mix(N_2048);
    let mut first_kernel = kernel(N_2048, HopFraction::Half, SEED);
    let hop = first_kernel.hop();
    let frames = hop.saturating_mul(4);
    let first = render(&mut first_kernel, &window, frames);
    let hop_a = first.get(..hop).expect("first hop");
    let hop_b = first.get(hop..hop.saturating_mul(2)).expect("second hop");
    assert_ne!(bits(hop_a), bits(hop_b));
    let other = render(
        &mut kernel(N_2048, HopFraction::Half, OTHER_SEED),
        &window,
        frames,
    );
    assert_ne!(bits(&first), bits(&other));
    first_kernel.reset();
    let after_reset = render(&mut first_kernel, &window, frames);
    assert_eq!(bits(&first), bits(&after_reset));
}

#[kithara::test]
fn step_hop_prewarm_matches_cold_start_and_sustains_cleanly() {
    let window = oracle::mix(N_2048);
    for hop_fraction in [HopFraction::Half, HopFraction::Quarter] {
        let mut cold = kernel(N_2048, hop_fraction, SEED);
        let mut warmed = kernel(N_2048, hop_fraction, SEED);
        let frames = cold.hop().saturating_mul(4);
        for _ in 0..overlap_hops(hop_fraction) {
            warmed.step_hop(&window).expect("prewarm hop");
        }
        let cold_out = render(&mut cold, &window, frames);
        let warmed_out = render(&mut warmed, &window, frames);
        assert_eq!(bits(&cold_out), bits(&warmed_out), "{hop_fraction:?}");
    }
}

#[kithara::test]
fn uneven_blocks_are_bit_identical_for_stationary_and_scrubbed_windows() {
    let window = oracle::mix(N_2048);
    let source = split_source();
    for hop_fraction in [HopFraction::Half, HopFraction::Quarter] {
        let single = render(&mut kernel(N_2048, hop_fraction, SEED), &window, SPAN);
        let uneven = render_uneven(&mut kernel(N_2048, hop_fraction, SEED), &window, SPAN);
        assert_eq!(bits(&single), bits(&uneven), "{hop_fraction:?}: stationary");
        let single_scrub =
            render_scrub(&mut kernel(N_2048, hop_fraction, SEED), &source, SPAN, None);
        let uneven_scrub = render_scrub(
            &mut kernel(N_2048, hop_fraction, SEED),
            &source,
            SPAN,
            Some(&UNEVEN_BLOCKS),
        );
        assert_eq!(
            bits(&single_scrub),
            bits(&uneven_scrub),
            "{hop_fraction:?}: scrubbed"
        );
        assert!(
            single_scrub.iter().all(|sample| sample.is_finite()),
            "{hop_fraction:?}: finite scrubbed samples"
        );
        assert!(
            peak(&single_scrub) < PEAK_LIMIT,
            "{hop_fraction:?}: scrubbed peak {}",
            peak(&single_scrub)
        );
        let early = single_scrub.get(..N_2048).expect("early scrubbed span");
        let late = single_scrub
            .get(SPAN.saturating_sub(N_2048)..)
            .expect("late scrubbed span");
        let early_bins = oracle::dft(early);
        let late_bins = oracle::dft(late);
        assert!(
            bin_energy(&early_bins, LOW_BIN) > bin_energy(&early_bins, HIGH_BIN),
            "{hop_fraction:?}: early energy follows the low bin"
        );
        assert!(
            bin_energy(&late_bins, HIGH_BIN) > bin_energy(&late_bins, LOW_BIN),
            "{hop_fraction:?}: late energy follows the high bin"
        );
        assert!(
            zero_crossing_rate(early) < zero_crossing_rate(late),
            "{hop_fraction:?}: late zero-crossing rate rises"
        );
    }
}

#[kithara::test]
fn nyquist_preserves_magnitude_and_loudness() {
    let window = oracle::nyquist(N_2048);
    let want = ac_rms(&window);
    for hop_fraction in [HopFraction::Half, HopFraction::Quarter] {
        let hop = hop_fraction.frames(FftLen::new(N_2048).expect("2048 is an FFT length"));
        let frames = hop.saturating_mul(HOP_SPAN);
        let output = render(&mut kernel(N_2048, hop_fraction, SEED), &window, frames);
        let delta = rms_delta_db(f64::from(rms(&output)), want).abs();
        assert!(
            delta <= LOUDNESS_DB,
            "{hop_fraction:?}: nyquist RMS {delta} dB"
        );
        assert!(
            zero_crossing_rate(&output) > ZERO_CROSSING_MIN,
            "{hop_fraction:?}: nyquist zero-crossing rate {}",
            zero_crossing_rate(&output)
        );
        let bins = oracle::dft(output.get(..N_2048).expect("first frame"));
        let high_energy = band_energy(&bins, NYQUIST_BAND, NYQUIST_BIN);
        let total_energy = band_energy(&bins, 0, NYQUIST_BIN);
        assert!(
            total_energy > 0.0,
            "{hop_fraction:?}: nyquist spectrum energy"
        );
        assert!(
            high_energy > total_energy * NYQUIST_SHARE,
            "{hop_fraction:?}: nyquist band energy {high_energy} of {total_energy}"
        );
    }
}

#[kithara::test]
fn uniform_phase_distribution_and_decorrelation_hold() {
    let analysis = FftPlanner::<f64>::new().plan_fft_forward(N_2048);
    let mut window = vec![0.0_f32; N_2048];
    *window.first_mut().expect("first sample") = -1.0;
    *window.get_mut(NYQUIST_BIN).expect("center sample") = 1.0;
    for hop_fraction in [HopFraction::Half, HopFraction::Quarter] {
        let frames = N_2048.saturating_mul(HOP_SPAN);
        let output = render(&mut kernel(N_2048, hop_fraction, SEED), &window, frames);
        let mut bins: Vec<_> = output
            .iter()
            .map(|&sample| Complex::new(f64::from(sample), 0.0))
            .collect();
        analysis.process(&mut bins);
        let frame_phases: Vec<_> = bins
            .as_chunks::<N_2048>()
            .0
            .iter()
            .map(interior_phases)
            .collect();
        assert_eq!(frame_phases.len(), HOP_SPAN);
        let all_phases: Vec<_> = frame_phases.iter().flatten().copied().collect();
        let first_moment = circular_resultant(&all_phases, 1.0);
        let second_moment = circular_resultant(&all_phases, 2.0);
        assert!(
            first_moment < MOMENT_LIMIT,
            "{hop_fraction:?}: first trigonometric moment {first_moment}"
        );
        assert!(
            second_moment < MOMENT_LIMIT,
            "{hop_fraction:?}: second trigonometric moment {second_moment}"
        );
        for (octant, share) in octant_shares(&all_phases).into_iter().enumerate() {
            assert!(
                (share - OCTANT_SHARE).abs() < OCTANT_TOLERANCE,
                "{hop_fraction:?}: octant {octant} share {share}"
            );
        }
        let mut neighbor_deltas = Vec::new();
        for phases in &frame_phases {
            neighbor_deltas.extend(adjacent_phase_deltas(phases));
        }
        let neighbor_corr = circular_resultant(&neighbor_deltas, 1.0);
        assert!(
            neighbor_corr < CORRELATION_LIMIT,
            "{hop_fraction:?}: neighboring-bin phase correlation {neighbor_corr}"
        );
        let mut frame_deltas = Vec::new();
        for pair in frame_phases.windows(2) {
            let left = pair.first().expect("left frame phases");
            let right = pair.get(1).expect("right frame phases");
            frame_deltas.extend(paired_phase_deltas(left, right));
        }
        let frame_corr = circular_resultant(&frame_deltas, 1.0);
        assert!(
            frame_corr < CORRELATION_LIMIT,
            "{hop_fraction:?}: inter-frame phase correlation {frame_corr}"
        );
    }
}
