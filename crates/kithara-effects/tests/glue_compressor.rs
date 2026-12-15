#![forbid(unsafe_code)]

use std::{f64::consts::TAU, num::NonZeroU32};

use kithara_effects::{
    DeckEffect, FxParamChange, FxParamMapping, FxParamUnit, FxSlot,
    glue_compressor::{Amount, GlueCompressor, GlueCompressorConfig, GlueCompressorParam},
};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::ToPrimitive;

fn rate(hz: u32) -> NonZeroU32 {
    NonZeroU32::new(hz).expect("test sample rate must be non-zero")
}

fn compressor(hz: u32, amount: f64, bpm: f64) -> GlueCompressor {
    let config = GlueCompressorConfig::builder()
        .amount(Amount::checked(amount).expect("test amount must be within 0..=1"))
        .build();
    let mut effect =
        GlueCompressor::new(rate(hz), rate(96_000), config).expect("valid glue compressor config");
    effect
        .set_tempo_bpm(bpm)
        .expect("test BPM must be within valid range");
    effect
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

fn energy(input: &[f32]) -> f64 {
    input.iter().map(|&x| f64::from(x).powi(2)).sum()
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
    let mut effect = compressor(48_000, 0.0, 120.0);
    let output = render(&mut effect, [&input, &input], 3);
    for channel in output {
        assert!(
            channel
                .iter()
                .zip(input)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
    }
    assert_eq!(effect.take_gain_reduction_db(), 0.0);
}

#[kithara::test]
fn glue_compressor_kick_first_ten_ms_pass_within_one_db() {
    for hz in [44_100, 48_000, 96_000] {
        for bed_level in [0.01, 0.2] {
            let mut effect = compressor(hz, 1.0, 125.0);
            let bed = vec![bed_level; usize::try_from(hz * 6).unwrap()];
            let _ = render(&mut effect, [&bed, &bed], 127);
            let kick: Vec<f32> = (0..hz / 100)
                .map(|frame| {
                    let t = f64::from(frame) / f64::from(hz);
                    (f64::from(bed_level) + 0.95 * (-t * 15.0).exp() * (TAU * 60.0 * t).cos())
                        .to_f32()
                        .unwrap()
                })
                .collect();
            let output = render(&mut effect, [&kick, &kick], 37);
            for (&dry, &wet) in kick
                .iter()
                .zip(&output[0])
                .filter(|(dry, _)| dry.abs() > 0.01)
            {
                let change = 20.0 * f64::from(wet / dry).log10();
                assert!(change.abs() <= 1.0, "{hz} Hz, bed {bed_level}: {change} dB");
            }
        }
    }
}

#[kithara::test]
fn glue_compressor_output_recovers_within_an_eighth_note_from_release_onset() {
    for hz in [44_100, 48_000, 96_000] {
        for bpm in [100.0, 125.0, 150.0] {
            let mut effect = compressor(hz, 1.0, bpm);
            let burst = vec![1.0; usize::try_from(hz / 2).unwrap()];
            let _ = render(&mut effect, [&burst, &burst], 257);
            assert!(effect.take_gain_reduction_db() > 5.0);
            let frames = (30.0 / bpm * f64::from(hz)).ceil().to_usize().unwrap();
            let reference = vec![0.001; frames];
            let output = render(&mut effect, [&reference, &reference], 37);
            let onset_db = 20.0 * f64::from(output[0][0] / reference[0]).log10();
            assert!(onset_db < -1.0, "release must start attenuated: {onset_db}");
            let final_db = 20.0 * f64::from(output[0][frames - 1] / reference[frames - 1]).log10();
            assert!(final_db.abs() < 1.0, "{hz} Hz, {bpm} BPM: {final_db} dB");
        }
    }
}

#[kithara::test]
fn glue_compressor_reduction_is_capped_linked_and_reports_the_interval_maximum() {
    let mut effect = compressor(48_000, 1.0, 125.0);
    let burst: Vec<f32> = (0..48_000)
        .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
        .collect();
    let right: Vec<f32> = burst.iter().map(|x| -0.25 * x).collect();
    let output = render(&mut effect, [&burst, &right], 127);
    assert!(
        output[0]
            .iter()
            .zip(&output[1])
            .all(|(&l, &r)| r == -0.25 * l)
    );
    let peak = effect.take_gain_reduction_db();
    assert!(peak > 5.9 && peak <= 6.0, "peak {peak}");
    assert_eq!(effect.take_gain_reduction_db(), 0.0);
    let silence = vec![0.0; 48_000];
    let _ = render(&mut effect, [&silence, &silence], 257);
    let released = effect.take_gain_reduction_db();
    assert!(released > 5.0 && released <= peak);
    let _ = render(&mut effect, [&[0.0], &[0.0]], 1);
    assert!(effect.take_gain_reduction_db() < 0.001);
    assert!(effect.tail_exhausted());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Corpus {
    Quiet,
    Hot,
    Transients,
    Asymmetric,
    Gated,
}

/// Deterministic stress corpus: quiet and hot masters, transient trains,
/// asymmetric stereo and alternating loud passages with silence.
fn stress_corpus(kind: Corpus, hz: u32) -> [Vec<f32>; 2] {
    let frames = hz * 12;
    let left: Vec<f32> = (0..frames)
        .map(|frame| {
            let t = f64::from(frame) / f64::from(hz);
            let tone = (TAU * 220.0 * t).sin();
            let beat = t.rem_euclid(0.48);
            let value = match kind {
                Corpus::Quiet => 0.08 * tone + 0.12 * (-beat * 25.0).exp() * (TAU * 60.0 * t).sin(),
                Corpus::Hot => (3.0 * tone).clamp(-0.95, 0.95),
                Corpus::Transients => {
                    0.04 * tone + 0.9 * (-beat * 20.0).exp() * (TAU * 60.0 * t).sin()
                }
                Corpus::Asymmetric => 0.45 * tone + 0.25 * (TAU * 877.0 * t).sin(),
                Corpus::Gated => {
                    if t.rem_euclid(2.0) < 1.0 {
                        0.9 * tone
                    } else {
                        0.0
                    }
                }
            };
            value
                .to_f32()
                .expect("finite corpus sample converts to f32")
        })
        .collect();
    let right = left
        .iter()
        .map(|x| {
            if kind == Corpus::Asymmetric {
                -0.125 * x
            } else {
                *x
            }
        })
        .collect();
    [left, right]
}

#[kithara::test]
fn glue_compressor_stress_corpus_loudness_matches_within_one_db_over_amount_range() {
    for kind in [
        Corpus::Quiet,
        Corpus::Hot,
        Corpus::Transients,
        Corpus::Asymmetric,
        Corpus::Gated,
    ] {
        let input = stress_corpus(kind, 48_000);
        let dry_energy = energy(&input[0]) + energy(&input[1]);
        for amount in [0.0, 0.1, 1.0 / 3.0, 0.5, 0.75, 1.0] {
            let mut effect = compressor(48_000, amount, 125.0);
            let output = render(&mut effect, [&input[0], &input[1]], 257);
            let wet_energy = energy(&output[0]) + energy(&output[1]);
            let db = 10.0 * (wet_energy / dry_energy).log10();
            assert!(
                db.abs() <= 1.0,
                "corpus {kind:?}, amount {amount}: {db} dB RMS"
            );
        }
    }
}

#[kithara::test]
fn glue_compressor_controls_are_ranged_and_amount_changes_are_continuous() {
    let mut effect = compressor(48_000, 0.0, 120.0);
    let domains = effect.parameters().to_vec();
    assert_eq!(domains.len(), 1);
    assert_eq!(domains[0].range(), &(0.0..=1.0));
    assert_eq!(domains[0].unit(), FxParamUnit::Ratio);
    assert_eq!(domains[0].mapping(), Some(FxParamMapping::Linear));
    for value in [-1.0, 1.01, f64::NAN, f64::INFINITY] {
        assert!(Amount::checked(value).is_none());
        assert!(
            effect
                .set(FxParamChange {
                    index: GlueCompressorParam::Amount as usize,
                    value
                })
                .is_err()
        );
    }
    assert!(
        effect
            .set(FxParamChange {
                index: 1,
                value: 0.5
            })
            .is_err()
    );
    for bpm in [-1.0, 0.0, 1001.0, f64::NAN, f64::INFINITY] {
        assert!(effect.set_tempo_bpm(bpm).is_err());
    }
    assert!(effect.retune(rate(192_000)).is_err());
    for bpm in [1.0, 1000.0, 120.0] {
        effect.set_tempo_bpm(bpm).unwrap();
    }
    effect
        .set(FxParamChange {
            index: GlueCompressorParam::Amount as usize,
            value: 1.0,
        })
        .unwrap();
    let input = vec![0.75; 48_000];
    let active = render(&mut effect, [&input, &input], 37);
    assert!((active[0][0] - 0.75).abs() < 0.001);
    assert!(active[0].windows(2).all(|w| (w[1] - w[0]).abs() < 0.001));
    effect
        .set(FxParamChange {
            index: GlueCompressorParam::Amount as usize,
            value: 0.0,
        })
        .unwrap();
    let bypass = render(&mut effect, [&input, &input], 64);
    assert!((bypass[0][0] - active[0][47_999]).abs() < 0.001);
    assert!(bypass[0].windows(2).all(|w| (w[1] - w[0]).abs() < 0.001));
    assert!(
        bypass[0][1439..]
            .iter()
            .all(|sample| sample.to_bits() == 0.75_f32.to_bits())
    );
    effect.retune(rate(96_000)).unwrap();
    assert_eq!(effect.parameters(), domains);
}

#[kithara::test]
fn glue_compressor_partitions_shapes_silence_and_slot_follow_the_effect_contract() {
    let input = stress_corpus(Corpus::Transients, 8000);
    let mut whole = compressor(8000, 1.0, 125.0);
    let mut split = compressor(8000, 1.0, 125.0);
    let expected = render(&mut whole, [&input[0], &input[1]], input[0].len());
    let actual = render(&mut split, [&input[0], &input[1]], 37);
    assert_eq!(expected, actual);
    let config = GlueCompressorConfig::default();
    let mut slot = config
        .prepare(rate(48_000), rate(96_000), &pools())
        .unwrap();
    let mut left = [1.0; 2];
    let mut right = [1.0; 3];
    slot.process([&[0.5; 2], &[0.5; 2]], [&mut left, &mut right]);
    assert_eq!(left, [0.0; 2]);
    assert_eq!(right, [0.0; 3]);
    slot.process([&[], &[]], [&mut [], &mut []]);
    let mut effect = compressor(48_000, 1.0, 120.0);
    let output = render(&mut effect, [&[f32::NAN, 0.0], &[f32::INFINITY, 0.0]], 1);
    assert!(output.iter().flatten().all(|sample| *sample == 0.0));
    assert_eq!(effect.take_gain_reduction_db(), 0.0);
}

#[kithara::test]
fn glue_compressor_mid_release_tempo_change_changes_recovery_without_reset() {
    let mut slow = compressor(48_000, 1.0, 100.0);
    let mut fast = compressor(48_000, 1.0, 100.0);
    let burst = vec![1.0; 24_000];
    let _ = render(&mut slow, [&burst, &burst], 257);
    let _ = render(&mut fast, [&burst, &burst], 257);
    assert_eq!(slow.take_gain_reduction_db(), fast.take_gain_reduction_db());
    fast.set_tempo_bpm(150.0).unwrap();
    let _ = render(&mut fast, [&[0.0], &[0.0]], 1);
    assert!(fast.take_gain_reduction_db() > 5.9);
    let _ = render(&mut slow, [&[0.0], &[0.0]], 1);
    let _ = slow.take_gain_reduction_db();
    let silence = vec![0.0; 4800];
    let _ = render(&mut slow, [&silence, &silence], 127);
    let _ = render(&mut fast, [&silence, &silence], 127);
    let _ = slow.take_gain_reduction_db();
    let _ = fast.take_gain_reduction_db();
    let _ = render(&mut slow, [&[0.0], &[0.0]], 1);
    let _ = render(&mut fast, [&[0.0], &[0.0]], 1);
    let (slow_db, fast_db) = (slow.take_gain_reduction_db(), fast.take_gain_reduction_db());
    assert!(fast_db < slow_db - 0.5, "fast {fast_db}, slow {slow_db}");
}

#[kithara::test]
fn glue_compressor_attack_reaches_its_time_constant_in_thirty_ms() {
    let mut effect = compressor(48_000, 1.0, 125.0);
    let burst = vec![1.0; 1440];
    let _ = render(&mut effect, [&burst, &burst], 37);
    let reduction = effect.take_gain_reduction_db();
    assert!((reduction / 6.0 - (1.0 - (-1.0_f64).exp())).abs() < 0.002);
}

#[kithara::test]
fn glue_compressor_idle_active_input_reports_zero_reduction() {
    let mut effect = compressor(48_000, 1.0, 125.0);
    let input = vec![0.001; 48_000];
    let output = render(&mut effect, [&input, &input], 64);
    assert_eq!(output[0], input);
    assert_eq!(effect.take_gain_reduction_db(), 0.0);
}

#[kithara::test]
fn glue_compressor_first_zero_effective_amount_frame_is_bit_exact() {
    for hz in [44_100, 48_000, 96_000] {
        for block in [1, 37, 5000] {
            let mut effect = compressor(hz, 1.0, 125.0);
            let burst = vec![0.75; usize::try_from(hz / 2).unwrap()];
            let _ = render(&mut effect, [&burst, &burst], 257);
            effect
                .set(FxParamChange {
                    index: GlueCompressorParam::Amount as usize,
                    value: 0.0,
                })
                .unwrap();
            let first_zero = usize::try_from(hz * 3 / 100).unwrap() - 1;
            let mut input = vec![0.75; first_zero + 32];
            for (slot, value) in input[first_zero..].iter_mut().zip(
                [f32::from_bits(0x7fc0_1234), -0.0, f32::INFINITY, -0.25]
                    .into_iter()
                    .cycle(),
            ) {
                *slot = value;
            }
            let output = render(&mut effect, [&input, &input], block);
            assert_ne!(
                output[0][first_zero - 1].to_bits(),
                input[first_zero - 1].to_bits()
            );
            for channel in output {
                assert!(
                    channel[first_zero..]
                        .iter()
                        .zip(&input[first_zero..])
                        .all(|(wet, dry)| wet.to_bits() == dry.to_bits()),
                    "{hz} Hz, block {block}: drift after the zero boundary"
                );
            }
        }
    }
}

#[kithara::test]
fn glue_compressor_loud_silence_quiet_and_kick_do_not_inherit_makeup_boost() {
    for bpm in [100.0, 125.0, 150.0] {
        for silence_seconds in [30.0 / bpm, 1.0] {
            for quiet in [true, false] {
                let mut effect = compressor(48_000, 1.0, bpm);
                let loud = vec![1.0; 48_000 * 8];
                let _ = render(&mut effect, [&loud, &loud], 257);
                let silence = vec![0.0; (48_000.0 * silence_seconds).ceil().to_usize().unwrap()];
                let _ = render(&mut effect, [&silence, &silence], 37);
                let input: Vec<f32> = (0..480)
                    .map(|frame| {
                        if quiet {
                            0.001
                        } else {
                            (0.95 * (-f64::from(frame) / 3200.0).exp())
                                .to_f32()
                                .unwrap()
                        }
                    })
                    .collect();
                let output = render(&mut effect, [&input, &input], 37);
                for (&wet, &dry) in output[0].iter().zip(&input) {
                    let db = 20.0 * f64::from(wet / dry).log10();
                    assert!(
                        db <= 1.0,
                        "{bpm} BPM, silence {silence_seconds}, quiet {quiet}: {db} dB"
                    );
                    if quiet {
                        assert!(db.abs() <= 1.0, "quiet passage has {db} dB gain");
                    }
                }
            }
        }
    }
}

#[kithara::test]
fn glue_compressor_bypass_discards_power_history_before_reactivation() {
    let mut used = compressor(48_000, 1.0, 125.0);
    let loud = vec![1.0; 48_000 * 8];
    let _ = render(&mut used, [&loud, &loud], 257);
    used.set(FxParamChange {
        index: GlueCompressorParam::Amount as usize,
        value: 0.0,
    })
    .unwrap();
    let transition = vec![0.001; 1440];
    let _ = render(&mut used, [&transition, &transition], 37);
    let bypass_input = vec![0.01; 2400];
    let bypass = render(&mut used, [&bypass_input, &bypass_input], 257);
    assert_eq!(bypass[0], bypass_input);
    assert!(used.take_gain_reduction_db() > 5.0);
    assert_eq!(used.take_gain_reduction_db(), 0.0);
    let mut fresh = compressor(48_000, 0.0, 125.0);
    for effect in [&mut used, &mut fresh] {
        effect
            .set(FxParamChange {
                index: GlueCompressorParam::Amount as usize,
                value: 1.0,
            })
            .unwrap();
    }
    let input = vec![0.001; 4800];
    let actual = render(&mut used, [&input, &input], 37);
    let expected = render(&mut fresh, [&input, &input], 257);
    assert_eq!(actual, expected);
    assert_eq!(actual[0], input);
}

#[kithara::test]
fn glue_compressor_above_knee_quiet_after_silence_cannot_recover_stale_makeup() {
    for hz in [44_100, 48_000, 96_000] {
        let mut effect = compressor(hz, 1.0, 125.0);
        let loud = vec![1.0; usize::try_from(hz * 8).unwrap()];
        let _ = render(&mut effect, [&loud, &loud], 257);
        let silence = vec![0.0; usize::try_from(hz).unwrap()];
        let _ = render(&mut effect, [&silence, &silence], 37);
        let quiet = vec![0.05; usize::try_from(hz).unwrap()];
        let output = render(&mut effect, [&quiet, &quiet], 127);
        for &wet in &output[0] {
            let gain_db = 20.0 * f64::from(wet / 0.05).log10();
            assert!(
                gain_db.abs() < 0.25,
                "{hz} Hz: stale make-up gave {gain_db} dB"
            );
        }
        let reduction = effect.take_gain_reduction_db();
        assert!(reduction > 5.9);
        let _ = render(&mut effect, [&quiet[..1], &quiet[..1]], 1);
        assert!(effect.take_gain_reduction_db() > 0.01);
    }
}

#[kithara::test]
fn glue_compressor_gated_loudness_matches_over_the_complete_corpus() {
    let input = stress_corpus(Corpus::Gated, 48_000);
    let mut effect = compressor(48_000, 1.0, 125.0);
    let output = render(&mut effect, [&input[0], &input[1]], 257);
    let gain_db = 10.0 * (energy(&output[0]) / energy(&input[0])).log10();
    assert!(gain_db.abs() <= 1.0, "gated corpus: {gain_db} dB RMS");
    let first = energy(&output[0][..48_000]) / energy(&input[0][..48_000]);
    let last = energy(&output[0][480_000..528_000]) / energy(&input[0][480_000..528_000]);
    assert!(
        last > first,
        "silent gaps must preserve slow loudness learning"
    );
}
