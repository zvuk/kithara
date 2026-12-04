use std::num::NonZeroUsize;

use fearless_simd::{Level, dispatch};
use kithara_test_fixtures::portable::{harmonics, sawtooth};
use kithara_test_utils::kithara;

#[cfg(any(target_os = "macos", target_os = "ios"))]
use super::super::accelerate;
use super::core::{self, Cascade};
use crate::{
    backend::route::table,
    filter::{Coefficients, FilterError, Hertz, Type},
};

const TWO: NonZeroUsize = NonZeroUsize::MIN.saturating_add(1);

// Distinct stable sections make broadcasting a lane's coefficients observable.
const SECTIONS: [[f32; 5]; 2] = [
    [0.5, 0.25, 0.125, -0.25, 0.125],
    [0.25, -0.125, 0.0625, -0.5, 0.125],
];

macro_rules! check_planes {
    ($backend:ty, $process:expr) => {{
        let input = harmonics();
        for channels in [1, 2, 3, 8] {
            let count = NonZeroUsize::new(channels).expect("nonzero channels");
            let mut together = <$backend>::new(count, TWO).expect("cascade builds");
            let mut twin = <$backend>::new(count, TWO).expect("cascade builds");
            let mut actual: Vec<Vec<f32>> = input
                .get(..channels)
                .expect("fixture contains every channel")
                .iter()
                .map(|plane| plane.to_vec())
                .collect();
            let mut expected = actual.clone();
            for (channel, plane) in expected.iter_mut().enumerate() {
                let mut single = <$backend>::new(NonZeroUsize::MIN, TWO).expect("one plane");
                for (section, coefficients) in SECTIONS.iter().copied().enumerate() {
                    let mut coefficients = coefficients;
                    coefficients[0] += f32::from(u8::try_from(channel).expect("small lane")) / 32.0;
                    together
                        .set_section(section, channel..channel.saturating_add(1), coefficients)
                        .expect("lane exists");
                    single
                        .set_section(section, 0..1, coefficients)
                        .expect("section exists");
                }
                let frames = plane.len();
                $process(&mut single, std::slice::from_mut(plane), 0..frames);
            }
            let frames = actual.first().expect("nonzero channels").len();
            $process(&mut together, &mut actual, 0..frames / 2);
            for channel in 0..channels {
                for (section, coefficients) in SECTIONS.iter().copied().enumerate() {
                    let mut coefficients = coefficients;
                    coefficients[0] += f32::from(u8::try_from(channel).expect("small lane")) / 32.0;
                    twin.set_section(section, channel..channel.saturating_add(1), coefficients)
                        .expect("lane exists");
                }
            }
            twin.copy_state_from(&together).expect("same shape");
            $process(&mut twin, &mut actual, frames / 2..frames);
            for (sample, (actual, expected)) in actual
                .iter()
                .flatten()
                .zip(expected.iter().flatten())
                .enumerate()
            {
                assert_eq!(
                    actual.to_bits(),
                    expected.to_bits(),
                    "{}: {channels} planes, sample {sample}",
                    stringify!($backend)
                );
            }
            assert_eq!(
                together.set_section(0, channels..channels.saturating_add(1), SECTIONS[0]),
                Err(FilterError::Shape)
            );
            assert_eq!(
                together.set_section(2, 0..1, SECTIONS[0]),
                Err(FilterError::Shape)
            );
            assert_eq!(
                together.set_section(0, 0..0, SECTIONS[0]),
                Err(FilterError::Shape)
            );
        }
    }};
}

#[kithara::test]
fn cascade_planes_equal_individual_filters_bit_for_bit() {
    check_planes!(Cascade, |filter: &mut Cascade,
                            planes: &mut [Vec<f32>],
                            range| {
        filter.process(planes, range).expect("matching planes");
    });
    check_planes!(Cascade, |filter: &mut Cascade,
                            planes: &mut [Vec<f32>],
                            range| {
        dispatch!(Level::fallback(), simd => core::cascade_kernel(simd, &filter.coefficients, &mut filter.state, filter.sections, planes, range));
    });
}

