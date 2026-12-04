use kithara_dsp::filter::FilterError;
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::*;
use crate::{
    GainDb,
    consts::TEST_RATE,
    eq::{EqConfig, generate_log_spaced_bands},
    test_pools::{pools, pools_with_budget},
};

#[kithara::test]
#[case(1)]
#[case(3)]
#[case(10)]
fn an_initial_flat_layout_is_an_exact_identity_from_frame_zero(#[case] count: usize) {
    let config = EqConfig::builder(pools()).build();
    let mut eq = StereoEq::with_layout(&config, TEST_RATE, layout(count));
    let input = [0.5, -0.5, 2.0, -2.0, 0.0, 0.125];
    let mut left = input;
    let mut right = input;
    eq.process(&mut left, &mut right);
    assert_eq!(left, input);
    assert_eq!(right, input);
    assert!(eq.crossover.has_settled());
}

#[kithara::test]
fn ten_band_stereo_retunes_match_the_representable_band_prefix() {
    let config = EqConfig::builder(pools()).build();
    let mut bands = generate_log_spaced_bands(10);
    for band in &mut bands {
        band.set_gain_db(GainDb::checked(-6.0).expect("non-flat gain"));
    }
    let initial = EqLayout::new(&config, &bands, TEST_RATE).expect("ten-band layout");
    let mut actual = StereoEq::with_layout(&config, TEST_RATE, Box::new(initial));
    actual.process(&mut [0.25; 257], &mut [-0.125; 257]);

    for rate in [8_000, 12_000, 48_000, 8_000] {
        let rate = std::num::NonZeroU32::new(rate).expect("positive stream rate");
        actual.update_sample_rate(rate);
        let active = bands
            .windows(2)
            .take_while(|pair| {
                f64::from((pair[0].frequency() * pair[1].frequency()).sqrt())
                    < f64::from(rate.get()) * 0.5
            })
            .count()
            + 1;
        assert_eq!(actual.band_count(), 10, "retune retains the full layout");
        assert_eq!(active == 10, rate.get() == 48_000);
        let prefix = EqLayout::new(&config, &bands[..active], rate).expect("active band prefix");
        let mut reference = StereoEq::with_layout(&config, rate, Box::new(prefix));

        for frames in [0, 1, 7, 255, 256, 257] {
            let mut left = vec![0.25; frames];
            let mut right = vec![-0.125; frames + 3];
            let mut expected_left = left.clone();
            let mut expected_right = right.clone();
            actual.process(&mut left, &mut right);
            reference.process(&mut expected_left, &mut expected_right);
            assert_eq!(&right[frames..], &[-0.125; 3], "unprocessed right tail");
            assert_eq!(
                left.iter()
                    .map(|sample| sample.to_bits())
                    .collect::<Vec<_>>(),
                expected_left
                    .iter()
                    .map(|sample| sample.to_bits())
                    .collect::<Vec<_>>(),
                "left rate{rate} frames{frames}"
            );
            assert_eq!(
                right
                    .iter()
                    .map(|sample| sample.to_bits())
                    .collect::<Vec<_>>(),
                expected_right
                    .iter()
                    .map(|sample| sample.to_bits())
                    .collect::<Vec<_>>(),
                "right rate{rate} frames{frames}"
            );
        }
    }
}

#[kithara::test]
#[case(3)]
#[case(10)]
fn summed_crossover_bands_preserve_magnitude_at_equal_nonzero_gains(#[case] count: usize) {
    const WARMUP_FRAMES: u32 = 4096;

    let gain = GainDb::checked(-6.0).expect("nonzero test gain");
    for rate in [44_100, 48_000] {
        let rate = std::num::NonZeroU32::new(rate).expect("test sample rate");
        for tone in [0, 50, 250, 1_000, 8_000, 16_000] {
            let mut bands = generate_log_spaced_bands(count);
            for band in &mut bands {
                band.set_gain_db(gain);
            }
            let config = EqConfig::builder(pools()).build();
            let layout = EqLayout::new(&config, &bands, rate).expect("response layout");
            let mut eq = StereoEq::with_layout(&config, rate, Box::new(layout));
            let input: Vec<_> = (0..WARMUP_FRAMES + rate.get() / 10)
                .map(|frame| {
                    if tone == 0 {
                        return 0.125;
                    }
                    (0.125
                        * (std::f64::consts::TAU * f64::from(tone) * f64::from(frame)
                            / f64::from(rate.get()))
                        .sin())
                    .to_f32()
                    .expect("bounded response tone")
                })
                .collect();
            let mut left = input.clone();
            let mut right: Vec<_> = input.iter().map(|sample| -*sample).collect();
            eq.process(&mut left, &mut right);
            let start = usize::try_from(WARMUP_FRAMES).expect("response warmup");
            let energy = |samples: &[f32]| {
                samples[start..]
                    .iter()
                    .map(|sample| f64::from(*sample).powi(2))
                    .sum::<f64>()
            };
            for output in [&left, &right] {
                let magnitude = (energy(output) / energy(&input)).sqrt();
                assert!(
                    (magnitude - f64::from(gain.linear())).abs() <= 1e-5,
                    "LR4/AP2 sum magnitude {magnitude}, bands={count}, rate={rate}, tone={tone}"
                );
            }
        }
    }
}

