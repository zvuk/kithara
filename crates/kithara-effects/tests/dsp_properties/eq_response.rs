use kithara_effects::eq::{EqConfig, IsolatorEq};
use kithara_signal::ChannelLayout;
use kithara_test_fixtures::unit_fixtures::{
    eq_finite, eq_half, eq_oscillation, eq_silence, eq_sine_40, eq_sine_1000, eq_sine_10000,
    eq_sine_15000, eq_transition,
};

use super::{
    AudioSpec, EqBandConfig, GainDb, NonZeroU32, Pools, StereoEq, eq_with_bands,
    generate_log_spaced_bands, kithara, process_eq, test_pools,
};

fn spec(channels: u16) -> AudioSpec {
    AudioSpec::new(
        ChannelLayout::unspecified(channels),
        NonZeroU32::new(44_100).expect("positive rate"),
    )
}

fn equalizer(pools: &Pools, count: usize) -> StereoEq {
    eq_with_bands(
        pools,
        &generate_log_spaced_bands(count),
        spec(1).sample_rate,
    )
}

fn measure_sine_gain(eq: &mut StereoEq, samples: &[f32]) -> f32 {
    let frames = u16::try_from(samples.len()).expect("test sine fits u16");
    let input_rms =
        (samples.iter().map(|sample| sample * sample).sum::<f32>() / f32::from(frames)).sqrt();
    let output = process_eq(eq, spec(1), samples);
    let steady = &output[4096..];
    let frames = u16::try_from(steady.len()).expect("steady sine fits u16");
    let output_rms =
        (steady.iter().map(|sample| sample * sample).sum::<f32>() / f32::from(frames)).sqrt();
    output_rms / input_rms
}

#[kithara::test]
fn eq_flat_gain_preserves_magnitude(eq_sine_1000: Vec<f32>, eq_silence: Vec<f32>) {
    assert_eq!(eq_sine_1000.len(), 44_100);
    let mut eq = equalizer(&test_pools(), 10);
    let _ = process_eq(&mut eq, spec(1), &eq_silence[..4096]);
    let gain = measure_sine_gain(&mut eq, &eq_sine_1000);
    assert!((gain - 1.0).abs() < 0.05, "unity magnitude {gain}");
}

#[kithara::test]
fn eq_single_band_kill(eq_sine_1000: Vec<f32>, eq_silence: Vec<f32>) {
    let pools = test_pools();
    let bands = [EqBandConfig::builder().frequency(1000.0).build()];
    let mut eq = eq_with_bands(&pools, &bands, spec(1).sample_rate);
    eq.set_gain(0, GainDb::MIN);
    let _ = process_eq(&mut eq, spec(1), &eq_silence);
    let gain = measure_sine_gain(&mut eq, &eq_sine_1000);
    assert!(gain < 0.001, "single band gain {gain}");
}

#[kithara::test]
fn eq_3band_kill_low(eq_sine_40: Vec<f32>, eq_sine_10000: Vec<f32>, eq_silence: Vec<f32>) {
    let mut eq = equalizer(&test_pools(), 3);
    eq.set_gain(0, GainDb::MIN);
    let _ = process_eq(&mut eq, spec(1), &eq_silence);
    let bass = measure_sine_gain(&mut eq, &eq_sine_40);
    let treble = measure_sine_gain(&mut eq, &eq_sine_10000);
    assert!(bass < 0.05, "bass {bass}");
    assert!(treble > 0.8, "treble {treble}");
}

#[kithara::test]
fn eq_3band_kill_high(eq_sine_40: Vec<f32>, eq_sine_15000: Vec<f32>, eq_silence: Vec<f32>) {
    let mut eq = equalizer(&test_pools(), 3);
    eq.set_gain(2, GainDb::MIN);
    let _ = process_eq(&mut eq, spec(1), &eq_silence);
    let treble = measure_sine_gain(&mut eq, &eq_sine_15000);
    let bass = measure_sine_gain(&mut eq, &eq_sine_40);
    assert!(treble < 0.05, "treble {treble}");
    assert!(bass > 0.8, "bass {bass}");
}

#[kithara::test]
fn eq_3band_kill_all_produces_silence(
    eq_sine_40: Vec<f32>,
    eq_sine_1000: Vec<f32>,
    eq_sine_10000: Vec<f32>,
    eq_silence: Vec<f32>,
) {
    let mut eq = equalizer(&test_pools(), 3);
    for band in 0..3 {
        eq.set_gain(band, GainDb::MIN);
    }
    let _ = process_eq(&mut eq, spec(1), &eq_silence);
    for samples in [&eq_sine_40, &eq_sine_1000, &eq_sine_10000] {
        let gain = measure_sine_gain(&mut eq, samples);
        assert!(gain < 0.001, "all bands killed {gain}");
    }
}

#[kithara::test]
fn eq_low_shelf_boosts_bass(eq_sine_40: Vec<f32>, eq_silence: Vec<f32>) {
    let mut eq = equalizer(&test_pools(), 3);
    eq.set_gain(0, GainDb::MAX);
    let _ = process_eq(&mut eq, spec(1), &eq_silence);
    let gain = measure_sine_gain(&mut eq, &eq_sine_40);
    assert!(gain > 1.5, "bass boost {gain}");
}

