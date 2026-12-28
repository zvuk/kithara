#![forbid(unsafe_code)]

use std::{
    f64::consts::TAU,
    num::{NonZeroU32, NonZeroUsize},
};

use ebur128::{EbuR128, Mode};
use kithara_effects::{
    DeckEffect, FxParamChange, FxParamMapping, FxParamUnit, FxSlot, LimiterConfig, LowestGain,
    PeakLimiter, Switch,
    glue_compressor::{Amount, GlueCompressor, GlueCompressorConfig, GlueCompressorParam},
    saturator::{Drive, Saturator, SaturatorConfig},
    sub_mono::{Frequency, SubMono, SubMonoConfig},
    tone::ToneConfig,
};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::ToPrimitive;

fn rate(hz: u32) -> NonZeroU32 {
    NonZeroU32::new(hz).expect("test sample rate must be non-zero")
}

fn compressor(hz: u32, amount: f64) -> GlueCompressor {
    let config = GlueCompressorConfig::builder()
        .amount(Amount::checked(amount).expect("test amount must be within 0..=1"))
        .build();
    GlueCompressor::new(rate(hz), rate(96_000), config).expect("valid glue compressor config")
}

fn render(effect: &mut dyn DeckEffect, input: [&[f32]; 2], block: usize) -> [Vec<f32>; 2] {
    let mut output = [vec![0.0; input[0].len()], vec![0.0; input[0].len()]];
    let [left, right] = &mut output;
    for (((a, b), l), r) in input[0]
        .chunks(block)
        .zip(input[1].chunks(block))
        .zip(left.chunks_mut(block))
        .zip(right.chunks_mut(block))
    {
        DeckEffect::process(effect, [a, b], [l, r]);
    }
    output
}

