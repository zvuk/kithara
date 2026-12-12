use std::num::NonZeroUsize;

use biquad::Hertz;
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::Crossover;
use crate::filter::{FilterError, Response};

fn hz(value: f64) -> Hertz<f64> {
    Hertz::from_hz(value).expect("positive test hertz")
}

fn crossover(frequencies: &[f64], rate: f64) -> Crossover {
    Crossover::new(
        NonZeroUsize::MIN,
        &frequencies.iter().copied().map(hz).collect::<Vec<_>>(),
        hz(rate),
    )
    .expect("valid test crossover")
}

struct ScalarSection {
    state: [f64; 2],
    gain: f64,
    response: Response,
    quiet: usize,
    reset: bool,
}

impl ScalarSection {
    fn new(response: Response, frequency: f64, rate: f64) -> Self {
        Self {
            state: [0.0; 2],
            gain: super::gain(hz(frequency), hz(rate)).expect("valid reference cutoff"),
            response,
            quiet: 0,
            reset: true,
        }
    }

    fn count(&mut self, quiet: bool) {
        self.quiet = if quiet {
            self.quiet
                .saturating_add(1)
                .min(crate::consts::SECTION_MEMORY)
        } else {
            0
        };
        if self.quiet == crate::consts::SECTION_MEMORY {
            self.state = [0.0; 2];
            self.reset = true;
        }
    }

    fn run(&mut self, input: f32) -> f32 {
        if self.reset && input.to_bits() == 0 {
            self.count(true);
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
            Response::LowPass => v2,
            Response::HighPass => x - damping * v1 - v2,
            Response::AllPass => x - 2.0 * damping * v1,
        })
        .to_f32()
        .expect("bounded scalar oracle output");
        self.reset = false;
        self.count(
            input.abs() <= crate::consts::SILENT_PEAK && output.abs() <= crate::consts::SILENT_PEAK,
        );
        output
    }
}

/// Scalar TPT state and LR4/AP2 composition, independent of the block kernels.
struct Scalar {
    low: Vec<[ScalarSection; 2]>,
    high: Vec<[ScalarSection; 2]>,
    allpass: Vec<Vec<ScalarSection>>,
}

impl Scalar {
    fn new(frequencies: &[f64], rate: f64) -> Self {
        Self {
            low: frequencies
                .iter()
                .map(|&frequency| {
                    std::array::from_fn(|_| ScalarSection::new(Response::LowPass, frequency, rate))
                })
                .collect(),
            high: frequencies
                .iter()
                .map(|&frequency| {
                    std::array::from_fn(|_| ScalarSection::new(Response::HighPass, frequency, rate))
                })
                .collect(),
            allpass: (0..frequencies.len())
                .map(|band| {
                    frequencies
                        .iter()
                        .skip(band.checked_add(1).expect("next crossover index"))
                        .map(|&frequency| ScalarSection::new(Response::AllPass, frequency, rate))
                        .collect()
                })
                .collect(),
        }
    }

    fn sample(&mut self, input: f32) -> Vec<f32> {
        let mut high = input;
        let mut bands = Vec::new();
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
        bands
    }
}

fn sum(filter: &mut Crossover, output: &mut [f32], gains: &[Vec<f32>]) -> usize {
    let input = output.to_vec();
    let mut flat = vec![0.0; gains.len().saturating_mul(output.len())];
    let frames = filter.split(&[input.as_slice()], &mut [flat.as_mut_slice()]);
    let output = output.get_mut(..frames).expect("processed output prefix");
    output.fill(0.0);
    for (band, gain) in flat.chunks_exact(frames).zip(gains) {
        crate::vector::mul_add(
            band,
            gain.get(..frames).expect("processed gain prefix"),
            output,
        );
    }
    frames
}

fn input() -> Vec<f32> {
    [
        1.0,
        -0.5,
        0.25,
        -0.0,
        f32::MIN_POSITIVE,
        f32::from_bits(1),
        -f32::from_bits(1),
    ]
    .into_iter()
    .chain(std::iter::repeat_n(0.0, 8_192))
    .chain([0.75, -0.25, -0.0, f32::from_bits(1)])
    .collect()
}

