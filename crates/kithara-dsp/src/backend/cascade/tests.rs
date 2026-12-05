use std::{num::NonZeroUsize, ops::Range};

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
        let mut output: Vec<_> = plane.iter().copied().map(f64::from).collect();
        for c in sections {
            let [b0, b1, b2, a1, a2] = c.map(f64::from);
            let mut filter = biquad::DirectForm1::new(Coefficients { b0, b1, b2, a1, a2 });
            for x in &mut output {
                *x = biquad::Biquad::run(&mut filter, *x);
            }
        }
        output
    })
}

type Planes = [Vec<f32>; 2];

fn sample_bits<T: AsRef<[f32]>>(planes: &[T]) -> Vec<u32> {
    planes
        .iter()
        .flat_map(AsRef::as_ref)
        .map(|x| x.to_bits())
        .collect()
}

fn split_stream(
    mut data: Planes,
    frames: usize,
    mut run: impl FnMut(&mut [&mut [f32]], Range<usize>) -> Result<(), FilterError>,
) -> Planes {
    for range in [0..frames / 2, frames / 2..frames, frames..data[0].len()] {
        run(&mut data.each_mut().map(Vec::as_mut_slice), range).expect("stream shape");
    }
    data
}

#[kithara::test]
fn every_routed_cascade_and_window_form_keeps_parity() {
    let input = harmonics();
    let template = [input[0], input[1]].map(<[f32]>::to_vec);
    let frames = template[0].len();
    let stream: Planes = template
        .each_ref()
        .map(|p| p.iter().copied().chain([0.0; 64]).collect());
    let mut reference = Cascade::new(TWO, TWO).expect("reference");
    for (section, values) in SECTIONS.into_iter().enumerate() {
        reference
            .set_section(section, 0..2, values)
            .expect("section");
    }
    let expected = split_stream(stream.clone(), frames, |planes, range| {
        dispatch!(Level::fallback(), simd => core::cascade_kernel(simd, &reference.coefficients, &mut reference.state, reference.sections, planes, range));
        Ok(())
    });
    for (name, run) in table::cascade_process::routes() {
        let mut live = Cascade::new(TWO, TWO).expect("cascade");
        for (section, values) in SECTIONS.into_iter().enumerate() {
            live.set_section(section, 0..2, values).expect("section");
        }
        let actual = split_stream(stream.clone(), frames, |planes, range| {
            run(
                &live.coefficients,
                &mut live.state,
                live.sections,
                planes,
                range,
            );
            Ok(())
        });
        assert_eq!(
            sample_bits(&actual),
            sample_bits(&expected),
            "output and tail {name}"
        );
        assert_eq!(
            sample_bits(&live.state),
            sample_bits(&reference.state),
            "carried state {name}"
        );
    }
    fn fixed_window(_plane: usize, section: usize) -> [f32; 5] {
        *SECTIONS.get(section % 2).expect("section")
    }
    let mut expected = expected_interleaved(&template);
    dispatch!(Level::fallback(), simd => super::super::window::window_kernel(simd, &mut expected, 2, 2, fixed_window));
    for (name, run) in table::biquad_window::routes() {
        let mut actual = expected_interleaved(&template);
        run(&mut actual, 2, 2, fixed_window);
        assert_eq!(
            sample_bits(&[actual]),
            sample_bits(&[expected.clone()]),
            "biquad_window {name}"
        );
    }
}

#[kithara::test]
fn routed_cascade_accuracy_and_public_entry_contract() {
    let input = harmonics();
    let template = [input[0], input[1]].map(<[f32]>::to_vec);
    let frames = template[0].len();
    let design = Coefficients::from_params(
        Type::LowPass,
        Hertz::from_hz(48_000.0).expect("rate"),
        Hertz::from_hz(1_200.0).expect("cutoff"),
        std::f64::consts::FRAC_1_SQRT_2,
    )
    .expect("design");
    let sections = [crate::filter::in_f32(design).expect("coefficients"); 2];
    let selected = if cfg!(any(target_os = "macos", target_os = "ios")) {
        "platform"
    } else {
        "simd"
    };
    for scale in [1.0, 1.0e-10] {
        let stream: Planes = template
            .each_ref()
            .map(|p| p.iter().map(|x| x * scale).chain([0.0; 64]).collect());
        let oracle = oracle_stream(&sections, &stream.each_ref().map(Vec::as_slice));
        let mut selected_out = None;
        let mut entry_out = None;
        for (name, run) in table::biquad_cascade::routes() {
            let mut runner = table::biquad_cascade::Runner::new(TWO, TWO, design).expect("runner");
            runner.reset();
            let actual = split_stream(stream.clone(), frames, |p, r| run(&mut runner, p, r));
            if name == "entry" {
                let mut public = crate::filter::Biquad::new(TWO, TWO).expect("public");
                for section in 0..2 {
                    public.retune(section, design).expect("section");
                }
                let expected = split_stream(stream.clone(), frames, |p, r| public.process(p, r));
                assert_eq!(
                    sample_bits(&actual),
                    sample_bits(&expected),
                    "public contract at scale {scale}"
                );
                entry_out = Some(actual);
            } else {
                for range in [0..frames, frames..stream[0].len()] {
                    let spans = oracle
                        .iter()
                        .map(|p| p.get(range.clone()).expect("oracle range"));
                    let peak = spans.clone().flatten().fold(0.0_f64, |v, x| v.max(x.abs()));
                    assert!(peak > 0.0, "signal and tail oracle must be nonzero");
                    for (got, want) in actual.iter().zip(spans).flat_map(|(a, b)| {
                        a.get(range.clone()).expect("output range").iter().zip(b)
                    }) {
                        assert!(
                            (f64::from(*got) - want).abs() <= 1.0e-5 * peak,
                            "raw f64 accuracy {name}"
                        );
                    }
                }
                if name == selected {
                    selected_out = Some(actual);
                }
            }
        }
        let selected_out = selected_out.expect("selected native form");
        let entry_out = entry_out.expect("public entry");
        if scale == 1.0 {
            assert_eq!(
                sample_bits(&entry_out),
                sample_bits(&selected_out),
                "nonretiring selected entry"
            );
        }
    }
}

fn expected_interleaved([ch0, ch1]: &[Vec<f32>; 2]) -> Vec<f32> {
    ch0.iter()
        .zip(ch1)
        .flat_map(|(left, right)| [*left, *right])
        .collect()
}

#[kithara::test]
fn routed_cascade_entry_matches_public_silence_retirement() {
    let design = Coefficients {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: -0.5,
        a2: 0.0,
    };
    let mut runner =
        table::biquad_cascade::Runner::new(TWO, NonZeroUsize::MIN, design).expect("runner");
    let mut public = crate::filter::Biquad::new(TWO, NonZeroUsize::MIN).expect("public filter");
    public.retune(0, design).expect("design");
    let (_, entry) = table::biquad_cascade::routes()
        .find(|(name, _)| *name == "entry")
        .expect("entry");
    for input in [[1.0, -0.5], [0.125, -0.25]] {
        let mut actual: Planes = input.map(|v| std::iter::once(v).chain([0.0; 128]).collect());
        let mut expected = actual.clone();
        for range in [0..1, 1..31, 31..33, 33..129] {
            entry(
                &mut runner,
                &mut actual.each_mut().map(Vec::as_mut_slice),
                range.clone(),
            )
            .expect("entry shape");
            public.process(&mut expected, range).expect("public shape");
        }
        assert!(public.is_reset(), "control must retire before re-entry");
        assert_eq!(sample_bits(&actual), sample_bits(&expected));
    }
}