#[kithara::test]
fn glue_compressor_zero_is_bit_exact_including_signed_zero_and_non_finite() {
    let input = [
        0.0,
        -0.0,
        0.3,
        -1.0,
        f32::MIN_POSITIVE,
        f32::NAN,
        f32::INFINITY,
    ];
    let mut effect = compressor(48_000, 0.0);
    let output = render(&mut effect, [&input, &input], 3);
    for channel in output {
        assert!(
            channel
                .iter()
                .zip(input)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
    }
}

#[kithara::test]
fn glue_compressor_kick_from_rest_preserves_first_ten_ms_and_stereo_link() {
    let mut effect = compressor(48_000, 1.0);
    let burst = [1.0; 480];
    let right = [-0.25; 480];
    let output = render(&mut effect, [&burst, &right], 37);
    for (&left, &right) in output[0].iter().zip(&output[1]) {
        assert!(20.0 * f64::from(left).log10() >= -1.0);
        assert_eq!(right, -0.25 * left);
    }
}

#[derive(Clone, Copy, Debug)]
enum Corpus {
    Quiet,
    Loud,
    Crossfade,
}

/// Twelve-second quiet/loud masters and their four-second equal-power transition.
fn reference(kind: Corpus) -> [Vec<f32>; 2] {
    let mut left = Vec::with_capacity(48_000 * 12);
    let mut right = Vec::with_capacity(48_000 * 12);
    for frame in 0..48_000 * 12 {
        let t = f64::from(frame) / 48_000.0;
        let quiet = 0.08 * (TAU * 220.0 * t).sin()
            + 0.12 * (-t.rem_euclid(0.48) * 25.0).exp() * (TAU * 60.0 * t).sin();
        let loud = (3.0 * (TAU * 330.0 * t).sin()).clamp(-0.95, 0.95);
        let (quiet_gain, loud_gain) = match kind {
            Corpus::Quiet => (1.0, 0.0),
            Corpus::Loud => (0.0, 1.0),
            Corpus::Crossfade => {
                let phase = ((t - 4.0) / 4.0).clamp(0.0, 1.0) * TAU / 4.0;
                (phase.cos(), phase.sin())
            }
        };
        left.push(
            (quiet * quiet_gain + loud * loud_gain)
                .to_f32()
                .expect("corpus sample fits f32"),
        );
        right.push(
            (quiet * quiet_gain - loud * loud_gain)
                .to_f32()
                .expect("corpus sample fits f32"),
        );
    }
    [left, right]
}

fn integrated_lufs(planes: &[Vec<f32>; 2]) -> f64 {
    let mut meter = EbuR128::new(2, 48_000, Mode::I).expect("stereo BS.1770 meter");
    let interleaved: Vec<f32> = planes[0]
        .iter()
        .zip(&planes[1])
        .flat_map(|(&a, &b)| [a, b])
        .collect();
    meter
        .add_frames_f32(&interleaved)
        .expect("complete stereo frames");
    meter
        .loudness_global()
        .expect("non-silent integrated loudness")
}

#[kithara::test]
#[case::quiet_zero(Corpus::Quiet, 0.0)]
#[case::quiet_quarter(Corpus::Quiet, 0.25)]
#[case::quiet_default(Corpus::Quiet, 1.0 / 3.0)]
#[case::quiet_half(Corpus::Quiet, 0.5)]
#[case::quiet_three_quarters(Corpus::Quiet, 0.75)]
#[case::quiet_full(Corpus::Quiet, 1.0)]
#[case::loud_zero(Corpus::Loud, 0.0)]
#[case::loud_quarter(Corpus::Loud, 0.25)]
#[case::loud_default(Corpus::Loud, 1.0 / 3.0)]
#[case::loud_half(Corpus::Loud, 0.5)]
#[case::loud_three_quarters(Corpus::Loud, 0.75)]
#[case::loud_full(Corpus::Loud, 1.0)]
#[case::crossfade_zero(Corpus::Crossfade, 0.0)]
#[case::crossfade_quarter(Corpus::Crossfade, 0.25)]
#[case::crossfade_default(Corpus::Crossfade, 1.0 / 3.0)]
#[case::crossfade_half(Corpus::Crossfade, 0.5)]
#[case::crossfade_three_quarters(Corpus::Crossfade, 0.75)]
#[case::crossfade_full(Corpus::Crossfade, 1.0)]
fn glue_compressor_integrated_loudness_matches_within_one_lu(
    #[case] kind: Corpus,
    #[case] amount: f64,
) {
    let input = reference(kind);
    let output = render(&mut compressor(48_000, amount), [&input[0], &input[1]], 257);
    let level = level_difference(
        input.each_ref().map(Vec::as_slice),
        output.each_ref().map(Vec::as_slice),
    );
    assert!(level.abs() <= 1.0, "{kind:?}, amount {amount}: {level} dB");
    let difference = integrated_lufs(&output) - integrated_lufs(&input);
    assert!(
        difference.abs() <= 1.0,
        "{kind:?}, amount {amount}: {difference} LU"
    );
}

fn after_reset(amount: f64, lead: &[f32], body: [&[f32]; 2]) -> [Vec<f32>; 2] {
    let mut effect = compressor(48_000, amount);
    effect.reset();
    let _ = render(&mut effect, [lead, lead], 257);
    render(&mut effect, body, 257)
}

fn assert_same_gain(input: &[f32], first: &[f32], second: &[f32]) {
    assert_eq!(first.len(), input.len());
    assert_eq!(second.len(), input.len());
    for (frame, sample) in input.iter().enumerate() {
        if *sample != 0.0 {
            let ratio = f64::from(first[frame]) / f64::from(second[frame]);
            assert!((20.0 * ratio.log10()).abs() <= 0.05, "gain at {frame}");
        }
    }
}

fn level_difference(input: [&[f32]; 2], output: [&[f32]; 2]) -> f64 {
    let energy = |planes: [&[f32]; 2]| {
        planes
            .into_iter()
            .flatten()
            .map(|&sample| f64::from(sample).powi(2))
            .sum::<f64>()
    };
    10.0 * (energy(output) / energy(input)).log10()
}

fn assert_windows(input: [&[f32]; 2], output: &[Vec<f32>; 2]) {
    const WINDOW: usize = 24_000;
    for start in (0..input[0].len()).step_by(WINDOW) {
        let delta = level_difference(
            input.map(|plane| &plane[start..start + WINDOW]),
            output.each_ref().map(|plane| &plane[start..start + WINDOW]),
        );
        assert!(delta.abs() <= 1.0, "window at {start}: {delta} dB");
    }
}

#[kithara::test]
#[case(1.0 / 3.0)]
#[case(1.0)]
fn glue_compressor_keeps_each_half_second_of_a_loud_start(#[case] amount: f64) {
    let loud = reference(Corpus::Loud);
    let input = loud.each_ref().map(Vec::as_slice);
    let config = GlueCompressorConfig::builder()
        .amount(Amount::checked(amount).unwrap())
        .build();
    let mut switched = Switch::new(config)
        .prepare(rate(48_000), rate(96_000), &pools())
        .unwrap();
    switched.set(FxParamChange {
        index: 1,
        value: 1.0,
    });
    assert_windows(input, &render(switched.as_mut(), input, 257));
    let quiet = reference(Corpus::Quiet);
    for lead in [&[][..], &vec![0.0; 240_000], &quiet[0][..48_000]] {
        assert_windows(input, &after_reset(amount, lead, input));
    }
    let silence = after_reset(amount, &vec![0.0; 96_000], input);
    let low = after_reset(amount, &vec![1e-8; 96_000], input);
    assert_windows(input, &silence);
    assert_windows(input, &low);
    assert_same_gain(
        &input[0][..24_000],
        &silence[0][..24_000],
        &low[0][..24_000],
    );
}

#[kithara::test]
#[case(1.0 / 3.0)]
#[case(1.0)]
fn glue_compressor_knee_floor_lead_keeps_the_following_gain(#[case] amount: f64) {
    let tone = sine(100.0, 48_000, 1.0);
    let body = &tone[..24_000];
    let take = |offset: f64| {
        let peak = 10.0_f64.powf((-15.0 * amount + offset) / 20.0);
        let lead = sine(100.0, 48_000, peak);
        let wet = after_reset(amount, &lead, [body, body]);
        assert_windows([body, body], &wet);
        wet
    };
    assert_same_gain(body, &take(-0.1)[0], &take(0.1)[0]);
}

#[kithara::test]
fn glue_compressor_controls_are_ranged_and_amount_changes_are_continuous() {
    let mut effect = compressor(8000, 0.0);
    let domains = effect.parameters().to_vec();
    assert_eq!(domains.len(), 1);
    assert_eq!(domains[0].range(), &(0.0..=1.0));
    assert_eq!(domains[0].unit(), FxParamUnit::Ratio);
    assert_eq!(domains[0].mapping(), Some(FxParamMapping::Linear));
    for value in [-1.0, 1.01, f64::NAN, f64::INFINITY] {
        assert!(Amount::checked(value).is_none());
        assert!(effect.set(FxParamChange { index: 0, value }).is_err());
    }
    assert!(
        effect
            .set(FxParamChange {
                index: 1,
                value: 0.5
            })
            .is_err()
    );
    assert!(effect.retune(rate(192_000)).is_err());
    effect
        .set(FxParamChange {
            index: 0,
            value: 1.0,
        })
        .unwrap();
    let input = vec![0.75; 8000];
    let active = render(&mut effect, [&input, &input], 37);
    assert!((active[0][0] - 0.75).abs() < 0.001);
    // The 30 ms attack is the fastest legal gain movement: taking this input
    // to the 6 dB cap moves at most 0.0015 per sample at 8 kHz.
    assert!(active[0].windows(2).all(|w| (w[1] - w[0]).abs() < 0.002));
    effect
        .set(FxParamChange {
            index: 0,
            value: 0.0,
        })
        .unwrap();
    let bypass = render(&mut effect, [&input, &input], 64);
    assert!((bypass[0][0] - active[0][7999]).abs() < 0.001);
    assert!(bypass[0].windows(2).all(|w| (w[1] - w[0]).abs() < 0.001));
    // The Amount glide finishes first; residual make-up must keep decaying.
    assert_ne!(bypass[0][239].to_bits(), 0.75_f32.to_bits());
    let decay = vec![0.75; 8000 * 7];
    let settled = render(&mut effect, [&decay, &decay], 257);
    assert_eq!(settled[0].last().unwrap().to_bits(), 0.75_f32.to_bits());
    effect.retune(rate(96_000)).unwrap();
    assert_eq!(effect.parameters(), domains);
}

#[kithara::test]
fn glue_compressor_partitions_shapes_and_silence_follow_the_effect_contract() {
    let input: Vec<f32> = (0..8000)
        .map(|i| (f64::from(i) * 0.17).sin().to_f32().unwrap())
        .collect();
    let mut whole = compressor(8000, 1.0);
    let mut split = compressor(8000, 1.0);
    assert_eq!(
        render(&mut whole, [&input, &input], input.len()),
        render(&mut split, [&input, &input], 37)
    );
    let mut slot = GlueCompressorConfig::default()
        .prepare(rate(48_000), rate(96_000), &pools())
        .unwrap();
    let mut left = [1.0; 2];
    let mut right = [1.0; 3];
    slot.process([&[0.5; 2], &[0.5; 2]], [&mut left, &mut right]);
    assert_eq!(left, [0.0; 2]);
    assert_eq!(right, [0.0; 3]);
    slot.process([&[], &[]], [&mut [], &mut []]);
    let silence = [0.0; 100];
    let output = render(&mut whole, [&silence, &silence], 37);
    assert!(output.iter().flatten().all(|sample| *sample == 0.0));
    assert!(!whole.tail_exhausted());
}

#[kithara::test]
fn glue_compressor_tail_reports_pending_decay_and_silence_settles_before_resume() {
    let loud = [1.0_f32; 8000];
    let silence = [0.0_f32; 64];
    let resume = [0.5_f32; 800];
    let mut reference = compressor(8000, 1.0);
    let mut gated = compressor(8000, 1.0);
    render(&mut reference, [&loud, &loud], 64);
    render(&mut gated, [&loud, &loud], 64);
    assert!(
        !gated.tail_exhausted(),
        "a loud second leaves poles and make-up to decay"
    );
    let mut skipped = 0;
    for _ in 0..4200 {
        render(&mut reference, [&silence, &silence], 64);
        if gated.tail_exhausted() {
            skipped += 1;
        } else {
            render(&mut gated, [&silence, &silence], 64);
        }
    }
    assert!(skipped > 0, "the tail must retire during the silence");
    assert!(gated.tail_exhausted());
    let expected = render(&mut reference, [&resume, &resume], 64);
    let actual = render(&mut gated, [&resume, &resume], 64);
    assert_eq!(
        actual, expected,
        "resumed audio must not inherit stale gain"
    );
}

#[kithara::test]
#[case::nan_left(f32::NAN, true)]
#[case::infinity_left(f32::INFINITY, true)]
#[case::nan_right(f32::NAN, false)]
#[case::infinity_right(f32::NEG_INFINITY, false)]
fn glue_compressor_non_finite_detector_keeps_the_finite_channel(
    #[case] invalid: f32,
    #[case] invalid_left: bool,
) {
    for primed in [false, true] {
        let mut actual = compressor(48_000, 1.0);
        let mut expected = compressor(48_000, 1.0);
        if primed {
            let lead = vec![0.32; 48_000];
            for effect in [&mut actual, &mut expected] {
                let _ = render(effect, [&lead, &lead], 257);
            }
        }
        let finite = [1.0; 4800];
        let invalid_plane = [invalid; 4800];
        let silent = [0.0; 4800];
        let output = if invalid_left {
            render(&mut actual, [&invalid_plane, &finite], 37)
        } else {
            render(&mut actual, [&finite, &invalid_plane], 37)
        };
        let reference = render(&mut expected, [&silent, &finite], 37);
        assert_eq!(output[usize::from(invalid_left)], reference[1]);
        let minimum = output[usize::from(invalid_left)]
            .iter()
            .copied()
            .fold(f32::INFINITY, f32::min);
        assert!(minimum < 0.75, "finite channel minimum {minimum}");
        let gain = reference[1][4799];
        if primed {
            assert!(gain < 0.75, "finite channel must drive compression");
        } else {
            let target = 10.0_f32.powf((4.856 - 5.962) / 20.0);
            assert!((gain - target).abs() < 0.001, "gain from rest: {gain}");
        }
        assert!(output[usize::from(!invalid_left)].iter().all(|x| {
            if invalid.is_nan() {
                x.is_nan()
            } else {
                *x == invalid
            }
        }));
        assert_eq!(
            render(&mut actual, [&finite, &finite], 37),
            render(&mut expected, [&finite, &finite], 37)
        );
    }
}

#[kithara::test]
fn glue_compressor_reset_settles_target_and_clears_history_deterministically() {
    let mut used = compressor(48_000, 1.0);
    let burst = [1.0; 4800];
    let _ = render(&mut used, [&burst, &burst], 37);
    used.set(FxParamChange {
        index: GlueCompressorParam::Amount as usize,
        value: 0.25,
    })
    .unwrap();
    used.retune(rate(96_000)).unwrap();
    used.reset();
    let mut fresh = compressor(96_000, 0.25);
    assert_eq!(
        render(&mut used, [&burst, &burst], 37),
        render(&mut fresh, [&burst, &burst], 257)
    );
    used.reset();
    used.reset();
    fresh.reset();
    assert_eq!(
        render(&mut used, [&burst, &burst], 127),
        render(&mut fresh, [&burst, &burst], 37)
    );
    assert!(!used.tail_exhausted());
    used.reset();
    assert!(used.tail_exhausted());
}

#[kithara::test]
fn glue_compressor_slot_declares_its_amount_and_the_prepared_descriptor() {
    let config = GlueCompressorConfig::builder()
        .amount(Amount::checked(0.75).expect("0.75 lies in Amount"))
        .build();
    let declared = FxSlot::<()>::parameters(&config);
    let prepared = config
        .prepare(rate(48_000), rate(96_000), &pools())
        .expect("prepared glue compressor");
    assert_eq!(declared.len(), 1);
    assert_eq!(declared[0].initial(), 0.75);
    assert_eq!(prepared.parameters(), [declared[0].descriptor().clone()]);
}

fn assert_loudness(input: &[Vec<f32>; 2], output: &[Vec<f32>; 2], what: &str) {
    let difference = integrated_lufs(output) - integrated_lufs(input);
    assert!(difference.abs() <= 1.0, "{what}: {difference} LU");
}

fn sub(frequency: Frequency) -> SubMono {
    let config = SubMonoConfig::builder().frequency(frequency).build();
    SubMono::new(rate(48_000), rate(96_000), config).expect("valid sub mono config")
}

fn drive(value: f64) -> Saturator {
    let config = SaturatorConfig::builder()
        .drive(Drive::checked(value).expect("test drive must be within 0..=1"))
        .build();
    Saturator::new(rate(48_000), rate(96_000), config).expect("valid saturator config")
}

fn peak_limiter() -> PeakLimiter {
    PeakLimiter::new(
        rate(48_000),
        rate(96_000),
        NonZeroUsize::new(2).expect("stereo is non-zero"),
        LimiterConfig::default(),
        &pools(),
    )
    .expect("a stereo limiter fits the detector and the test region")
}

fn peak_reduction_db(planes: &mut [Vec<f32>; 2]) -> f64 {
    let mut limiter = peak_limiter();
    let [left, right] = planes;
    for (l, r) in left.chunks_mut(512).zip(right.chunks_mut(512)) {
        limiter.process_planar(&mut [l, r], []);
    }
    let gain = match limiter.take_lowest_gain() {
        LowestGain::Continued(gain) | LowestGain::Restarted(gain) => gain,
    };
    assert!(gain > 0.0, "limiter gain {gain}");
    -20.0 * f64::from(gain).log10()
}

fn peak(planes: &[Vec<f32>; 2]) -> f32 {
    planes
        .iter()
        .flatten()
        .map(|sample| sample.abs())
        .fold(0.0, f32::max)
}

fn sine(hz: f64, frames: usize, amplitude: f64) -> Vec<f32> {
    (0..frames)
        .map(|frame| {
            (amplitude * (TAU * hz * frame.to_f64().expect("frame") / 48_000.0).sin())
                .to_f32()
                .expect("bounded sine")
        })
        .collect()
}

fn opposite_bass(hz: f64, frames: usize, amplitude: f64) -> [Vec<f32>; 2] {
    let left = sine(hz, frames, amplitude);
    let right = left.iter().map(|sample| -*sample).collect();
    [left, right]
}

#[kithara::test]
#[case::quiet_min(Corpus::Quiet, Frequency::MIN)]
#[case::quiet_max(Corpus::Quiet, Frequency::MAX)]
#[case::loud_min(Corpus::Loud, Frequency::MIN)]
#[case::loud_max(Corpus::Loud, Frequency::MAX)]
#[case::crossfade_min(Corpus::Crossfade, Frequency::MIN)]
#[case::crossfade_max(Corpus::Crossfade, Frequency::MAX)]
fn sub_integrated_loudness_matches_within_one_lu(
    #[case] kind: Corpus,
    #[case] frequency: Frequency,
) {
    let input = reference(kind);
    let output = render(&mut sub(frequency), [&input[0], &input[1]], 257);
    assert_loudness(&input, &output, &format!("{kind:?}, Sub {frequency:?}"));
}

#[kithara::test]
#[case::quiet_zero(Corpus::Quiet, 0.0)]
#[case::quiet_full(Corpus::Quiet, 1.0)]
#[case::loud_zero(Corpus::Loud, 0.0)]
#[case::loud_full(Corpus::Loud, 1.0)]
#[case::crossfade_zero(Corpus::Crossfade, 0.0)]
#[case::crossfade_full(Corpus::Crossfade, 1.0)]
fn drive_preserves_loudness_and_limits_extra_peak_reduction(
    #[case] kind: Corpus,
    #[case] amount: f64,
) {
    let mut dry = reference(kind);
    let mut wet = render(&mut drive(amount), [&dry[0], &dry[1]], 257);
    assert_loudness(&dry, &wet, &format!("{kind:?}, Drive {amount}"));
    let increase = peak_reduction_db(&mut wet) - peak_reduction_db(&mut dry);
    assert!(
        increase <= 1.0,
        "{kind:?}, Drive {amount}: limiter reduction increase {increase} dB"
    );
}

#[kithara::test]
fn tone_boost_lets_the_peak_exceed_unity() {
    let mut tone = ToneConfig::default()
        .prepare(rate(48_000), rate(96_000), &pools())
        .expect("prepared tone");
    let boost = *tone.parameters()[0].range().end();
    for index in 0..3 {
        tone.set(FxParamChange {
            index,
            value: boost,
        });
    }
    let tone_in = sine(1_000.0, 96_000, 0.8);
    let output = render(tone.as_mut(), [&tone_in, &tone_in], 257);
    let output_peak = peak(&output);
    assert!(
        output_peak > 1.0,
        "Tone peak {output_peak} stays at or below unity"
    );
}

#[kithara::test]
#[case::min(Frequency::MIN, 20.0)]
#[case::max(Frequency::MAX, 100.0)]
fn sub_cancels_opposite_polarity_bass(#[case] frequency: Frequency, #[case] tone: f64) {
    const WARMUP: usize = 4_800;
    let input = opposite_bass(tone, 96_000, 0.5);
    let output = render(&mut sub(frequency), [&input[0], &input[1]], 257);
    for plane in &output {
        let residual = plane[WARMUP..]
            .iter()
            .map(|sample| sample.abs())
            .fold(0.0_f32, f32::max);
        assert!(
            residual > 0.0 && residual < 0.15,
            "{tone} Hz residual {residual}"
        );
    }
    let sum = output[0][WARMUP..]
        .iter()
        .zip(&output[1][WARMUP..])
        .map(|(left, right)| f64::from(*left + *right).abs())
        .fold(0.0, f64::max);
    assert!(sum <= 1e-5, "{tone} Hz under {frequency:?} sum {sum}");
}