fn layout(bands: usize) -> Box<EqLayout> {
    Box::new(
        EqLayout::new(
            &EqConfig::builder(pools()).build(),
            &generate_log_spaced_bands(bands),
            TEST_RATE,
        )
        .expect("a layout fits the test pool budget"),
    )
}

#[kithara::test]
fn invalid_band_frequencies_are_rejected_without_panicking() {
    for frequencies in [
        vec![1_000.0, 0.0],
        vec![1_000.0, -1.0],
        vec![1_000.0, f32::NAN],
        vec![1_000.0, f32::INFINITY],
        vec![1_000.0, 1_000.0],
        vec![2_000.0, 1_000.0],
    ] {
        let bands: Vec<_> = frequencies
            .iter()
            .map(|frequency| EqBandConfig::builder().frequency(*frequency).build())
            .collect();
        let error = EqLayout::new(&EqConfig::builder(pools()).build(), &bands, TEST_RATE)
            .expect_err("invalid EQ design");
        assert!(
            matches!(error, EqError::Filter(FilterError::Parameters)),
            "frequencies: {frequencies:?}"
        );
    }
}

#[kithara::test]
fn a_layout_the_pool_cannot_afford_is_refused_where_it_is_built() {
    let config = EqConfig::builder(pools_with_budget(4)).build();
    let error = EqLayout::new(&config, &generate_log_spaced_bands(10), TEST_RATE)
        .expect_err("layout exceeds its pool budget");
    assert!(matches!(error, EqError::Pool(_)));
}

/// Crosses over to the waiting layout and lets the crossover settle.
fn cross_over(eq: &mut StereoEq) {
    let (mut left, mut right) = ([0.5; 64], [0.5; 64]);
    eq.process(&mut left, &mut right);
    while !eq.crossover.has_settled() {
        eq.process(&mut left, &mut right);
    }
}

fn bands(layout: Option<Box<EqLayout>>) -> Option<usize> {
    layout.map(|layout| layout.channels.band_count())
}

/// Every layout taken hands one back, the waiting one it displaces or the one the last
/// crossover retired, so the audio thread never frees a layout.
#[kithara::test]
fn a_layout_taken_hands_back_the_one_it_displaces() {
    let mut eq = StereoEq::new(&EqConfig::builder(pools()).build(), TEST_RATE);

    assert_eq!(bands(eq.take_layout(layout(3))), None);
    assert_eq!(bands(eq.take_layout(layout(4))), Some(3), "the waiting one");
    cross_over(&mut eq);
    assert_eq!(bands(eq.take_layout(layout(5))), None);
    cross_over(&mut eq);
    assert_eq!(bands(eq.take_layout(layout(6))), None);
    cross_over(&mut eq);
    assert_eq!(
        bands(eq.take_layout(layout(7))),
        Some(4),
        "the one the last crossover retired"
    );
}