#[kithara::test]
#[case(1)]
#[case(7)]
#[case(255)]
#[case(256)]
#[case(257)]
fn every_band_matches_the_scalar_state_across_splits_reset_and_retune(#[case] chunk: usize) {
    let input = input();
    for frequencies in [
        &[][..],
        &[250.0][..],
        &[250.0, 2_500.0][..],
        &[
            100.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 6_000.0, 9_000.0, 12_000.0,
        ][..],
    ] {
        let mut actual = crossover(frequencies, 48_000.0);
        let mut summed = crossover(frequencies, 48_000.0);
        for rate in [48_000.0, 44_100.0] {
            actual.update_sample_rate(hz(rate)).expect("valid retune");
            summed.update_sample_rate(hz(rate)).expect("valid retune");
            for reset in [false, true] {
                if reset {
                    actual.reset();
                    summed.reset();
                }
                let mut scalar = Scalar::new(frequencies, rate);
                for samples in input.chunks(chunk) {
                    let count = frequencies
                        .len()
                        .checked_add(1)
                        .expect("one more band than crossovers");
                    let mut bands = vec![f32::NAN; count.saturating_mul(samples.len())];
                    assert_eq!(
                        actual.split(&[samples], &mut [bands.as_mut_slice()]),
                        samples.len()
                    );
                    let gains: Vec<_> = (0..count)
                        .map(|band| {
                            [0.25, -0.5, 1.25]
                                .into_iter()
                                .cycle()
                                .skip(band)
                                .take(samples.len())
                                .collect::<Vec<_>>()
                        })
                        .collect();
                    let mut output = samples.to_vec();
                    assert_eq!(sum(&mut summed, &mut output, &gains), samples.len());
                    for (frame, &sample) in samples.iter().enumerate() {
                        let mut sum = 0.0;
                        for ((band, expected), gain) in bands
                            .chunks_exact(samples.len())
                            .zip(scalar.sample(sample))
                            .zip(&gains)
                        {
                            assert_eq!(
                                band.get(frame).expect("processed band frame").to_bits(),
                                expected.to_bits(),
                                "rate {rate} chunk {chunk} frame {frame}"
                            );
                            sum = expected.mul_add(*gain.get(frame).expect("gain frame"), sum);
                        }
                        assert_eq!(
                            output.get(frame).expect("summed frame").to_bits(),
                            sum.to_bits()
                        );
                    }
                }
            }
        }
    }
}

#[kithara::test]
fn short_planes_extra_planes_and_empty_calls_do_not_advance_unprocessed_state() {
    let two = NonZeroUsize::MIN.saturating_add(1);
    let frequencies = [hz(250.0), hz(2_500.0)];
    let mut actual = Crossover::new(two, &frequencies, hz(48_000.0)).expect("stereo actual");
    let mut reference = Crossover::new(two, &frequencies, hz(48_000.0)).expect("stereo reference");
    let marker = f32::from_bits(0x7fc0_1234);
    let input0 = [0.25, -0.5, 0.75, -1.0];
    let input1 = [-0.125, 0.5, -0.25, 0.75];
    let mut ch0 = vec![marker; 18];
    let mut ch1 = vec![marker; 7];
    let mut too_short = vec![marker; 2];
    let mut extra = vec![marker; 8];
    assert_eq!(
        actual.split(
            &[&input0[..]],
            &mut [ch0.as_mut_slice(), ch1.as_mut_slice()]
        ),
        0
    );
    assert_eq!(
        actual.split(&[&input0[..], &input1[..]], &mut [ch0.as_mut_slice()]),
        0
    );
    assert_eq!(
        actual.split(
            &[&[][..], &input1[..]],
            &mut [ch0.as_mut_slice(), ch1.as_mut_slice()]
        ),
        0
    );
    assert_eq!(
        actual.split(
            &[&input0[..], &input1[..]],
            &mut [ch0.as_mut_slice(), too_short.as_mut_slice()]
        ),
        0
    );
    assert!(
        ch0.iter()
            .chain(&ch1)
            .chain(&too_short)
            .all(|x| x.to_bits() == marker.to_bits())
    );
    assert_eq!(
        actual.split(
            &[&input0[..], &input1[..], &input0[..]],
            &mut [ch0.as_mut_slice(), ch1.as_mut_slice(), extra.as_mut_slice()]
        ),
        2
    );
    let mut expected0 = vec![0.0; 6];
    let mut expected1 = vec![0.0; 6];
    assert_eq!(
        reference.split(
            &[&input0[..2], &input1[..2]],
            &mut [expected0.as_mut_slice(), expected1.as_mut_slice()]
        ),
        2
    );
    for (plane, expected) in [(&ch0, &expected0), (&ch1, &expected1)] {
        let (prefix, tail) = plane.split_at_checked(6).expect("six written samples");
        assert_eq!(
            prefix.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
            expected.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
        );
        assert!(tail.iter().all(|x| x.to_bits() == marker.to_bits()));
    }
    assert!(extra.iter().all(|x| x.to_bits() == marker.to_bits()));
    too_short.clear();
    assert_eq!(
        actual.split(
            &[&input0[..], &input1[..]],
            &mut [ch0.as_mut_slice(), too_short.as_mut_slice()]
        ),
        0
    );
    let mut actual_tail = [vec![0.0; 12], vec![0.0; 12]];
    let mut expected_tail = actual_tail.clone();
    let mut actual_slices = actual_tail.each_mut().map(Vec::as_mut_slice);
    let mut expected_slices = expected_tail.each_mut().map(Vec::as_mut_slice);
    actual.split(&[&input0[..], &input1[..]], &mut actual_slices);
    reference.split(&[&input0[..], &input1[..]], &mut expected_slices);
    assert_eq!(actual_tail, expected_tail);
}