#[kithara::test(platform = apple)]
fn accelerate_cascade_planes_equal_individual_filters_bit_for_bit() {
    check_planes!(
        accelerate::Cascade,
        |filter: &mut accelerate::Cascade, planes: &mut [Vec<f32>], range| {
            filter.process(planes, range).expect("matching planes");
        }
    );
}

#[kithara::test]
fn windows_with_distinct_sections_match_the_causal_stream() {
    for channels in [1, 3, 4, 8, 9] {
        for sections in 1..=4 {
            let count = NonZeroUsize::new(channels).expect("nonzero channels");
            let sections = NonZeroUsize::new(sections).expect("nonzero sections");
            let mut filter = crate::filter::Biquad::new(count, sections).expect("window lanes");
            let mut portable = Cascade::new(count, sections).expect("portable lanes");
            let coefficients = |plane, section| {
                if channels == 8 && plane < 4 && section >= 2 {
                    crate::consts::BIQUAD_IDENTITY
                } else {
                    *SECTIONS.get(section % 2).expect("two reference sections")
                }
            };
            for section in 0..sections.get() {
                for plane in 0..channels {
                    let values = coefficients(plane, section);
                    let [b0, b1, b2, a1, a2] = values.map(f64::from);
                    filter
                        .retune_plane(plane, section, Coefficients { b0, b1, b2, a1, a2 })
                        .expect("valid section");
                    portable
                        .set_section(section, plane..plane.saturating_add(1), values)
                        .expect("portable section");
                }
            }
            let mut expected: Vec<Vec<_>> = harmonics()
                .into_iter()
                .chain(std::iter::once(sawtooth()))
                .take(channels)
                .map(<[f32]>::to_vec)
                .collect();
            let frames = expected.first().expect("nonempty fixture").len();
            let mut actual: Vec<_> = (0..frames)
                .flat_map(|frame| {
                    expected
                        .iter()
                        .map(move |plane| *plane.get(frame).expect("fixture frame"))
                })
                .collect();
            let mut shared = actual.clone();
            let mut fallback = actual.clone();
            filter
                .process(&mut expected, 0..frames)
                .expect("causal stream");
            filter
                .process_window(&mut actual, 0..frames)
                .expect("independent window");
            portable
                .process_window(&mut shared)
                .expect("portable window");
            dispatch!(Level::fallback(), simd => super::super::window::window_kernel(simd, &mut fallback, channels, sections.get(), coefficients));
            let expected: Vec<_> = (0..frames)
                .flat_map(|frame| {
                    expected
                        .iter()
                        .map(move |plane| *plane.get(frame).expect("fixture frame"))
                })
                .collect();
            for actual in [&actual, &shared, &fallback] {
                assert!(
                    actual
                        .iter()
                        .zip(&expected)
                        .all(|(a, b)| (a - b).abs() <= 0.000_05)
                );
            }
        }
    }
}

fn oracle_stream(sections: &[[f32; 5]], input: &[&[f32]; 2]) -> [Vec<f64>; 2] {
    input.map(|plane| {
        let mut state = vec![[0.0_f64; 4]; sections.len()];
        plane
            .iter()
            .map(|sample| {
                sections.iter().zip(state.iter_mut()).fold(
                    f64::from(*sample),
                    |x, (section, delay)| {
                        let [b0, b1, b2, a1, a2] = section.map(f64::from);
                        let [x1, x2, y1, y2] = *delay;
                        let y = b0.mul_add(
                            x,
                            b1.mul_add(x1, b2.mul_add(x2, (-a1).mul_add(y1, -a2 * y2))),
                        );
                        *delay = [x, x1, y, y1];
                        y
                    },
                )
            })
            .collect()
    })
}