#[kithara::test]
#[case(0)]
#[case(1)]
#[case(3)]
#[case(10)]
fn stereo_blocks_match_scalar_filters_through_gain_moves(#[case] count: usize) {
    for rate in [44_100, 48_000] {
        let rate = std::num::NonZeroU32::new(rate).expect("test rate");
        let config = EqConfig::builder(pools()).build();
        let bands = generate_log_spaced_bands(count);
        let mut actual = StereoEq::with_layout(
            &config,
            rate,
            Box::new(EqLayout::new(&config, &bands, rate).expect("stereo test layout")),
        );
        let mut scalar_left = IsolatorEq::new(&config, &bands, rate.get()).expect("left filter");
        let mut scalar_right = IsolatorEq::new(&config, &bands, rate.get()).expect("right filter");
        for (block, frames) in [0, 1, 7, 127, 1024, 4096].into_iter().enumerate() {
            for band in 0..count {
                let gain = match (block + band) % 3 {
                    0 => GainDb::MAX,
                    1 => GainDb::MIN,
                    _ => GainDb::DEFAULT,
                };
                actual.set_gain(band, gain);
                scalar_left.set_gain(band, gain);
                scalar_right.set_gain(band, gain);
            }
            let mut left: Vec<_> = (0..frames)
                .map(|frame| {
                    if block == 5 {
                        return 0.0;
                    }
                    f32::from(
                        u16::try_from((frame * 17 + block * 11) % 127).expect("bounded phase"),
                    ) / 127.0
                        - 0.5
                })
                .collect();
            for (slot, value) in left.iter_mut().zip([
                f32::NAN,
                f32::INFINITY,
                f32::NEG_INFINITY,
                f32::from_bits(1),
                -f32::from_bits(1),
                -0.0,
            ]) {
                *slot = value;
            }
            let mut right: Vec<_> = (0..frames + 3)
                .map(|frame| left.get(frame).map_or(0.375, |value| -value * 0.75))
                .collect();
            let mut expected_left = left.clone();
            let mut expected_right = right.clone();
            for (left, right) in expected_left.iter_mut().zip(&mut expected_right) {
                *left = scalar_left.process_frame([*left])[0];
                *right = scalar_right.process_frame([*right])[0];
            }
            actual.process(&mut left, &mut right);
            assert!(
                left.iter()
                    .zip(expected_left)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "left count{count} rate{rate} block{block}"
            );
            assert!(
                right
                    .iter()
                    .zip(expected_right)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "right count{count} rate{rate} block{block}"
            );
        }
    }
}

#[kithara::test]
#[case(GainDb::DEFAULT, GainDb::DEFAULT, GainDb::MAX)]
#[case(GainDb::DEFAULT, GainDb::MAX, GainDb::DEFAULT)]
#[case(GainDb::MIN, GainDb::MIN, GainDb::DEFAULT)]
#[case(GainDb::MIN, GainDb::DEFAULT, GainDb::MIN)]
fn held_gain_program_preserves_another_bands_manual_pcm_transition(
    #[case] held: GainDb,
    #[case] initial: GainDb,
    #[case] target: GainDb,
) {
    let config = EqConfig::builder(pools()).build();
    let mut bands = generate_log_spaced_bands(2);
    bands[0].set_gain_db(held);
    bands[1].set_gain_db(initial);
    let mut actual = StereoEq::with_layout(
        &config,
        TEST_RATE,
        Box::new(EqLayout::new(&config, &bands, TEST_RATE).expect("program layout")),
    );
    let mut reference = StereoEq::with_layout(
        &config,
        TEST_RATE,
        Box::new(EqLayout::new(&config, &bands, TEST_RATE).expect("manual layout")),
    );
    actual.set_gain(1, target);
    reference.set_gain(1, target);
    for frame in 0..1024 {
        if frame > 0 {
            actual
                .advance_gains(&[[f64::from(f32::from(held))]], 1)
                .expect("one explicit gain frame");
        }
        let input = if frame % 3 == 0 { 0.375 } else { -0.25 };
        let (mut left, mut right) = ([input], [-input * 0.5]);
        let (mut expected_left, mut expected_right) = (left, right);
        actual.process(&mut left, &mut right);
        reference.process(&mut expected_left, &mut expected_right);
        assert_eq!(
            left[0].to_bits(),
            expected_left[0].to_bits(),
            "left {frame}"
        );
        assert_eq!(
            right[0].to_bits(),
            expected_right[0].to_bits(),
            "right {frame}"
        );
        assert_eq!(actual.band_count(), 2);
        assert_eq!(
            [actual.target_gain(0), actual.target_gain(1)],
            [Some(held), Some(target)]
        );
    }
}

#[kithara::test]
fn explicit_gain_has_no_second_ramp_at_routing_boundaries() {
    let config = EqConfig::builder(pools()).build();
    let mut eq = StereoEq::with_layout(&config, TEST_RATE, layout(1));
    for gain in [GainDb::MAX, GainDb::DEFAULT, GainDb::MIN, GainDb::MAX] {
        eq.advance_gains(&[[f64::from(f32::from(gain))]], 1)
            .expect("one explicit gain frame");
        let (mut left, mut right) = ([0.375; 7], [-0.125; 7]);
        eq.process(&mut left, &mut right);
        let linear = gain.linear();
        let expected_left = if gain == GainDb::MIN {
            0.0
        } else {
            0.375 * linear
        };
        let expected_right = if gain == GainDb::MIN {
            0.0
        } else {
            -0.125 * linear
        };
        assert!(
            left.iter()
                .all(|value| value.to_bits() == expected_left.to_bits())
        );
        assert!(
            right
                .iter()
                .all(|value| value.to_bits() == expected_right.to_bits())
        );
    }
}

