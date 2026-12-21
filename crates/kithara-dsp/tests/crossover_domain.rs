use std::num::NonZeroUsize;

use biquad::{Biquad as _, Coefficients, DirectForm1, Type};
use kithara_dsp::filter::{Crossover, Hertz};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

fn hz(value: f64) -> Hertz<f64> {
    Hertz::from_hz(value).expect("positive domain point")
}

fn impulse(filter: &mut Crossover, bands: usize) -> [f32; 3] {
    let mut output = [0.0_f32; 3];
    assert_eq!(filter.split(&[&[1.0][..]], &mut [&mut output[..bands]]), 1);
    output
}

#[kithara::test]
#[case(44_100)]
#[case(48_000)]
#[case(96_000)]
#[case(192_000)]
#[case(352_800)]
#[case(384_000)]
#[case(705_600)]
#[case(768_000)]
fn lr4_ap2_domain_constructs_and_retunes_without_response_holes(#[case] rate: u32) {
    const INTERVALS: u32 = 65_536;
    let mut minimum = f32::INFINITY;
    for point in 0..=INTERVALS {
        let cutoff = match point {
            0 => 20.0,
            INTERVALS => 20_000.0,
            _ => 20.0 * (1_000.0_f64.ln() * f64::from(point) / f64::from(INTERVALS)).exp(),
        };
        let frequencies = if point == 0 {
            vec![hz(20.0)]
        } else {
            vec![hz(20.0), hz(cutoff)]
        };
        let mut fresh = Crossover::new(NonZeroUsize::MIN, &frequencies, hz(f64::from(rate)))
            .expect("fresh domain design");
        let mut retuned = Crossover::new(NonZeroUsize::MIN, &frequencies, hz(44_100.0))
            .expect("original domain design");
        retuned
            .update_sample_rate(hz(f64::from(rate)))
            .expect("domain retune");
        let actual = impulse(&mut fresh, frequencies.len() + 1);
        let updated = impulse(&mut retuned, frequencies.len() + 1);
        assert!(actual.iter().all(|sample| sample.is_finite()));
        assert!(
            actual[0] > 0.0,
            "rate{rate} cutoff{cutoff}: low band collapsed"
        );
        assert_eq!(actual.map(f32::to_bits), updated.map(f32::to_bits));
        minimum = minimum.min(actual[0]);
    }
    assert!(
        Crossover::new(
            NonZeroUsize::MIN,
            &[hz(f64::from(rate) / 2.0)],
            hz(f64::from(rate)),
        )
        .is_err()
    );
    println!(
        "LR4_AP2_DOMAIN,rate={rate},points={},refused=0,collapsed=0,minimum_low={minimum:e}",
        INTERVALS + 1
    );
}

