use std::f32::consts::TAU;

use kithara_test_fixtures::{
    portable::sine_440,
    signal::{peak, rms},
};
use kithara_test_utils::{
    bufpool::{pools, pools_with_budget},
    kithara,
};
use num_traits::ToPrimitive;

use super::{Fft, FftLen, HopFraction, SpectralSustain, SpectrumError, oracle};

const BIAS: f32 = 0.4;
const DC_LIMIT: f32 = 1.0e-6;
const FIRST_HOP_DB: f64 = 1.5;
const HIGH_BIN: usize = 128;
const HOP_SPAN: usize = 8;
const LOW_BIN: usize = 16;
const LOUDNESS_DB: f64 = 1.0;
const MEAN_LIMIT: f64 = 0.02;
const N_2048: usize = 2048;
const N_4096: usize = 4096;
const N_8192: usize = 8192;
const NYQUIST_BIN: usize = 1024;
const OTHER_SEED: u64 = 2;
const PEAK_LIMIT: f32 = 8.0;
const SEED: u64 = 1;
const SILENCE_FRAMES: usize = 8192;
const SOURCE: usize = 16_384;
const SOURCE_HALF: usize = 8192;
const SPAN: usize = 6144;
const TONE_PERIOD: usize = 2048;
const UNEVEN_BLOCKS: [usize; 11] = [0, 1, 7, 3, 256, 1, 1024, 13, 64, 0, 511];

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
    let min_bytes = N_2048.saturating_mul(4).saturating_mul(size_of::<f32>());
    let region = pools();
    let before = region.stats().allocated_bytes;
    let taken = SpectralSustain::new(fft(N_2048), HopFraction::Half, SEED, &region)
        .expect("the kernel fits the region");
    let held = region.stats().allocated_bytes;
    assert!(
        held >= before.saturating_add(min_bytes),
        "the region accounts for the kernel buffers"
    );
    let first_pool = region.pool_stats::<f32>();
    drop(taken);
    let reused = SpectralSustain::new(fft(N_2048), HopFraction::Half, SEED, &region)
        .expect("returned buffers fit the same region");
    let second_pool = region.pool_stats::<f32>();
    assert!(
        second_pool.home_hits > first_pool.home_hits,
        "reuse hits the home shard"
    );
    assert_eq!(
        second_pool.alloc_misses, first_pool.alloc_misses,
        "reuse allocates no fresh Vec"
    );
    assert_eq!(
        second_pool.put_drops, first_pool.put_drops,
        "returned buffers stay in the shard"
    );
    drop(reused);
    let third = SpectralSustain::new(fft(N_2048), HopFraction::Half, SEED, &region)
        .expect("returned buffers fit the same region");
    drop(third);
    let third_bytes = region.stats().allocated_bytes;
    let fourth = SpectralSustain::new(fft(N_2048), HopFraction::Half, SEED, &region)
        .expect("returned buffers fit the same region");
    drop(fourth);
    let fourth_bytes = region.stats().allocated_bytes;
    assert_eq!(
        fourth_bytes, third_bytes,
        "settled cycles add zero allocated bytes"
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
    for len in [N_2048, N_4096, N_8192] {
        let window = if len <= N_4096 {
            oracle::mix(len)
        } else {
            sine_440()
                .get(..len)
                .expect("prepared harmonic extent")
                .to_vec()
        };
        let want = ac_rms(&window);
        for hop_fraction in [HopFraction::Half, HopFraction::Quarter] {
            let mut sustain = kernel(len, hop_fraction, SEED);
            let hop = sustain.hop();
            let frames = hop.saturating_mul(HOP_SPAN);
            let output = render(&mut sustain, &window, frames);
            let overall = f64::from(rms(&output));
            let overall_delta = rms_delta_db(overall, want).abs();
            assert!(
                overall_delta <= LOUDNESS_DB,
                "{len} {hop_fraction:?}: overall RMS {overall_delta} dB"
            );
            let quarter = hop.checked_div(4).expect("quarter hop");
            let first = output.get(..quarter).expect("first quarter hop");
            let first_delta = rms_delta_db(f64::from(rms(first)), want).abs();
            assert!(
                first_delta <= FIRST_HOP_DB,
                "{len} {hop_fraction:?}: first quarter-hop RMS {first_delta} dB"
            );
            let mut start = 0_usize;
            while start < frames {
                let end = start.saturating_add(quarter).min(frames);
                let segment = output.get(start..end).expect("quarter-hop segment");
                let delta = rms_delta_db(f64::from(rms(segment)), overall).abs();
                assert!(
                    delta <= FIRST_HOP_DB,
                    "{len} {hop_fraction:?}: segment {start} RMS {delta} dB"
                );
                start = end;
            }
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
        let frames = hop.saturating_mul(4);
        let output = render(&mut kernel(N_2048, hop_fraction, SEED), &window, frames);
        let delta = rms_delta_db(f64::from(rms(&output)), want).abs();
        assert!(
            delta <= LOUDNESS_DB,
            "{hop_fraction:?}: nyquist RMS {delta} dB"
        );
        let bins = oracle::dft(output.get(..N_2048).expect("first frame"));
        let nyquist_energy = bin_energy(&bins, NYQUIST_BIN);
        for (bin, _) in bins.iter().enumerate() {
            if bin != NYQUIST_BIN {
                assert!(
                    nyquist_energy > bin_energy(&bins, bin),
                    "{hop_fraction:?}: nyquist bin dominates bin {bin}"
                );
            }
        }
    }
}