#[kithara::test]
#[case(GainDb::MAX)]
#[case(GainDb::MIN)]
fn an_explicit_value_takes_over_its_own_manual_routing_ramp(#[case] gain: GainDb) {
    let config = EqConfig::builder(pools()).build();
    let mut eq = StereoEq::with_layout(&config, TEST_RATE, layout(1));
    let expected_left = if gain == GainDb::MIN {
        0.0
    } else {
        0.375 * gain.linear()
    };
    let expected_right = if gain == GainDb::MIN {
        0.0
    } else {
        -0.125 * gain.linear()
    };
    eq.set_gain(0, gain);
    let (mut left, mut right) = ([0.375], [-0.125]);
    eq.process(&mut left, &mut right);
    assert_ne!(left[0].to_bits(), expected_left.to_bits());
    eq.advance_gains(&[[f64::from(f32::from(gain))]], 1)
        .expect("one explicit gain frame");
    let (mut left, mut right) = ([0.375; 7], [-0.125; 7]);
    eq.process(&mut left, &mut right);
    assert!(
        left.iter()
            .all(|value| value.to_bits() == expected_left.to_bits())
    );
    assert!(
        right
            .iter()
            .all(|value| value.to_bits() == expected_right.to_bits())
    );
}

#[kithara::test]
fn explicit_takeover_finishes_owned_routing_after_the_gain_has_settled() {
    let rate = std::num::NonZeroU32::new(2).expect("exact half-step rate");
    let config = EqConfig::builder(pools())
        .smoothing(kithara_dsp::param::SmootherConfig {
            smooth_seconds: 1.0,
            settle_ratio: 0.25,
        })
        .build();
    let mut eq = StereoEq::with_layout(
        &config,
        rate,
        Box::new(EqLayout::new(&config, &generate_log_spaced_bands(1), rate).expect("layout")),
    );
    let gain = GainDb::checked(0.1).expect("small gain step");
    let linear = gain.linear();
    eq.set_gain(0, gain);
    let (mut left, mut right) = ([0.375], [-0.125]);
    eq.process(&mut left, &mut right);
    assert_eq!(
        left[0].to_bits(),
        (0.375 * 0.5 + (0.375 * linear) * 0.5).to_bits(),
        "the gain is settled but its routing is half dry"
    );
    assert_ne!(left[0].to_bits(), (0.375 * linear).to_bits());
    eq.advance_gains(&[[f64::from(f32::from(gain))]], 1)
        .expect("one explicit gain frame");
    let (mut left, mut right) = ([0.375; 7], [-0.125; 7]);
    eq.process(&mut left, &mut right);
    assert!(
        left.iter()
            .all(|value| value.to_bits() == (0.375 * linear).to_bits())
    );
    assert!(
        right
            .iter()
            .all(|value| value.to_bits() == (-0.125 * linear).to_bits())
    );
}

struct ScalarTptSection {
    state: [f64; 2],
    gain: f64,
    response: kithara_dsp::filter::Response,
    quiet: usize,
    reset: bool,
}

impl ScalarTptSection {
    fn new(response: kithara_dsp::filter::Response, frequency: f64, rate: u32) -> Self {
        Self {
            state: [0.0; 2],
            gain: (std::f64::consts::PI * frequency / f64::from(rate)).tan(),
            response,
            quiet: 0,
            reset: true,
        }
    }

    fn run(&mut self, input: f32) -> f32 {
        const SILENT_PEAK: f32 = 1.0e-9;
        const SECTION_MEMORY: usize = 2;

        if self.reset && input.to_bits() == 0 {
            self.quiet = self.quiet.saturating_add(1).min(SECTION_MEMORY);
            return input;
        }
        let damping = 1.0 / std::f64::consts::FRAC_1_SQRT_2;
        let a1 = (1.0 + self.gain * (self.gain + damping)).recip();
        let a2 = self.gain * a1;
        let a3 = self.gain * a2;
        let [s1, s2] = self.state;
        let x = f64::from(input);
        let v3 = x - s2;
        let v1 = a1 * s1 + a2 * v3;
        let v2 = s2 + a2 * s1 + a3 * v3;
        self.state = [2.0 * v1 - s1, 2.0 * v2 - s2];
        let output = (match self.response {
            kithara_dsp::filter::Response::LowPass => v2,
            kithara_dsp::filter::Response::HighPass => x - damping * v1 - v2,
            kithara_dsp::filter::Response::AllPass => x - 2.0 * damping * v1,
        })
        .to_f32()
        .expect("bounded scalar TPT oracle sample");
        self.reset = false;
        if input.abs() <= SILENT_PEAK && output.abs() <= SILENT_PEAK {
            self.quiet = self.quiet.saturating_add(1).min(SECTION_MEMORY);
            if self.quiet == SECTION_MEMORY {
                self.state = [0.0; 2];
                self.reset = true;
            }
        } else {
            self.quiet = 0;
        }
        output
    }
}