#[kithara::test]
fn eq_high_shelf_boosts_treble(eq_sine_15000: Vec<f32>, eq_silence: Vec<f32>) {
    let mut eq = equalizer(&test_pools(), 3);
    eq.set_gain(2, GainDb::MAX);
    let _ = process_eq(&mut eq, spec(1), &eq_silence);
    let gain = measure_sine_gain(&mut eq, &eq_sine_15000);
    assert!(gain > 1.5, "treble boost {gain}");
}

#[kithara::test]
fn eq_smooth_no_discontinuity(eq_sine_1000: Vec<f32>, eq_transition: Vec<f32>) {
    let mut eq = equalizer(&test_pools(), 3);
    let _ = process_eq(&mut eq, spec(1), &eq_sine_1000[..4096]);
    eq.set_gain(0, GainDb::MAX);
    let output = process_eq(&mut eq, spec(1), &eq_transition);
    let max_diff = output
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(max_diff < 0.5, "sample step {max_diff}");
}

#[kithara::test]
fn eq_set_gain_clamps() {
    let mut eq = equalizer(&test_pools(), 3);
    for (request, target) in [
        (100.0, GainDb::MAX),
        (-100.0, GainDb::MIN),
        (3.0, GainDb::from(3.0)),
    ] {
        eq.set_gain(0, GainDb::from(request));
        assert_eq!(eq.band_count(), 3);
        assert_eq!(eq.target_gain(0), Some(target));
    }
}

#[kithara::test]
fn eq_set_gain_out_of_bounds_band_is_noop() {
    let mut eq = equalizer(&test_pools(), 3);
    eq.set_gain(99, GainDb::from(5.0));
    assert_eq!(eq.band_count(), 3);
    for band in 0..3 {
        assert_eq!(eq.target_gain(band), Some(GainDb::DEFAULT));
    }
}

#[kithara::test]
fn eq_output_never_nan_or_inf(eq_finite: Vec<f32>) {
    let mut eq = equalizer(&test_pools(), 10);
    for round in 0..100 {
        let gain = if round % 2 == 0 {
            GainDb::MAX
        } else {
            GainDb::MIN
        };
        for band in 0..10 {
            eq.set_gain(band, gain);
        }
        let output = process_eq(&mut eq, spec(2), &eq_finite);
        assert!(
            output.iter().all(|sample| sample.is_finite()),
            "round {round}"
        );
    }
}

#[kithara::test]
fn eq_nan_input_produces_safe_output(eq_silence: Vec<f32>, eq_half: Vec<f32>) {
    let mut eq = equalizer(&test_pools(), 3);
    eq.set_gain(0, GainDb::MAX);
    let _ = process_eq(&mut eq, spec(1), &eq_silence);
    let mut samples = eq_half;
    samples[10] = f32::NAN;
    samples[20] = f32::INFINITY;
    samples[30] = f32::NEG_INFINITY;
    let output = process_eq(&mut eq, spec(1), &samples);
    assert!(output.iter().all(|sample| sample.is_finite()));
}

#[kithara::test]
fn eq_extreme_gain_oscillation_stays_safe(eq_oscillation: Vec<f32>) {
    let mut eq = equalizer(&test_pools(), 3);
    for round in 0..200 {
        let gain = if round % 2 == 0 {
            GainDb::MAX
        } else {
            GainDb::MIN
        };
        let opposite = GainDb::from(-f32::from(gain));
        eq.set_gain(0, gain);
        eq.set_gain(1, opposite);
        eq.set_gain(2, gain);
        let output = process_eq(&mut eq, spec(2), &eq_oscillation);
        assert!(output.iter().all(|sample| sample.is_finite()));
    }
}

#[kithara::test]
#[case(2, 256, Some((2, 3.0)))]
#[case(1, 128, None)]
fn eq_process_supported_channel_layouts(
    #[case] channels: u16,
    #[case] sample_len: usize,
    #[case] gain: Option<(usize, f32)>,
    eq_half: Vec<f32>,
) {
    let mut eq = equalizer(&test_pools(), 5);
    if let Some((band, gain_db)) = gain {
        eq.set_gain(band, GainDb::from(gain_db));
    }
    let output = process_eq(&mut eq, spec(channels), &eq_half[..sample_len]);
    assert_eq!(output.len(), sample_len);
}

#[kithara::test]
fn eq_reset_clears_gains_and_history(eq_half: Vec<f32>) {
    let config = EqConfig::builder(test_pools()).build();
    let bands = generate_log_spaced_bands(3);
    for channel in 0..2 {
        let mut eq = IsolatorEq::new(&config, &bands, 44_100).expect("channel layout");
        eq.set_gain(0, GainDb::MAX);
        let input: Vec<_> = eq_half.iter().skip(channel).step_by(2).copied().collect();
        let mut output = vec![0.0; input.len()];
        for (output, input) in output.iter_mut().zip(&input) {
            *output = eq.process_frame([*input])[0];
        }
        eq.reset();
        for band in 0..3 {
            assert_eq!(eq.target_gain(band), Some(GainDb::DEFAULT));
        }
        for (output, input) in output.iter_mut().zip(&input) {
            *output = eq.process_frame([*input])[0];
        }
        assert_eq!(output, input);
    }
}