#[kithara::test]
fn strict_design_rejects_invalid_rate_frequency_order_and_nyquist() {
    let zero = Hertz::from_dt(f64::INFINITY).expect("public Hz constructor can underflow");
    for rate in [zero, hz(f64::INFINITY)] {
        for frequencies in [vec![], vec![hz(250.0)]] {
            assert!(matches!(
                Crossover::new(NonZeroUsize::MIN, &frequencies, rate),
                Err(FilterError::Parameters)
            ));
        }
    }
    for frequencies in [
        vec![zero],
        vec![hz(f64::INFINITY)],
        vec![hz(250.0), hz(250.0)],
        vec![hz(2_500.0), hz(250.0)],
        vec![hz(24_000.0)],
        vec![hz(24_001.0)],
    ] {
        assert!(matches!(
            Crossover::new(NonZeroUsize::MIN, &frequencies, hz(48_000.0)),
            Err(FilterError::Parameters)
        ));
    }
    for value in [0.0, -1.0, f64::NEG_INFINITY, f64::NAN] {
        assert!(Hertz::<f64>::from_hz(value).is_err());
    }
    let mut empty =
        Crossover::new(NonZeroUsize::MIN, &[], hz(48_000.0)).expect("empty valid design");
    let input = [0.25, -0.0, f32::from_bits(1)];
    let mut bands = vec![f32::NAN; input.len()];
    assert_eq!(
        empty.split(&[&input[..]], &mut [bands.as_mut_slice()]),
        input.len()
    );
    assert_eq!(
        bands.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
        input.map(f32::to_bits)
    );
}

#[kithara::test]
fn butterworth_lp_dc_gain_is_unity() {
    let mut filter = crossover(&[250.0], 44_100.0);
    let input = vec![1.0; 4096];
    let mut bands = vec![0.0; input.len().saturating_mul(2)];
    assert_eq!(
        filter.split(&[&input[..]], &mut [bands.as_mut_slice()]),
        input.len()
    );
    let low = bands.chunks_exact(input.len()).next().expect("low band");
    let dc_gain = *low.last().expect("nonempty DC response");
    assert!((dc_gain - 1.0).abs() < 0.001);
}

#[kithara::test]
fn coefficient_factory_errors_and_nonfinite_results_are_not_identity() {
    assert!(matches!(
        super::gain(hz(24_000.0), hz(48_000.0)),
        Err(FilterError::Parameters)
    ));
    assert!(matches!(
        super::gain(hz(f64::INFINITY), hz(48_000.0)),
        Err(FilterError::Parameters)
    ));
}