struct ScalarTptEq {
    low: Vec<[ScalarTptSection; 2]>,
    high: Vec<[ScalarTptSection; 2]>,
    allpass: Vec<Vec<ScalarTptSection>>,
    gains: Vec<kithara_dsp::param::SmoothingFilter>,
    targets: Vec<f32>,
    coeff: kithara_dsp::param::SmoothingFilterCoeff,
    settle_ratio: f32,
}

impl ScalarTptEq {
    fn new(
        bands: &[EqBandConfig],
        rate: std::num::NonZeroU32,
        smoothing: kithara_dsp::param::SmootherConfig,
    ) -> Self {
        let nyquist = f64::from(rate.get()) * 0.5;
        let cutoffs: Vec<f64> = bands
            .windows(2)
            .map(|pair| f64::from((pair[0].frequency() * pair[1].frequency()).sqrt()))
            .filter(|frequency| *frequency < nyquist)
            .collect();
        let low = cutoffs
            .iter()
            .map(|&cutoff| {
                std::array::from_fn(|_| {
                    ScalarTptSection::new(
                        kithara_dsp::filter::Response::LowPass,
                        cutoff,
                        rate.get(),
                    )
                })
            })
            .collect();
        let high = cutoffs
            .iter()
            .map(|&cutoff| {
                std::array::from_fn(|_| {
                    ScalarTptSection::new(
                        kithara_dsp::filter::Response::HighPass,
                        cutoff,
                        rate.get(),
                    )
                })
            })
            .collect();
        let allpass = (0..cutoffs.len())
            .map(|band| {
                cutoffs
                    .iter()
                    .skip(band.saturating_add(1))
                    .map(|&cutoff| {
                        ScalarTptSection::new(
                            kithara_dsp::filter::Response::AllPass,
                            cutoff,
                            rate.get(),
                        )
                    })
                    .collect()
            })
            .collect();
        let targets: Vec<f32> = bands.iter().map(|band| band.gain_db().linear()).collect();
        let gains = targets
            .iter()
            .copied()
            .map(kithara_dsp::param::SmoothingFilter::new)
            .collect();
        let coeff = kithara_dsp::param::SmoothingFilterCoeff::new(
            rate,
            smoothing.smooth_seconds,
            smoothing.settle_ratio,
        );
        Self {
            low,
            high,
            allpass,
            gains,
            targets,
            coeff,
            settle_ratio: smoothing.settle_ratio,
        }
    }

    fn set_gain(&mut self, band: usize, gain: GainDb) {
        self.targets[band] = gain.linear();
    }

    fn process_sample(&mut self, sample: f32) -> f32 {
        for (filter, target) in self.gains.iter_mut().zip(&self.targets) {
            filter.process(*target, self.coeff);
            filter.try_settle(
                *target,
                kithara_dsp::param::DEFAULT_GAIN_SPAN,
                self.settle_ratio,
            );
        }
        let mut high = kithara_signal::sanitize_sample(sample);
        let mut bands = Vec::with_capacity(self.low.len().saturating_add(1));
        for (lowpass, highpass) in self.low.iter_mut().zip(&mut self.high) {
            let low = lowpass[0].run(high);
            bands.push(lowpass[1].run(low));
            let next = highpass[0].run(high);
            high = highpass[1].run(next);
        }
        for (band, allpass) in bands.iter_mut().zip(&mut self.allpass) {
            for section in allpass {
                *band = section.run(*band);
            }
        }
        bands.push(high);
        let acc = bands
            .iter()
            .zip(&self.gains)
            .fold(0.0_f32, |acc, (band, filter)| band.mul_add(filter.z1, acc));
        kithara_signal::sanitize_sample(acc)
    }
}

#[kithara::test]
#[case(3)]
#[case(10)]
fn isolator_and_stereo_eq_match_independent_scalar_tpt_oracle(#[case] count: usize) {
    for rate_hz in [44_100, 48_000] {
        let rate = std::num::NonZeroU32::new(rate_hz).expect("non-zero oracle sample rate");
        verify_scalar_tpt_oracle_at_rate(count, rate);
    }
}

