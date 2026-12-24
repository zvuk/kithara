#![forbid(unsafe_code)]

use std::{f64::consts::TAU, num::NonZeroU32};

use ebur128::{EbuR128, Mode};
use kithara_effects::{
    DeckEffect, FxParamChange, FxParamMapping, FxParamUnit, FxSlot,
    glue_compressor::{Amount, GlueCompressor, GlueCompressorConfig, GlueCompressorParam},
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

fn render(effect: &mut GlueCompressor, input: [&[f32]; 2], block: usize) -> [Vec<f32>; 2] {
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
    let difference = integrated_lufs(&output) - integrated_lufs(&input);
    assert!(
        difference.abs() <= 1.0,
        "{kind:?}, amount {amount}: {difference} LU"
    );
}

fn lift(output: &[f32], input: &[f32]) -> f64 {
    let power = |plane: &[f32]| plane.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
    10.0 * (power(output) / power(input)).log10()
}

/// Glue at full Amount starts from rest, and the mix joins it at once or after
/// some seconds of silence. Every half second from there is as loud as the
/// input within 1 dB, the first one too.
#[kithara::test]
#[case::at_once(0)]
#[case::after_silence(5 * 48_000)]
fn glue_compressor_from_rest_does_not_change_how_loud_the_mix_is(#[case] silence: usize) {
    const HALF_SECOND: usize = 24_000;
    let [left, right] = reference(Corpus::Loud);
    let input = [&left[..6 * HALF_SECOND], &right[..6 * HALF_SECOND]];
    let mut effect = compressor(48_000, 1.0);
    let _ = render(&mut effect, [&vec![0.0; silence]; 2], 257);
    let [output, _] = render(&mut effect, input, 257);
    let windows = output.chunks(HALF_SECOND).zip(left.chunks(HALF_SECOND));
    for (window, (out, dry)) in windows.enumerate() {
        let difference = lift(out, dry);
        assert!(difference.abs() <= 1.0, "window {window}: {difference} dB");
    }
}

/// A second of quiet sine leads to a loud one. A lead just under the knee
/// asks for no reduction and one just over it for almost none, so the loud
/// part must sound alike after both.
#[kithara::test]
#[case(44_100)]
#[case(48_000)]
#[case(96_000)]
fn glue_compressor_gain_does_not_hang_on_a_lead_at_the_knee(#[case] rate: u32) {
    let second = rate.to_usize().expect("frames");
    let sine = |frame: u32| (TAU * 100.0 * f64::from(frame) / f64::from(rate)).sin();
    let loud_after = |lead: f64| {
        let level = |frame| if frame < rate { lead } else { 1.0 };
        let input: Vec<_> = (0..rate * 3 / 2)
            .map(|frame| (level(frame) * sine(frame)).to_f32().expect("bounded"))
            .collect();
        let [output, _] = render(&mut compressor(rate, 1.0), [&input, &input], 127);
        lift(&output[second..], &input[second..])
    };
    let [under, over] = [0.1777, 0.1780].map(loud_after);
    assert!((under - over).abs() <= 0.05, "{under} dB and {over} dB");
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
    let mut actual = compressor(48_000, 1.0);
    let mut expected = compressor(48_000, 1.0);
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
    let deepest = reference[1].iter().copied().fold(1.0, f32::min);
    assert!(deepest < 0.8, "finite channel must drive compression");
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