#[kithara::test]
fn a_refused_retune_preserves_every_sections_history() {
    let mut actual = crossover(&[250.0, 2_500.0], 48_000.0);
    let mut reference = crossover(&[250.0, 2_500.0], 48_000.0);
    let mut warm = vec![0.0; 257 * 3];
    let input = input();
    let prefix = input.get(..257).expect("warmup prefix");
    actual.split(&[prefix], &mut [warm.as_mut_slice()]);
    reference.split(&[prefix], &mut [warm.as_mut_slice()]);
    assert!(matches!(
        actual.update_sample_rate(hz(1_000.0)),
        Err(FilterError::Parameters)
    ));
    let tail = [0.25; 257];
    let mut output = vec![0.0; tail.len().saturating_mul(3)];
    let mut expected = output.clone();
    actual.split(&[&tail[..]], &mut [output.as_mut_slice()]);
    reference.split(&[&tail[..]], &mut [expected.as_mut_slice()]);
    for (actual, expected) in output.iter().zip(&expected) {
        assert_eq!(actual.to_bits(), expected.to_bits());
    }
}

#[kithara::test]
fn stereo_quiet_retirement_keeps_each_mono_history() {
    let two = NonZeroUsize::MIN.saturating_add(1);
    let frequencies = [hz(250.0), hz(2_500.0)];
    let mut stereo = Crossover::new(two, &frequencies, hz(48_000.0)).expect("stereo design");
    let mut mono = std::array::from_fn::<_, 2, _>(|_| crossover(&[250.0, 2_500.0], 48_000.0));
    for rate in [48_000.0, 44_100.0] {
        stereo.update_sample_rate(hz(rate)).expect("stereo retune");
        for mono in &mut mono {
            mono.update_sample_rate(hz(rate)).expect("mono retune");
        }
        for frames in [1, 7, 255, 256, 257, 8192] {
            let left: Vec<_> = input().into_iter().cycle().take(frames).collect();
            let right: Vec<_> = [0.0, -0.0, 1e-10, f32::from_bits(1)]
                .into_iter()
                .cycle()
                .take(frames)
                .collect();
            let band_len = frames.saturating_mul(3);
            let mut actual = [vec![0.0; band_len], vec![0.0; band_len]];
            let mut actual_slices = actual.each_mut().map(Vec::as_mut_slice);
            stereo.split(&[left.as_slice(), right.as_slice()], &mut actual_slices);
            for (channel, (mono, input)) in mono.iter_mut().zip([left, right]).enumerate() {
                let mut expected = vec![0.0; band_len];
                mono.split(&[input.as_slice()], &mut [expected.as_mut_slice()]);
                for (actual, expected) in actual
                    .get(channel)
                    .expect("stereo channel")
                    .iter()
                    .zip(&expected)
                {
                    assert_eq!(
                        actual.to_bits(),
                        expected.to_bits(),
                        "channel{channel} frames{frames} rate{rate}"
                    );
                }
            }
        }
    }
}

#[kithara::test]
fn routed_crossover_forms_match_entry_output() {
    let two = NonZeroUsize::MIN.saturating_add(1);
    let frequencies = [hz(250.0), hz(2_500.0)];
    let rate = hz(48_000.0);
    let left = [0.25_f32, -0.5, 0.75, -1.0, 0.125];
    let right = [-0.125_f32, 0.5, -0.25, 0.0, 0.375];
    let mut reference = Crossover::new(two, &frequencies, rate).expect("reference design");
    let left_len = left.len().saturating_mul(3);
    let right_len = right.len().saturating_mul(3);
    let mut expected = [vec![0.0; left_len], vec![0.0; right_len]];
    {
        let mut slices = expected.each_mut().map(Vec::as_mut_slice);
        assert_eq!(
            reference.split(&[&left[..], &right[..]], &mut slices),
            left.len()
        );
    }
    let forms: Vec<_> = crate::backend::route::table::crossover::routes().collect();
    assert_eq!(forms.len(), 3);
    for (name, kernel) in forms {
        let mut candidate = Crossover::new(two, &frequencies, rate).expect("route design");
        let mut actual = [vec![0.0; left_len], vec![0.0; right_len]];
        let written = {
            let mut slices = actual.each_mut().map(Vec::as_mut_slice);
            kernel(&mut candidate, &[&left[..], &right[..]], &mut slices)
        };
        assert_eq!(written, left.len(), "route {name}");
        for (actual, expected) in actual.iter().flatten().zip(expected.iter().flatten()) {
            assert_eq!(actual.to_bits(), expected.to_bits(), "route {name}");
        }
    }
}