fn verify_scalar_tpt_oracle_at_rate(count: usize, rate: std::num::NonZeroU32) {
    const INITIAL_DB: [f32; 3] = [-12.0, 6.0, -3.0];

    let config = EqConfig::builder(pools()).build();
    let mut bands = generate_log_spaced_bands(count);
    for (index, band) in bands.iter_mut().enumerate() {
        band.set_gain_db(GainDb::checked(INITIAL_DB[index % INITIAL_DB.len()]).expect("db"));
    }

    let mut stereo = StereoEq::with_layout(
        &config,
        rate,
        Box::new(EqLayout::new(&config, &bands, rate).expect("stereo oracle layout")),
    );
    let mut iso_mono = IsolatorEq::<1>::new(&config, &bands, rate.get()).expect("mono isolator");
    let mut iso_quad = IsolatorEq::<4>::new(&config, &bands, rate.get()).expect("quad isolator");

    let mut oracle_left = ScalarTptEq::new(&bands, rate, config.smoothing());
    let mut oracle_right = ScalarTptEq::new(&bands, rate, config.smoothing());
    let mut oracle_mono = ScalarTptEq::new(&bands, rate, config.smoothing());
    let mut oracle_quad = [
        ScalarTptEq::new(&bands, rate, config.smoothing()),
        ScalarTptEq::new(&bands, rate, config.smoothing()),
        ScalarTptEq::new(&bands, rate, config.smoothing()),
        ScalarTptEq::new(&bands, rate, config.smoothing()),
    ];

    for (block, frames) in [0, 1, 7, 127, 255, 256, 257, 1024].into_iter().enumerate() {
        // Band 0 stays at MAX (+6 dB) while bands 1..count move across MIN, DEFAULT, -6 dB,
        // so bypass/silence fast-paths stay disengaged while smoothing and band isolation run.
        for band in 0..count {
            let gain = if band == 0 {
                GainDb::MAX
            } else {
                match (block + band) % 4 {
                    0 => GainDb::MIN,
                    1 => GainDb::DEFAULT,
                    2 => GainDb::MAX,
                    _ => GainDb::checked(-6.0).expect("valid -6 dB gain"),
                }
            };
            stereo.set_gain(band, gain);
            iso_mono.set_gain(band, gain);
            iso_quad.set_gain(band, gain);
            oracle_left.set_gain(band, gain);
            oracle_right.set_gain(band, gain);
            oracle_mono.set_gain(band, gain);
            for ch in &mut oracle_quad {
                ch.set_gain(band, gain);
            }
        }

        let base_left = oracle_block_input(block, frames);
        let base_right: Vec<f32> = base_left.iter().map(|s| -0.75 * *s).collect();
        check_stereo_oracle_block(
            &mut stereo,
            &mut oracle_left,
            &mut oracle_right,
            &base_left,
            &base_right,
            block,
        );
        check_isolator_oracle_chunks(
            &mut iso_mono,
            &mut iso_quad,
            &mut oracle_mono,
            &mut oracle_quad,
            &base_left,
            rate,
        );
    }
}

fn oracle_block_input(block: usize, frames: usize) -> Vec<f32> {
    let mut input: Vec<f32> = (0..frames)
        .map(|frame| {
            if block == 7 {
                return 0.0;
            }
            let phase =
                f64::from(u16::try_from((frame * 19 + block * 13) % 251).expect("bounded phase"))
                    / 251.0;
            (0.35 * (std::f64::consts::TAU * phase).sin())
                .to_f32()
                .expect("bounded test input")
        })
        .collect();
    if block == 3 {
        for (slot, value) in input.iter_mut().zip([
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::from_bits(1),
            -f32::from_bits(1),
            -0.0,
        ]) {
            *slot = value;
        }
    }
    input
}

fn check_stereo_oracle_block(
    stereo: &mut StereoEq,
    oracle_left: &mut ScalarTptEq,
    oracle_right: &mut ScalarTptEq,
    base_left: &[f32],
    base_right: &[f32],
    block: usize,
) {
    const TAIL_SENTINEL: f32 = -0.3125;
    const TOLERANCE: f32 = 1.0e-5;

    let frames = base_left.len();
    let left_longer = block % 2 == 1;
    let mut left = base_left.to_vec();
    let mut right = base_right.to_vec();
    if left_longer {
        left.extend_from_slice(&[TAIL_SENTINEL; 3]);
    } else {
        right.extend_from_slice(&[TAIL_SENTINEL; 3]);
    }
    stereo.process(&mut left, &mut right);

    if left_longer {
        assert_eq!(
            &left[frames..],
            &[TAIL_SENTINEL; 3],
            "unprocessed left tail"
        );
    } else {
        assert_eq!(
            &right[frames..],
            &[TAIL_SENTINEL; 3],
            "unprocessed right tail"
        );
    }
    for (index, (&actual, &input)) in left[..frames].iter().zip(base_left).enumerate() {
        let expected = oracle_left.process_sample(input);
        assert!(
            actual.is_finite() && (actual - expected).abs() <= TOLERANCE,
            "stereo left block={block} frame={index}: {actual} vs {expected}"
        );
    }
    for (index, (&actual, &input)) in right[..frames].iter().zip(base_right).enumerate() {
        let expected = oracle_right.process_sample(input);
        assert!(
            actual.is_finite() && (actual - expected).abs() <= TOLERANCE,
            "stereo right block={block} frame={index}: {actual} vs {expected}"
        );
    }
}