#[kithara::test]
fn every_routed_cascade_and_window_form_keeps_parity() {
    type StreamOutput = ([Vec<f32>; 2], [Vec<f32>; 2]);
    const TAIL_FRAMES: usize = 64;
    let input = harmonics();
    let template: [Vec<f32>; 2] = [
        input.first().expect("ch0").to_vec(),
        input.get(1).expect("ch1").to_vec(),
    ];
    let frames = template.first().expect("ch0").len();
    let split = frames.wrapping_div(2);
    let tail_zero = [vec![0.0_f32; TAIL_FRAMES], vec![0.0_f32; TAIL_FRAMES]];

    let mut ref_cascade = Cascade::new(TWO, TWO).expect("ref cascade");
    for (section, coeffs) in SECTIONS.iter().copied().enumerate() {
        ref_cascade
            .set_section(section, 0..2, coeffs)
            .expect("section");
    }
    let mut expected = template.clone();
    let mut expected_tail = tail_zero.clone();
    {
        let [ch0, ch1] = &mut expected;
        let mut expected_planes = [ch0.as_mut_slice(), ch1.as_mut_slice()];
        dispatch!(Level::fallback(), simd => core::cascade_kernel(simd, &ref_cascade.coefficients, &mut ref_cascade.state, ref_cascade.sections, &mut expected_planes, 0..split));
        dispatch!(Level::fallback(), simd => core::cascade_kernel(simd, &ref_cascade.coefficients, &mut ref_cascade.state, ref_cascade.sections, &mut expected_planes, split..frames));
        let [t0, t1] = &mut expected_tail;
        let mut expected_tail_planes = [t0.as_mut_slice(), t1.as_mut_slice()];
        dispatch!(Level::fallback(), simd => core::cascade_kernel(simd, &ref_cascade.coefficients, &mut ref_cascade.state, ref_cascade.sections, &mut expected_tail_planes, 0..TAIL_FRAMES));
    }

    for (name, run) in table::cascade_process::routes() {
        let mut live = Cascade::new(TWO, TWO).expect("live cascade");
        for (section, coeffs) in SECTIONS.iter().copied().enumerate() {
            live.set_section(section, 0..2, coeffs).expect("section");
        }
        let mut actual = template.clone();
        let mut actual_tail = tail_zero.clone();
        {
            let [ch0, ch1] = &mut actual;
            let mut planes = [ch0.as_mut_slice(), ch1.as_mut_slice()];
            run(
                &live.coefficients,
                &mut live.state,
                live.sections,
                &mut planes,
                0..split,
            );
            run(
                &live.coefficients,
                &mut live.state,
                live.sections,
                &mut planes,
                split..frames,
            );
            let [t0, t1] = &mut actual_tail;
            let mut tail_planes = [t0.as_mut_slice(), t1.as_mut_slice()];
            run(
                &live.coefficients,
                &mut live.state,
                live.sections,
                &mut tail_planes,
                0..TAIL_FRAMES,
            );
        }
        for (got, want) in actual.iter().flatten().zip(expected.iter().flatten()) {
            assert_eq!(got.to_bits(), want.to_bits(), "cascade_process {name}");
        }
        for (got, want) in actual_tail
            .iter()
            .flatten()
            .zip(expected_tail.iter().flatten())
        {
            assert_eq!(got.to_bits(), want.to_bits(), "cascade_process tail {name}");
        }
        for (got, want) in live
            .state
            .iter()
            .flatten()
            .zip(ref_cascade.state.iter().flatten())
        {
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "cascade_process carried state {name}"
            );
        }
    }

    let coeff = Coefficients::from_params(
        Type::LowPass,
        Hertz::from_hz(48_000.0).expect("rate"),
        Hertz::from_hz(1_200.0).expect("cutoff"),
        std::f64::consts::FRAC_1_SQRT_2,
    )
    .expect("valid coeff");
    let section_values = crate::filter::in_f32(coeff).expect("f32 coeffs");
    let cascade_sections = [section_values, section_values];
    let [tmpl0, tmpl1] = &template;
    let quiet: [Vec<f32>; 2] = [
        tmpl0.iter().map(|sample| sample * 1.0e-10_f32).collect(),
        tmpl1.iter().map(|sample| sample * 1.0e-10_f32).collect(),
    ];
    let expected_route = if cfg!(any(target_os = "macos", target_os = "ios")) {
        "platform"
    } else {
        "simd"
    };
    let mut runner = table::biquad_cascade::Runner::new(TWO, TWO, coeff).expect("cascade runner");
    for (label, stream) in [("loud", &template), ("quiet", &quiet)] {
        let [s0, s1] = stream;
        let full0: Vec<f32> = s0
            .iter()
            .copied()
            .chain(std::iter::repeat_n(0.0_f32, TAIL_FRAMES))
            .collect();
        let full1: Vec<f32> = s1
            .iter()
            .copied()
            .chain(std::iter::repeat_n(0.0_f32, TAIL_FRAMES))
            .collect();
        let [oracle0, oracle1] = oracle_stream(&cascade_sections, &[&full0, &full1]);
        let (oracle_sig0, oracle_tail0) = oracle0.split_at(frames);
        let (oracle_sig1, oracle_tail1) = oracle1.split_at(frames);
        let signal_peak = oracle_sig0
            .iter()
            .chain(oracle_sig1)
            .fold(0.0_f64, |peak, value| peak.max(value.abs()));
        let tail_peak = oracle_tail0
            .iter()
            .chain(oracle_tail1)
            .fold(0.0_f64, |peak, value| peak.max(value.abs()));
        assert!(
            signal_peak > 0.0 && tail_peak > 0.0,
            "biquad_cascade {label} oracle peaks must stay positive"
        );

        let mut selected_out: Option<StreamOutput> = None;
        let mut entry_out: Option<StreamOutput> = None;
        for (name, run) in table::biquad_cascade::routes() {
            runner.reset();
            let mut actual = stream.clone();
            let mut actual_tail = tail_zero.clone();
            {
                let [ch0, ch1] = &mut actual;
                let mut planes = [ch0.as_mut_slice(), ch1.as_mut_slice()];
                run(&mut runner, &mut planes, 0..split).expect("routed biquad cascade first half");
                run(&mut runner, &mut planes, split..frames)
                    .expect("routed biquad cascade second half");
                let [t0, t1] = &mut actual_tail;
                let mut tail_planes = [t0.as_mut_slice(), t1.as_mut_slice()];
                run(&mut runner, &mut tail_planes, 0..TAIL_FRAMES)
                    .expect("routed biquad cascade tail");
            }
            for (got, want) in actual
                .iter()
                .flatten()
                .zip(oracle_sig0.iter().chain(oracle_sig1))
            {
                assert!(
                    (f64::from(*got) - want).abs() <= 1.0e-5 * signal_peak,
                    "biquad_cascade {label} {name}"
                );
            }
            for (got, want) in actual_tail
                .iter()
                .flatten()
                .zip(oracle_tail0.iter().chain(oracle_tail1))
            {
                assert!(
                    (f64::from(*got) - want).abs() <= 1.0e-5 * tail_peak,
                    "biquad_cascade tail {label} {name}"
                );
            }
            if name == expected_route {
                selected_out = Some((actual.clone(), actual_tail.clone()));
            }
            if name == "entry" {
                entry_out = Some((actual, actual_tail));
            }
        }
        let (sel_sig, sel_tail) = selected_out.expect("selected biquad_cascade route");
        let (ent_sig, ent_tail) = entry_out.expect("entry biquad_cascade route");
        for (got, want) in ent_sig.iter().flatten().zip(sel_sig.iter().flatten()) {
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "biquad_cascade entry {label}"
            );
        }
        for (got, want) in ent_tail.iter().flatten().zip(sel_tail.iter().flatten()) {
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "biquad_cascade entry tail {label}"
            );
        }
    }

    fn fixed_window(_plane: usize, section: usize) -> [f32; 5] {
        *SECTIONS.get(section % 2).expect("two reference sections")
    }
    let mut win_template = expected_interleaved(&template);
    let mut win_expected = win_template.clone();
    dispatch!(Level::fallback(), simd => super::super::window::window_kernel(simd, &mut win_expected, 2, 2, fixed_window));
    for (name, run) in table::biquad_window::routes() {
        win_template.copy_from_slice(&expected_interleaved(&template));
        run(&mut win_template, 2, 2, fixed_window);
        for (got, want) in win_template.iter().zip(&win_expected) {
            assert_eq!(got.to_bits(), want.to_bits(), "biquad_window {name}");
        }
    }
}

fn expected_interleaved([ch0, ch1]: &[Vec<f32>; 2]) -> Vec<f32> {
    ch0.iter()
        .zip(ch1)
        .flat_map(|(left, right)| [*left, *right])
        .collect()
}