fn divisor(mut left: usize, mut right: usize) -> usize {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

fn response(frequencies: &[f64], rate: u32, tone: u32) {
    const TOLERANCE: f64 = 1e-5;
    let period = usize::try_from(rate).expect("test rate fits usize")
        / divisor(
            usize::try_from(rate).expect("test rate fits usize"),
            usize::try_from(tone).expect("test tone fits usize"),
        );
    let warmup = (8.0 * f64::from(rate) / frequencies[0])
        .ceil()
        .to_usize()
        .expect("positive bounded warmup");
    let measured = 4 * period;
    let frames = warmup + measured;
    let phase = |frame: usize| {
        std::f64::consts::TAU * f64::from(tone) * frame.to_f64().expect("test frame fits f64")
            / f64::from(rate)
    };
    let mut output: Vec<f32> = (0..frames)
        .map(|frame| phase(frame).sin().to_f32().expect("bounded sine"))
        .collect();
    let gains = vec![vec![1.0_f32; frames]; frequencies.len() + 1];
    let cutoffs: Vec<_> = frequencies.iter().copied().map(hz).collect();
    let mut filter =
        Crossover::new(NonZeroUsize::MIN, &cutoffs, hz(f64::from(rate))).expect("response design");
    let mut bands = vec![0.0; gains.len() * frames];
    assert_eq!(
        filter.split(&[output.as_slice()], &mut [bands.as_mut_slice()]),
        frames
    );
    output.fill(0.0);
    for (band, gain) in bands.chunks_exact(frames).zip(&gains) {
        kithara_dsp::mul_add(band, gain, &mut output);
    }
    assert!(output.iter().all(|sample| sample.is_finite()));
    let (mut real, mut imaginary) = (0.0, 0.0);
    for (frame, value) in output.iter().enumerate().skip(warmup) {
        let (sine, cosine) = phase(frame).sin_cos();
        real += f64::from(*value) * sine;
        imaginary += f64::from(*value) * cosine;
    }
    let scale = 2.0 / measured.to_f64().expect("test window fits f64");
    let (real, imaginary) = (real * scale, imaginary * scale);
    let mut expected = (1.0, 0.0);
    for cutoff in frequencies {
        let ratio = (std::f64::consts::PI * f64::from(tone) / f64::from(rate)).tan()
            / (std::f64::consts::PI * cutoff / f64::from(rate)).tan();
        let a = 1.0 - ratio * ratio;
        let b = ratio / std::f64::consts::FRAC_1_SQRT_2;
        let denominator = a * a + b * b;
        let next = ((a * a - b * b) / denominator, -2.0 * a * b / denominator);
        expected = (
            expected.0 * next.0 - expected.1 * next.1,
            expected.0 * next.1 + expected.1 * next.0,
        );
    }
    assert!(
        (real.hypot(imaginary) - 1.0).abs() <= TOLERANCE,
        "magnitude rate{rate} tone{tone} cutoffs{frequencies:?}: ({real},{imaginary})"
    );
    assert!(
        (real - expected.0).abs() <= TOLERANCE && (imaginary - expected.1).abs() <= TOLERANCE,
        "phase response rate{rate} tone{tone} cutoffs{frequencies:?}: ({real},{imaginary}) expected{expected:?}"
    );
}

#[kithara::test(timeout(Long))]
#[case::rate_44100_tone_20(44_100, 20)]
#[case::rate_44100_tone_1000(44_100, 1_000)]
#[case::rate_44100_tone_18000(44_100, 18_000)]
#[case::rate_44100_tone_20000(44_100, 20_000)]
#[case::rate_48000_tone_20(48_000, 20)]
#[case::rate_48000_tone_1000(48_000, 1_000)]
#[case::rate_48000_tone_18000(48_000, 18_000)]
#[case::rate_48000_tone_20000(48_000, 20_000)]
#[case::rate_96000_tone_20(96_000, 20)]
#[case::rate_96000_tone_1000(96_000, 1_000)]
#[case::rate_96000_tone_18000(96_000, 18_000)]
#[case::rate_96000_tone_20000(96_000, 20_000)]
#[case::rate_192000_tone_20(192_000, 20)]
#[case::rate_192000_tone_1000(192_000, 1_000)]
#[case::rate_192000_tone_18000(192_000, 18_000)]
#[case::rate_192000_tone_20000(192_000, 20_000)]
#[case::rate_352800_tone_20(352_800, 20)]
#[case::rate_352800_tone_1000(352_800, 1_000)]
#[case::rate_352800_tone_18000(352_800, 18_000)]
#[case::rate_352800_tone_20000(352_800, 20_000)]
#[case::rate_384000_tone_20(384_000, 20)]
#[case::rate_384000_tone_1000(384_000, 1_000)]
#[case::rate_384000_tone_18000(384_000, 18_000)]
#[case::rate_384000_tone_20000(384_000, 20_000)]
#[case::rate_705600_tone_20(705_600, 20)]
#[case::rate_705600_tone_1000(705_600, 1_000)]
#[case::rate_705600_tone_18000(705_600, 18_000)]
#[case::rate_705600_tone_20000(705_600, 20_000)]
#[case::rate_768000_tone_20(768_000, 20)]
#[case::rate_768000_tone_1000(768_000, 1_000)]
#[case::rate_768000_tone_18000(768_000, 18_000)]
#[case::rate_768000_tone_20000(768_000, 20_000)]
fn lr4_ap2_unity_sum_has_the_analytical_allpass_response(
    #[case] rate: u32,
    #[case] tone: u32,
) {
    for cutoff in [
        20.0, 40.0, 100.0, 250.0, 1_000.0, 4_325.0, 10_000.0, 20_000.0,
    ] {
        let frequencies = if cutoff == 20.0 {
            vec![20.0]
        } else {
            vec![20.0, cutoff]
        };
        response(&frequencies, rate, tone);
    }
    for frequencies in [
        &[
            f64::from(f32::from_bits(1132049691)),
            f64::from(f32::from_bits(1166485625)),
        ][..],
        &[
            f64::from(f32::from_bits(1118092657)),
            f64::from(f32::from_bits(1125858699)),
            f64::from(f32::from_bits(1133660640)),
            f64::from(f32::from_bits(1141496414)),
            f64::from(f32::from_bits(1149364066)),
            f64::from(f32::from_bits(1156895608)),
            f64::from(f32::from_bits(1164358997)),
            f64::from(f32::from_bits(1171875738)),
            f64::from(f32::from_bits(1179442756)),
        ][..],
    ] {
        response(frequencies, rate, tone);
    }
    println!("LR4_AP2_RESPONSE,rate={rate},layouts=10,tone={tone},magnitude_phase_tolerance=1e-5");
}

struct LegacyDf1Section(DirectForm1<f32>);

impl LegacyDf1Section {
    fn new(kind: Type<f32>, frequency: f32, rate: f32) -> Self {
        let coeffs = Coefficients::from_normalized_params(
            kind,
            2.0 * frequency / rate,
            std::f32::consts::FRAC_1_SQRT_2,
        )
        .expect("legacy f32 DF1 design");
        Self(DirectForm1::new(coeffs))
    }

    fn run(&mut self, input: f32) -> f32 {
        let output = self.0.run(input);
        if output.is_subnormal() && input.abs() < f32::MIN_POSITIVE {
            self.0.reset_state();
            return 0.0;
        }
        output
    }
}

struct LegacyDf1Split {
    low: [LegacyDf1Section; 2],
    high: [LegacyDf1Section; 2],
    allpass: Vec<LegacyDf1Section>,
}

struct LegacyDf1Crossover {
    splits: Vec<LegacyDf1Split>,
    frame: Vec<f32>,
}

impl LegacyDf1Crossover {
    fn new(frequencies: &[f32], rate: f32) -> Self {
        let splits = frequencies
            .iter()
            .enumerate()
            .map(|(index, &frequency)| LegacyDf1Split {
                low: std::array::from_fn(|_| LegacyDf1Section::new(Type::LowPass, frequency, rate)),
                high: std::array::from_fn(|_| {
                    LegacyDf1Section::new(Type::HighPass, frequency, rate)
                }),
                allpass: frequencies[index + 1..]
                    .iter()
                    .map(|&later| LegacyDf1Section::new(Type::AllPass, later, rate))
                    .collect(),
            })
            .collect();
        Self {
            splits,
            frame: vec![0.0; frequencies.len() + 1],
        }
    }

    fn sum_block(&mut self, input: &[f32], band_gains: &[Vec<f32>], output: &mut [f32]) {
        for (idx, (&sample, out)) in input.iter().zip(output.iter_mut()).enumerate() {
            let mut high = sample;
            if let Some((high_band, lower)) = self.frame.split_last_mut() {
                for (split, low) in self.splits.iter_mut().zip(lower) {
                    *low = split.low[0].run(high);
                    *low = split.low[1].run(*low);
                    high = split.high[0].run(high);
                    high = split.high[1].run(high);
                    for section in &mut split.allpass {
                        *low = section.run(*low);
                    }
                }
                *high_band = high;
            }
            *out = self
                .frame
                .iter()
                .zip(band_gains)
                .fold(0.0_f32, |acc, (band, gain)| band.mul_add(gain[idx], acc));
        }
    }
}

fn eq_cutoffs_hz(bands: usize) -> Vec<f32> {
    let last = f32::from(u16::try_from(bands.saturating_sub(1)).expect("band count"));
    let first = 60.0_f32.log10();
    let step = (18_000.0_f32.log10() - first) / last;
    let centers: Vec<f32> = (0..bands)
        .map(|band| {
            let b = f32::from(u16::try_from(band).expect("band index"));
            10.0_f32.powf(b.mul_add(step, first))
        })
        .collect();
    centers
        .windows(2)
        .map(|pair| (pair[0] * pair[1]).sqrt())
        .collect()
}

fn run_tpt_sum(
    filter: &mut Crossover,
    input: &[f32],
    gains: &[Vec<f32>],
    sanitize_input: bool,
) -> Vec<f32> {
    let frames = input.len();
    let mut sanitized = input.to_vec();
    if sanitize_input {
        kithara_dsp::sanitize(&mut sanitized);
    }
    let mut band_planes = vec![0.0_f32; gains.len() * frames];
    let split = filter.split(&[sanitized.as_slice()], &mut [band_planes.as_mut_slice()]);
    assert_eq!(split, frames);
    let mut output = vec![0.0_f32; frames];
    for (band, gain) in band_planes.chunks_exact(frames).zip(gains) {
        kithara_dsp::mul_add(band, gain, &mut output);
    }
    output
}

fn deviation_stats(tpt: &[f32], df1: &[f32]) -> (f64, f64, usize, usize) {
    let mut max_abs = 0.0_f64;
    let mut sum_sq = 0.0_f64;
    let mut finite_pairs = 0_usize;
    let mut tpt_nonfinite = 0_usize;
    let mut df1_nonfinite = 0_usize;

    for (&a, &b) in tpt.iter().zip(df1) {
        if !a.is_finite() {
            tpt_nonfinite += 1;
        }
        if !b.is_finite() {
            df1_nonfinite += 1;
        }
        if a.is_finite() && b.is_finite() {
            let diff = (f64::from(a) - f64::from(b)).abs();
            max_abs = max_abs.max(diff);
            sum_sq += diff * diff;
            finite_pairs += 1;
        }
    }
    let rms = if finite_pairs == 0 {
        0.0
    } else {
        (sum_sq / finite_pairs.to_f64().expect("finite count fits f64")).sqrt()
    };
    (max_abs, rms, tpt_nonfinite, df1_nonfinite)
}

#[kithara::test]
fn tpt_vs_legacy_df1_numerical_deviation_matrix() {
    for bands in [3_usize, 10] {
        let cutoffs_f32 = eq_cutoffs_hz(bands);
        let cutoffs_hz: Vec<_> = cutoffs_f32
            .iter()
            .map(|&freq| hz(f64::from(freq)))
            .collect();
        for rate in [44_100_u32, 48_000] {
            verify_df1_matrix_steady_tones(bands, &cutoffs_f32, &cutoffs_hz, rate);
            verify_df1_matrix_dynamic_regimes(bands, &cutoffs_f32, &cutoffs_hz, rate);
        }
    }
}

fn verify_df1_matrix_steady_tones(
    bands: usize,
    cutoffs_f32: &[f32],
    cutoffs_hz: &[Hertz<f64>],
    rate: u32,
) {
    const WARMUP: usize = 4096;
    const EQUAL_GAIN_DB: f32 = -6.0;

    let rate_f32 = rate.to_f32().expect("rate fits f32");
    let rate_hz = hz(f64::from(rate));
    let linear_gain = 10.0_f32.powf(EQUAL_GAIN_DB / 20.0);
    let measure = usize::try_from(rate / 10).expect("window fits usize");
    let frames = WARMUP + measure;
    let gains = vec![vec![linear_gain; frames]; bands];

    for tone in [50_u32, 250, 1_000, 8_000, 16_000] {
        let input: Vec<f32> = (0..frames)
            .map(|frame| {
                let phase = std::f64::consts::TAU
                    * f64::from(tone)
                    * frame.to_f64().expect("frame fits f64")
                    / f64::from(rate);
                (0.125 * phase.sin()).to_f32().expect("bounded tone")
            })
            .collect();
        let mut tpt = Crossover::new(NonZeroUsize::MIN, cutoffs_hz, rate_hz).expect("TPT");
        let mut df1 = LegacyDf1Crossover::new(cutoffs_f32, rate_f32);
        let tpt_out = run_tpt_sum(&mut tpt, &input, &gains, true);
        let mut df1_out = vec![0.0_f32; frames];
        df1.sum_block(&input, &gains, &mut df1_out);

        let energy = |samples: &[f32]| {
            samples
                .iter()
                .map(|sample| f64::from(*sample).powi(2))
                .sum::<f64>()
        };
        let input_energy = energy(&input[WARMUP..]);
        let tpt_mag = (energy(&tpt_out[WARMUP..]) / input_energy).sqrt();
        let df1_mag = (energy(&df1_out[WARMUP..]) / input_energy).sqrt();
        let tpt_mag_err = (tpt_mag - f64::from(linear_gain)).abs();
        let df1_mag_err = (df1_mag - f64::from(linear_gain)).abs();
        let (max_abs_diff, rms_diff, tpt_nonfinite, df1_nonfinite) =
            deviation_stats(&tpt_out[WARMUP..], &df1_out[WARMUP..]);

        assert!(
            tpt_mag_err <= 1.0e-5,
            "TPT magnitude err {tpt_mag_err} (bands={bands}, rate={rate}, tone={tone})"
        );
        assert_eq!(tpt_nonfinite, 0);
        assert_eq!(df1_nonfinite, 0);
        assert!(max_abs_diff > 0.0, "expected f64 TPT vs f32 DF1 deviation");
        println!(
            "DF1_TPT_MATRIX,bands={bands},rate={rate},regime=steady_{tone}hz,tpt_mag_err={tpt_mag_err:.3e},df1_mag_err={df1_mag_err:.3e},max_abs_diff={max_abs_diff:.3e},rms_diff={rms_diff:.3e},tpt_nonfinite={tpt_nonfinite},df1_nonfinite={df1_nonfinite}"
        );
    }
}

fn verify_df1_matrix_dynamic_regimes(
    bands: usize,
    cutoffs_f32: &[f32],
    cutoffs_hz: &[Hertz<f64>],
    rate: u32,
) {
    let rate_f32 = rate.to_f32().expect("rate fits f32");
    let rate_hz = hz(f64::from(rate));
    let mut tpt = Crossover::new(NonZeroUsize::MIN, cutoffs_hz, rate_hz).expect("TPT");
    let mut df1 = LegacyDf1Crossover::new(cutoffs_f32, rate_f32);

    let moving_frames = 1024;
    let moving_input: Vec<f32> = (0..moving_frames)
        .map(|frame| {
            let t = frame.to_f64().expect("frame fits f64") / f64::from(rate);
            (0.15
                * ((std::f64::consts::TAU * 100.0 * t).sin()
                    + (std::f64::consts::TAU * 1_000.0 * t).sin()
                    + (std::f64::consts::TAU * 8_000.0 * t).sin()))
            .to_f32()
            .expect("bounded multitone")
        })
        .collect();
    let db_a = [-12.0_f32, 3.0, -6.0];
    let db_b = [4.5_f32, -18.0, 2.0];
    let moving_gains: Vec<Vec<f32>> = (0..bands)
        .map(|band| {
            let start = 10.0_f32.powf(db_a[band % db_a.len()] / 20.0);
            let end = 10.0_f32.powf(db_b[band % db_b.len()] / 20.0);
            (0..moving_frames)
                .map(|frame| {
                    let alpha = (frame.min(512).to_f32().expect("frame fits f32")) / 512.0;
                    start + (end - start) * alpha
                })
                .collect()
        })
        .collect();

    let tpt_moving = run_tpt_sum(&mut tpt, &moving_input, &moving_gains, true);
    let mut df1_moving = vec![0.0_f32; moving_frames];
    df1.sum_block(&moving_input, &moving_gains, &mut df1_moving);
    let (max_abs, rms, tpt_nf, df1_nf) = deviation_stats(&tpt_moving, &df1_moving);
    assert_eq!(tpt_nf, 0);
    assert_eq!(df1_nf, 0);
    assert!(max_abs > 0.0);
    println!(
        "DF1_TPT_MATRIX,bands={bands},rate={rate},regime=asymmetric_moving,tpt_mag_err=n/a,df1_mag_err=n/a,max_abs_diff={max_abs:.3e},rms_diff={rms:.3e},tpt_nonfinite={tpt_nf},df1_nonfinite={df1_nf}"
    );

    let quiet_frames = 8192;
    let quiet_input: Vec<f32> = (0..quiet_frames)
        .map(|frame| {
            if frame < 512 {
                if frame % 2 == 0 { 1.0e-10 } else { -1.0e-10 }
            } else {
                0.0
            }
        })
        .collect();
    let quiet_gains: Vec<Vec<f32>> = (0..bands)
        .map(|band| {
            let g = 10.0_f32.powf(db_b[band % db_b.len()] / 20.0);
            vec![g; quiet_frames]
        })
        .collect();
    let tpt_quiet = run_tpt_sum(&mut tpt, &quiet_input, &quiet_gains, true);
    let mut df1_quiet = vec![0.0_f32; quiet_frames];
    df1.sum_block(&quiet_input, &quiet_gains, &mut df1_quiet);
    let (q_max, q_rms, qt_nf, qd_nf) = deviation_stats(&tpt_quiet, &df1_quiet);
    assert_eq!(qt_nf, 0);
    assert_eq!(qd_nf, 0);
    assert!(
        tpt_quiet[quiet_frames - 1].abs() <= 1.0e-9,
        "bands={bands} rate={rate} quiet tail={}",
        tpt_quiet[quiet_frames - 1]
    );
    println!(
        "DF1_TPT_MATRIX,bands={bands},rate={rate},regime=quiet_decay,tpt_mag_err=n/a,df1_mag_err=n/a,max_abs_diff={q_max:.3e},rms_diff={q_rms:.3e},tpt_nonfinite={qt_nf},df1_nonfinite={qd_nf}"
    );

    let mut path_input = vec![0.125_f32; 256];
    for (slot, value) in path_input.iter_mut().zip([
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::from_bits(1),
        -f32::from_bits(1),
        -0.0,
    ]) {
        *slot = value;
    }
    let path_gains: Vec<Vec<f32>> = moving_gains.iter().map(|g| g[..256].to_vec()).collect();
    let tpt_path = run_tpt_sum(&mut tpt, &path_input, &path_gains, true);
    let mut df1_path = vec![0.0_f32; 256];
    df1.sum_block(&path_input, &path_gains, &mut df1_path);
    let (p_max, p_rms, pt_nf, pd_nf) = deviation_stats(&tpt_path, &df1_path);
    assert_eq!(pt_nf, 0, "sanitized TPT must never emit non-finite output");
    println!(
        "DF1_TPT_MATRIX,bands={bands},rate={rate},regime=pathological_burst,tpt_mag_err=n/a,df1_mag_err=n/a,max_abs_diff={p_max:.3e},rms_diff={p_rms:.3e},tpt_nonfinite={pt_nf},df1_nonfinite={pd_nf}"
    );
}