fn check_isolator_oracle_chunks(
    iso_mono: &mut IsolatorEq<1>,
    iso_quad: &mut IsolatorEq<4>,
    oracle_mono: &mut ScalarTptEq,
    oracle_quad: &mut [ScalarTptEq; 4],
    base_left: &[f32],
    rate: std::num::NonZeroU32,
) {
    const TOLERANCE: f32 = 1.0e-5;

    for (chunk_idx, mono_in) in base_left.chunks(crate::consts::EQ_BLOCK_FRAMES).enumerate() {
        let chunk_start = chunk_idx * crate::consts::EQ_BLOCK_FRAMES;
        let mono_out = iso_mono.process_block([mono_in])[0].to_vec();

        let c0 = mono_in.to_vec();
        let c1: Vec<f32> = mono_in.iter().map(|s| -0.5 * *s).collect();
        let c2: Vec<f32> = mono_in.iter().map(|s| 0.25 * *s).collect();
        let c3: Vec<f32> = mono_in.iter().map(|s| -0.875 * *s).collect();
        let quad_out = iso_quad.process_block([&c0, &c1, &c2, &c3]);

        for offset in 0..mono_in.len() {
            let exp_mono = oracle_mono.process_sample(c0[offset]);
            assert!(
                mono_out[offset].is_finite() && (mono_out[offset] - exp_mono).abs() <= TOLERANCE,
                "mono isolator rate={rate} frame={}: {} vs {exp_mono}",
                chunk_start + offset,
                mono_out[offset]
            );
            let quad_in = [c0[offset], c1[offset], c2[offset], c3[offset]];
            for ch in 0..4 {
                let exp_ch = oracle_quad[ch].process_sample(quad_in[ch]);
                let act_ch = quad_out[ch][offset];
                assert!(
                    act_ch.is_finite() && (act_ch - exp_ch).abs() <= TOLERANCE,
                    "quad isolator ch={ch} rate={rate} frame={}: {act_ch} vs {exp_ch}",
                    chunk_start + offset
                );
            }
        }
    }
}

#[kithara::test]
#[case(3)]
#[case(10)]
fn isolator_preserves_band_order_and_fused_mul_add_accumulation(#[case] count: usize) {
    const FRAMES: usize = 512;
    const GAINS_DB: [f32; 3] = [-9.0, 4.5, -2.5];

    let config = EqConfig::builder(pools()).build();
    let mut bands = generate_log_spaced_bands(count);
    for (index, band) in bands.iter_mut().enumerate() {
        band.set_gain_db(GainDb::checked(GAINS_DB[index % GAINS_DB.len()]).expect("valid gain"));
    }

    let mut isolator = IsolatorEq::<1>::new(&config, &bands, TEST_RATE.get()).expect("isolator");
    let mut stereo = StereoEq::with_layout(
        &config,
        TEST_RATE,
        Box::new(EqLayout::new(&config, &bands, TEST_RATE).expect("stereo layout")),
    );

    let cutoffs: Vec<_> = bands
        .windows(2)
        .map(|pair| {
            kithara_dsp::filter::Hertz::from_hz(f64::from(
                (pair[0].frequency() * pair[1].frequency()).sqrt(),
            ))
            .expect("positive crossover cutoff")
        })
        .collect();
    let mut raw_crossover = kithara_dsp::filter::Crossover::new(
        std::num::NonZeroUsize::MIN,
        &cutoffs,
        kithara_dsp::filter::Hertz::from_hz(f64::from(TEST_RATE.get())).expect("positive rate"),
    )
    .expect("raw crossover");

    let input: Vec<f32> = (0..FRAMES)
        .map(|frame| {
            let t = frame.to_f64().expect("frame fits f64") / f64::from(TEST_RATE.get());
            (0.15
                * ((std::f64::consts::TAU * 100.0 * t).sin()
                    + (std::f64::consts::TAU * 1_000.0 * t).sin()
                    + (std::f64::consts::TAU * 8_000.0 * t).sin()))
            .to_f32()
            .expect("bounded multitone")
        })
        .collect();

    let mut sanitized_input = input.clone();
    kithara_dsp::sanitize(&mut sanitized_input);
    let mut band_planes = vec![0.0_f32; count * FRAMES];
    let split = raw_crossover.split(
        &[sanitized_input.as_slice()],
        &mut [band_planes.as_mut_slice()],
    );
    assert_eq!(split, FRAMES);

    let mut expected_fused = vec![0.0_f32; FRAMES];
    let mut wrong_order = vec![0.0_f32; FRAMES];
    let linear_gains: Vec<f32> = bands.iter().map(|band| band.gain_db().linear()).collect();
    for (band_slice, &gain) in band_planes
        .as_chunks::<FRAMES>()
        .0
        .iter()
        .zip(&linear_gains)
    {
        for (acc, &sample) in expected_fused.iter_mut().zip(band_slice) {
            *acc = sample.mul_add(gain, *acc);
        }
    }
    for (band_slice, &gain) in band_planes
        .as_chunks::<FRAMES>()
        .0
        .iter()
        .zip(linear_gains.iter().rev())
    {
        for (acc, &sample) in wrong_order.iter_mut().zip(band_slice) {
            *acc = sample.mul_add(gain, *acc);
        }
    }

    let mut stereo_left = input.clone();
    let mut stereo_right: Vec<f32> = input.iter().map(|s| -*s).collect();
    stereo.process(&mut stereo_left, &mut stereo_right);

    for (chunk_idx, chunk) in input.chunks(crate::consts::EQ_BLOCK_FRAMES).enumerate() {
        let start = chunk_idx * crate::consts::EQ_BLOCK_FRAMES;
        let [iso_out] = isolator.process_block([chunk]);
        for (offset, (&iso_sample, &stereo_sample)) in iso_out
            .iter()
            .zip(&stereo_left[start..start + chunk.len()])
            .enumerate()
        {
            let expected = expected_fused[start + offset];
            assert!(
                iso_sample.to_bits().abs_diff(expected.to_bits()) <= 1,
                "isolator fused ULP drift at frame {}: {iso_sample} vs {expected}",
                start + offset
            );
            assert!(
                stereo_sample.to_bits().abs_diff(expected.to_bits()) <= 1,
                "stereo fused ULP drift at frame {}: {stereo_sample} vs {expected}",
                start + offset
            );
        }
    }

    let order_divergence = expected_fused
        .iter()
        .zip(&wrong_order)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        order_divergence > 1.0e-2,
        "reversed band gains must diverge significantly: {order_divergence}"
    );
}

#[kithara::test]
fn invalid_tpt_crossover_designs_return_eq_error_filter() {
    let config = EqConfig::builder(pools()).build();

    // Valid finite strictly increasing band frequencies whose geometric mean overflows f32.
    let overflow_bands = [
        EqBandConfig::builder().frequency(1.0e25_f32).build(),
        EqBandConfig::builder().frequency(1.0e35_f32).build(),
    ];
    assert!(matches!(
        EqLayout::new(&config, &overflow_bands, TEST_RATE),
        Err(EqError::Filter(FilterError::Parameters))
    ));
    assert!(matches!(
        IsolatorEq::<1>::new(&config, &overflow_bands, TEST_RATE.get()),
        Err(EqError::Filter(FilterError::Parameters))
    ));

    // Zero-channel isolator is refused with EqError::Filter(FilterError::Shape).
    let three_bands = generate_log_spaced_bands(3);
    assert!(matches!(
        IsolatorEq::<0>::new(&config, &three_bands, TEST_RATE.get()),
        Err(EqError::Filter(FilterError::Shape))
    ));

    // Extreme low 1 Hz stream rate builds only the below-Nyquist single active band without
    // duplicating input across unavailable bands.
    let mut low_rate_bands = generate_log_spaced_bands(3);
    low_rate_bands[0].set_gain_db(GainDb::checked(-6.0).expect("band 0 gain"));
    low_rate_bands[1].set_gain_db(GainDb::MAX);
    low_rate_bands[2].set_gain_db(GainDb::MAX);
    let min_rate = std::num::NonZeroU32::MIN;
    let layout = EqLayout::new(&config, &low_rate_bands, min_rate).expect("1 Hz active prefix");
    let mut eq = StereoEq::with_layout(&config, min_rate, Box::new(layout));
    let (mut left, mut right) = ([0.5; 4], [-0.25; 4]);
    eq.process(&mut left, &mut right);
    let expected_gain = low_rate_bands[0].gain_db().linear();
    for (&l, &r) in left.iter().zip(&right) {
        assert!((l - 0.5 * expected_gain).abs() <= 1.0e-5, "left {l}");
        assert!((r + 0.25 * expected_gain).abs() <= 1.0e-5, "right {r}");
    }
}
