#![forbid(unsafe_code)]

mod signal;

include!("support/crossover_biquad.rs");

use std::{
    f64::consts::{FRAC_1_SQRT_2, TAU},
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
};

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput};
use kithara_dsp::{
    curve::CurveShape,
    filter::{Biquad, Coefficients, Hertz, Response, StateVariableFilter, SvfDesign, Type},
    interp::{Interpolation, RateRamp, interpolate, interpolate_frame, weighted_frames},
    routes::{
        all_finite, biquad_cascade, cascade_process, centred_maxima, centred_sums, correlate,
        crossfade_linear, div, fft_dft, first_quiet, mul_add, multiply, multiply_squared_in_place,
        parameter_cubic, parameter_hold, parameter_linear, ramp, rate_ramp_positions, sanitize,
        sum_squares, svf_gains, svf_process,
    },
    spectrum::{Autocorrelation, Fft, FftLen, ShortTime, prediction_difference},
};
use kithara_signal::{AudioSpec, FrameCount, PlanarBuffer};
use kithara_test_utils::bufpool::pools;
use num_traits::{AsPrimitive, ToPrimitive};
use realfft::{RealToComplex, RealToComplexEven};
use rustfft::FftPlanner;

use crate::signal::{SIZES, tone};

fn canonical_id(value: impl std::fmt::Display) -> String {
    let suffix: String = value
        .to_string()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect();
    format!("case_{}", suffix.to_ascii_lowercase())
}

fn loud_scalar(samples: &[f32], limit: f32) -> Option<usize> {
    samples.iter().rposition(|sample| sample.abs() > limit)
}

fn last_loud(c: &mut Criterion) {
    type Search = fn(&[f32], f32) -> Option<usize>;
    let implementations: [(&str, Search); 2] = [
        ("native", kithara_dsp::last_loud),
        ("rposition", loud_scalar),
    ];
    let mut group = c.benchmark_group("last_loud");
    group.sample_size(20);
    for size in [128, 512, 4096] {
        for shape in ["silent", "last"] {
            let mut samples = vec![0.0_f32; size];
            if shape == "last" {
                *samples.last_mut().expect("nonempty") = 0.25;
            }
            let expected = loud_scalar(&samples, 1e-6);
            group.throughput(Throughput::Elements(u64::try_from(size).expect("size")));
            for (name, search) in implementations {
                assert_eq!(search(&samples, 1e-6), expected);
                group.bench_function(
                    BenchmarkId::new("case", canonical_id(format!("{shape}/{name}_{size}"))),
                    |b| {
                        b.iter(|| {
                            std::hint::black_box(search(
                                std::hint::black_box(&samples),
                                std::hint::black_box(1e-6),
                            ))
                        });
                    },
                );
            }
            for (name, search) in kithara_dsp::routes::last_loud::routes() {
                assert_eq!(search(&samples, 1e-6), expected);
                group.bench_function(
                    BenchmarkId::new("case", canonical_id(format!("{shape}/route_{name}_{size}"))),
                    |b| {
                        b.iter(|| {
                            std::hint::black_box(search(
                                std::hint::black_box(&samples),
                                std::hint::black_box(1e-6),
                            ))
                        });
                    },
                );
            }
        }
    }
    group.finish();
}

struct SvfFixedInput {
    rate: NonZeroU32,
    planes: [Vec<f32>; 2],
    cutoffs: Vec<f64>,
    design: SvfDesign,
    coefficients: [f64; 4],
}

fn svf_fixed_input(frames: usize, response: Response) -> SvfFixedInput {
    let rate = NonZeroU32::new(48_000).expect("rate");
    let samples: Vec<_> = tone(frames)
        .into_iter()
        .map(|sample| 0.25 * sample)
        .collect();
    let gain = (std::f64::consts::PI * 4000.0 / f64::from(rate.get())).tan();
    let damping = FRAC_1_SQRT_2.recip();
    let a1 = (1.0 + gain * (gain + damping)).recip();
    let a2 = gain * a1;
    SvfFixedInput {
        rate,
        planes: [samples.clone(), samples],
        cutoffs: vec![4000.0; frames],
        design: SvfDesign::new(rate, 4000.0, FRAC_1_SQRT_2, response).expect("design"),
        coefficients: [a1, a2, gain * a2, damping],
    }
}

fn scalar_svf_fixed(
    planes: &mut [Vec<f32>; 2],
    state: &mut [[f64; 2]; 2],
    coefficients: &[f64; 4],
    response: Response,
) {
    let [a1, a2, a3, damping] = *coefficients;
    for (plane, memory) in planes.iter_mut().zip(state.iter_mut()) {
        let [mut s1, mut s2] = *memory;
        for sample in plane {
            let x = f64::from(*sample);
            let v3 = x - s2;
            let v1 = a1 * s1 + a2 * v3;
            let v2 = (s2 + a2 * s1) + a3 * v3;
            s1 = 2.0 * v1 - s1;
            s2 = 2.0 * v2 - s2;
            *sample = match response {
                Response::LowPass => v2,
                Response::HighPass => (x - damping * v1) - v2,
                Response::AllPass => x - 2.0 * damping * v1,
            }
            .as_();
        }
        *memory = [s1, s2];
    }
}

fn svf_fixed(c: &mut Criterion) {
    let mut group = c.benchmark_group("svf_fixed");
    group.sample_size(20);
    for frames in [128, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames * 2).expect("stereo"),
        ));
        for response in [Response::LowPass, Response::HighPass] {
            let SvfFixedInput {
                rate,
                planes: template,
                cutoffs,
                design,
                coefficients,
            } = svf_fixed_input(frames, response);
            let mut fixed = template.clone();
            let mut dynamic = template.clone();
            StateVariableFilter::<2>::new()
                .process_fixed(&mut fixed, 0..frames, &design)
                .expect("shape");
            StateVariableFilter::<2>::new()
                .process(
                    &mut dynamic,
                    0..frames,
                    &cutoffs,
                    rate,
                    FRAC_1_SQRT_2,
                    response,
                )
                .expect("shape");
            assert!(
                fixed
                    .iter()
                    .flatten()
                    .zip(dynamic.iter().flatten())
                    .all(|(left, right)| left.is_finite()
                        && right.is_finite()
                        && (left - right).abs() <= 1e-6)
            );
            for prepared in [true, false] {
                let mode = if prepared { "fixed" } else { "per_frame" };
                group.bench_function(
                    BenchmarkId::new(
                        "case",
                        canonical_id(format!("2ch_{response:?}/{mode}_{frames}")),
                    ),
                    |b| {
                        b.iter_batched_ref(
                            || (StateVariableFilter::<2>::new(), template.clone()),
                            |(filter, planes)| {
                                if prepared {
                                    filter
                                        .process_fixed(
                                            std::hint::black_box(&mut *planes),
                                            0..frames,
                                            std::hint::black_box(&design),
                                        )
                                        .expect("shape");
                                } else {
                                    filter
                                        .process(
                                            std::hint::black_box(&mut *planes),
                                            0..frames,
                                            std::hint::black_box(&cutoffs),
                                            rate,
                                            FRAC_1_SQRT_2,
                                            response,
                                        )
                                        .expect("shape");
                                }
                                std::hint::black_box(planes);
                            },
                            BatchSize::SmallInput,
                        );
                    },
                );
            }

            let mut scalar = template.clone();
            scalar_svf_fixed(&mut scalar, &mut [[0.0; 2]; 2], &coefficients, response);
            assert!(fixed.iter().flatten().zip(scalar.iter().flatten()).all(
                |(actual, expected)| actual.is_finite()
                    && expected.is_finite()
                    && (actual - expected).abs() <= 1e-6
            ));
            group.bench_function(
                BenchmarkId::new(
                    "case",
                    canonical_id(format!("2ch_{response:?}/scalar_{frames}")),
                ),
                |b| {
                    b.iter_batched_ref(
                        || (template.clone(), [[0.0_f64; 2]; 2]),
                        |(planes, state)| {
                            scalar_svf_fixed(
                                std::hint::black_box(planes),
                                std::hint::black_box(state),
                                std::hint::black_box(&coefficients),
                                response,
                            );
                            std::hint::black_box(planes);
                        },
                        BatchSize::SmallInput,
                    );
                },
            );
        }
    }
    group.finish();
}

fn routed_svf(c: &mut Criterion) {
    let mut group = c.benchmark_group("routes/svf");
    group.sample_size(20);
    let rate = NonZeroU32::new(48_000).expect("rate");
    for frames in [128, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames * 2).expect("stereo frame count fits u64"),
        ));
        let samples: Vec<_> = tone(frames)
            .into_iter()
            .map(|sample| 0.25 * sample)
            .collect();
        let template = [samples.clone(), samples];
        let cutoffs = vec![4000.0; frames];
        for response in [Response::LowPass, Response::HighPass] {
            let design = SvfDesign::new(rate, 4000.0, FRAC_1_SQRT_2, response).expect("design");
            for (name, kernel) in kithara_dsp::routes::svf_fixed::routes() {
                group.bench_function(
                    BenchmarkId::new(
                        "case",
                        canonical_id(format!("2ch_{response:?}/fixed_{name}_{frames}")),
                    ),
                    |b| {
                        b.iter_batched_ref(
                            || (StateVariableFilter::<2>::new(), template.clone()),
                            |(filter, [ch0, ch1])| {
                                let mut slices = [ch0.as_mut_slice(), ch1.as_mut_slice()];
                                let _ = kernel(
                                    filter,
                                    std::hint::black_box(&mut slices),
                                    0..frames,
                                    std::hint::black_box(&design),
                                );
                            },
                            BatchSize::SmallInput,
                        );
                    },
                );
            }
            for (name, kernel) in svf_process::routes() {
                group.bench_function(
                    BenchmarkId::new(
                        "case",
                        canonical_id(format!("2ch_{response:?}/process_{name}_{frames}")),
                    ),
                    |b| {
                        b.iter_batched_ref(
                            || (StateVariableFilter::<2>::new(), template.clone()),
                            |(filter, [ch0, ch1])| {
                                let mut slices = [ch0.as_mut_slice(), ch1.as_mut_slice()];
                                let _ = kernel(
                                    filter,
                                    std::hint::black_box(&mut slices),
                                    0..frames,
                                    std::hint::black_box(&cutoffs),
                                    (rate, FRAC_1_SQRT_2, response),
                                );
                            },
                            BatchSize::SmallInput,
                        );
                    },
                );
            }
        }
        let mut gains = vec![0.0_f64; frames];
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        for (name, kernel) in svf_gains::routes() {
            group.bench_function(
                BenchmarkId::new("case", canonical_id(format!("gains/{name}_{frames}"))),
                |b| {
                    b.iter(|| {
                        kernel(
                            std::hint::black_box(&cutoffs),
                            std::hint::black_box(f64::from(rate.get())),
                            std::hint::black_box(&mut gains),
                        );
                    });
                },
            );
        }
    }
    group.finish();
}

mod consts {
    use super::NonZeroUsize;

    pub(super) const FFT_LENS: [usize; 3] = [1_024, 3_072, 4_096];
    pub(super) const GAIN32: f32 = 0.5;
    pub(super) const GAIN64: f64 = 0.5;
    pub(super) const POISON16: i16 = 1_234;
    pub(super) const POISON32: f32 = 7.0;
    pub(super) const SIX: NonZeroUsize = NonZeroUsize::MIN.saturating_add(5);
    pub(super) const SUFFIX: usize = 3;
    pub(super) const TWO: NonZeroUsize = NonZeroUsize::MIN.saturating_add(1);
}

fn kernels(c: &mut Criterion) {
    let mut group = c.benchmark_group("layout");
    for frames in SIZES {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let planes = vec![vec![0.25_f32; frames]; consts::SIX.get()];
        let planar = planes.concat();
        let mut restored = planes.clone();
        for channels in [consts::TWO, consts::SIX] {
            let input = prepare_planar(&planar[..channels.get() * frames], channels, frames);
            let mut interleaved = vec![0.0_f32; channels.get() * frames];
            group.bench_with_input(
                BenchmarkId::new(
                    "case",
                    canonical_id(format!("fi_interleave_{channels}ch_{frames}")),
                ),
                &frames,
                |b, _| {
                    b.iter(|| {
                        fast_interleave::interleave_variable(
                            std::hint::black_box(&planes[..channels.get()]),
                            0..frames,
                            &mut interleaved,
                            channels,
                        );
                    });
                },
            );
            group.bench_with_input(
                BenchmarkId::new(
                    "case",
                    canonical_id(format!("fi_deinterleave_{channels}ch_{frames}")),
                ),
                &frames,
                |b, _| {
                    b.iter(|| {
                        fast_interleave::deinterleave_variable(
                            std::hint::black_box(&interleaved),
                            channels,
                            &mut restored,
                            0..frames,
                        );
                    });
                },
            );
            group.bench_with_input(
                BenchmarkId::new(
                    "case",
                    canonical_id(format!("interleave_{channels}ch_{frames}")),
                ),
                &frames,
                |b, _| {
                    b.iter(|| {
                        kithara_dsp::interleave_into(
                            std::hint::black_box(input.view()),
                            &mut interleaved,
                        )
                        .expect("prepared output fits");
                    });
                },
            );
            group.bench_with_input(
                BenchmarkId::new(
                    "case",
                    canonical_id(format!("deinterleave_{channels}ch_{frames}")),
                ),
                &frames,
                |b, _| {
                    b.iter(|| {
                        kithara_dsp::deinterleave_variable(
                            std::hint::black_box(&interleaved),
                            channels,
                            &mut restored,
                            0..frames,
                        );
                    });
                },
            );
        }
        let mut noisy = vec![f32::from_bits(1); frames];
        group.bench_with_input(
            BenchmarkId::new("case", canonical_id(format!("{}_{}", "sanitize", frames))),
            &frames,
            |b, _| {
                b.iter(|| kithara_dsp::sanitize(std::hint::black_box(&mut noisy)));
            },
        );
    }
    group.finish();
}

fn routed_window(c: &mut Criterion) {
    let mut group = c.benchmark_group("routes/window");
    for frames in [128, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let noisy = vec![f32::from_bits(1); frames];
        for (name, kernel) in sanitize::routes() {
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("sanitize_{name}_{frames}"))),
                &frames,
                |b, _| {
                    b.iter_batched_ref(
                        || noisy.clone(),
                        |buf| kernel(std::hint::black_box(buf)),
                        BatchSize::SmallInput,
                    );
                },
            );
        }
        let finite = vec![0.25_f32; frames];
        for (name, kernel) in all_finite::routes() {
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("all_finite_{name}_{frames}"))),
                &frames,
                |b, _| {
                    b.iter(|| kernel(std::hint::black_box(&finite)));
                },
            );
        }
        let quiet_planes: [&[f32]; 2] = [&finite, &finite];
        for (name, kernel) in first_quiet::routes() {
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("first_quiet_{name}_{frames}"))),
                &frames,
                |b, _| {
                    b.iter(|| kernel(std::hint::black_box(&quiet_planes), 0..frames, 1e-6));
                },
            );
        }
    }
    group.finish();
}

/// The symmetric Hann window the analyzers built for themselves before
/// `spectrum::Fft`.
fn hann(len: usize) -> Vec<f32> {
    let span = len.saturating_sub(1).to_f64().unwrap_or(1.0);
    (0..len)
        .filter_map(|n| n.to_f64())
        .filter_map(|n| (0.5 - 0.5 * (TAU * n / span).cos()).to_f32())
        .collect()
}

fn vector(c: &mut Criterion) {
    let mut group = c.benchmark_group("vector");
    for size in SIZES {
        group.throughput(Throughput::Elements(
            u64::try_from(size).expect("size fits u64"),
        ));
        let samples = tone(size);
        group.bench_with_input(
            BenchmarkId::new("case", canonical_id(format!("{}_{}", "sum_squares", size))),
            &size,
            |b, _| {
                b.iter(|| kithara_dsp::sum_squares(std::hint::black_box(&samples)));
            },
        );
        for (name, kernel) in sum_squares::routes() {
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("sum_squares_{name}_{size}"))),
                &size,
                |b, _| {
                    b.iter(|| kernel(std::hint::black_box(&samples)));
                },
            );
        }
    }
    group.finish();
}

fn curve(c: &mut Criterion) {
    for (name, shape) in [
        ("hold", CurveShape::HOLD),
        ("linear", CurveShape::LINEAR),
        (
            "cubic",
            CurveShape::cubic(0.2, 0.6).expect("ordered handles"),
        ),
    ] {
        let mut group = c.benchmark_group(format!("curve_{name}"));
        for frames in [13_u32, 128, 512] {
            group.throughput(Throughput::Elements(u64::from(frames)));
            let positions: Vec<_> = (0..frames)
                .map(|frame| f64::from(frame) / f64::from(frames - 1))
                .collect();
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("native_{frames}"))),
                &positions,
                |b, positions| {
                    b.iter_batched_ref(
                        || positions.clone(),
                        |values| {
                            shape.process(
                                std::hint::black_box(values),
                                std::hint::black_box([0.75, 0.25]),
                            );
                        },
                        BatchSize::SmallInput,
                    );
                },
            );
            let hold = parameter_hold::routes();
            let linear = parameter_linear::routes();
            for (form, kernel) in hold
                .filter(|_| name == "hold")
                .chain(linear.filter(|_| name == "linear"))
            {
                group.bench_with_input(
                    BenchmarkId::new("case", canonical_id(format!("{form}_{frames}"))),
                    &positions,
                    |b, positions| {
                        b.iter_batched_ref(
                            || positions.clone(),
                            |values| {
                                kernel(
                                    std::hint::black_box(values),
                                    std::hint::black_box([0.75, 0.25]),
                                );
                            },
                            BatchSize::SmallInput,
                        );
                    },
                );
            }
            if name == "cubic" {
                for (form, kernel) in parameter_cubic::routes() {
                    group.bench_with_input(
                        BenchmarkId::new("case", canonical_id(format!("{form}_{frames}"))),
                        &positions,
                        |b, positions| {
                            b.iter_batched_ref(
                                || positions.clone(),
                                |values| {
                                    kernel(
                                        std::hint::black_box(values),
                                        std::hint::black_box([0.75, 0.25]),
                                        0.2,
                                        0.6,
                                    );
                                },
                                BatchSize::SmallInput,
                            );
                        },
                    );
                }
            }
        }
        group.finish();
    }
}

fn ratio_ramp(c: &mut Criterion) {
    let mut group = c.benchmark_group("ratio_ramp");
    for frames in [128, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let mut output = vec![0.0; frames];
        for (name, kernel) in kithara_dsp::routes::ratio_ramp::routes() {
            group.bench_function(
                BenchmarkId::new("case", canonical_id(format!("{}_{}", name, frames))),
                |b| {
                    b.iter(|| {
                        kernel(
                            std::hint::black_box(&mut output),
                            std::hint::black_box((1_u64 << 25) + 3),
                            std::hint::black_box(NonZeroU64::new(997).expect("positive")),
                        );
                    });
                },
            );
        }
    }
    group.finish();
}

fn narrow_f64(c: &mut Criterion) {
    let mut group = c.benchmark_group("narrow_f64");
    for frames in [128, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let input: Vec<_> = tone(frames).into_iter().map(f64::from).collect();
        let mut output = vec![0.0; frames];
        for native in [true, false] {
            group.bench_function(
                BenchmarkId::new(
                    "case",
                    canonical_id(format!(
                        "{}_{}",
                        if native { "native" } else { "scalar" },
                        frames
                    )),
                ),
                |b| {
                    b.iter(|| {
                        let (input, output) = (
                            std::hint::black_box(&input),
                            std::hint::black_box(&mut output),
                        );
                        if native {
                            kithara_dsp::narrow_f64(input, output);
                        } else {
                            for (value, input) in output.iter_mut().zip(input) {
                                *value = input.as_();
                            }
                        }
                    });
                },
            );
        }
        for (name, kernel) in kithara_dsp::routes::narrow_f64::routes() {
            group.bench_function(
                BenchmarkId::new("case", canonical_id(format!("route_{name}_{frames}"))),
                |b| {
                    b.iter(|| {
                        kernel(
                            std::hint::black_box(&input),
                            std::hint::black_box(&mut output),
                        );
                    });
                },
            );
        }
    }
    group.finish();
}

fn multiply_squared(c: &mut Criterion) {
    let mut group = c.benchmark_group("multiply_squared_in_place");
    for frames in [128, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let input = tone(frames);
        let square = vec![0.7; frames];
        let gains = vec![0.3; frames];
        for native in [true, false] {
            group.bench_function(
                BenchmarkId::new(
                    "case",
                    canonical_id(format!(
                        "{}_{}",
                        if native { "native" } else { "scalar" },
                        frames
                    )),
                ),
                |b| {
                    b.iter_batched_ref(
                        || input.clone(),
                        |output| {
                            let (output, square, gains) = (
                                std::hint::black_box(output),
                                std::hint::black_box(&square),
                                std::hint::black_box(&gains),
                            );
                            if native {
                                kithara_dsp::multiply_squared_in_place(output, square, gains);
                            } else {
                                for ((value, square), gain) in
                                    output.iter_mut().zip(square).zip(gains)
                                {
                                    *value = (*value * (square * square)) * gain;
                                }
                            }
                        },
                        BatchSize::SmallInput,
                    );
                },
            );
        }
        for (name, kernel) in multiply_squared_in_place::routes() {
            group.bench_function(
                BenchmarkId::new("case", canonical_id(format!("route_{name}_{frames}"))),
                |b| {
                    b.iter_batched_ref(
                        || input.clone(),
                        |output| {
                            kernel(
                                std::hint::black_box(output),
                                std::hint::black_box(&square),
                                std::hint::black_box(&gains),
                            );
                        },
                        BatchSize::SmallInput,
                    );
                },
            );
        }
    }
    group.finish();
}

fn routed_ramp(c: &mut Criterion) {
    let mut group = c.benchmark_group("ramp");
    for frames in [128, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let mut output = vec![0.0; frames];
        for (name, kernel) in ramp::routes() {
            group.bench_function(
                BenchmarkId::new("case", canonical_id(format!("{}_{}", name, frames))),
                |b| {
                    b.iter(|| {
                        kernel(
                            std::hint::black_box(&mut output),
                            std::hint::black_box(0.25),
                            std::hint::black_box(0.001),
                        )
                    });
                },
            );
        }
    }
    group.finish();
}

fn routed_div(c: &mut Criterion) {
    let mut group = c.benchmark_group("div");
    for frames in [128, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let input = tone(frames);
        for (name, kernel) in div::routes() {
            group.bench_function(
                BenchmarkId::new("case", canonical_id(format!("{}_{}", name, frames))),
                |b| {
                    b.iter_batched_ref(
                        || input.clone(),
                        |samples| kernel(std::hint::black_box(samples), std::hint::black_box(1.25)),
                        BatchSize::SmallInput,
                    );
                },
            );
        }
    }
    group.finish();
}

fn routed_mul_add(c: &mut Criterion) {
    let mut group = c.benchmark_group("mul_add");
    for frames in [128, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let input = tone(frames);
        let acc = vec![0.25; frames];
        for (name, kernel) in mul_add::routes() {
            group.bench_function(
                BenchmarkId::new("case", canonical_id(format!("{}_{}", name, frames))),
                |b| {
                    b.iter_batched_ref(
                        || acc.clone(),
                        |acc| {
                            kernel(
                                std::hint::black_box(&input),
                                std::hint::black_box(&input),
                                std::hint::black_box(acc),
                            )
                        },
                        BatchSize::SmallInput,
                    );
                },
            );
        }
    }
    group.finish();
}

fn routed_centred_windows(c: &mut Criterion) {
    type Operation = fn(&[f32], usize, usize, &mut [f32]) -> usize;
    let mut group = c.benchmark_group("centred_window");
    for frames in [512, 4096] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let input = tone(frames);
        let mut output = vec![0.0_f32; frames];
        let kernels: [(&str, Vec<(&str, Operation)>); 2] = [
            ("sums", centred_sums::routes().collect()),
            ("maxima", centred_maxima::routes().collect()),
        ];
        for (operation, routes) in kernels {
            for (name, kernel) in routes {
                group.bench_function(
                    BenchmarkId::new("case", canonical_id(format!("{operation}_{name}_{frames}"))),
                    |b| {
                        b.iter(|| {
                            kernel(
                                std::hint::black_box(&input),
                                std::hint::black_box(8),
                                std::hint::black_box(0),
                                std::hint::black_box(&mut output),
                            )
                        });
                    },
                );
            }
        }
    }
    group.finish();
}

fn downmix(c: &mut Criterion) {
    let mut group = c.benchmark_group("downmix");
    for frames in SIZES {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let mut mono = vec![0.0_f32; frames];
        for channels in [consts::TWO, consts::SIX] {
            let interleaved = tone(channels.get() * frames);
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("{channels}ch_{frames}"))),
                &frames,
                |b, _| {
                    b.iter(|| {
                        kithara_dsp::downmix(
                            std::hint::black_box(&interleaved),
                            channels,
                            &mut mono,
                        )
                    });
                },
            );
        }
    }
    group.finish();
}

fn spectrum(c: &mut Criterion) {
    let region = pools();
    let mut group = c.benchmark_group("spectrum");
    for len in consts::FFT_LENS {
        group.throughput(Throughput::Elements(
            u64::try_from(len).expect("length fits u64"),
        ));
        let frame = tone(len);
        let fft =
            Fft::new(FftLen::new(len).expect("bench lengths are f·2ⁿ")).expect("the FFT builds");
        let mut bins = fft.spectrum(&region).expect("the planes fit the region");
        group.bench_with_input(
            BenchmarkId::new("case", canonical_id(format!("{}_{}", "fft", len))),
            &len,
            |b, _| {
                b.iter(|| fft.forward(std::hint::black_box(&frame), &mut bins).is_ok());
            },
        );
        let window = hann(len);
        let reference: RealToComplexEven<f32> = RealToComplexEven::new(len, &mut FftPlanner::new());
        let mut input = reference.make_input_vec();
        let mut output = reference.make_output_vec();
        let mut scratch = reference.make_scratch_vec();
        group.bench_with_input(
            BenchmarkId::new("case", canonical_id(format!("{}_{}", "realfft", len))),
            &len,
            |b, _| {
                b.iter(|| {
                    for ((slot, sample), weight) in input
                        .iter_mut()
                        .zip(std::hint::black_box(&frame))
                        .zip(&window)
                    {
                        *slot = sample * weight;
                    }
                    reference
                        .process_with_scratch(&mut input, &mut output, &mut scratch)
                        .is_ok()
                });
            },
        );
        let fft_len = FftLen::new(len).expect("bench lengths match supported FFT sizes");
        let mut runner = fft_dft::Runner::new(fft_len, &region).expect("routed fft runner builds");
        for (name, run) in fft_dft::routes() {
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("route_{name}_{len}"))),
                &len,
                |b, _| {
                    b.iter(|| {
                        let _ =
                            std::hint::black_box(run(&mut runner, std::hint::black_box(&frame)));
                    });
                },
            );
        }
        let mut mul_out = vec![0.0_f32; len];
        for (name, kernel) in multiply::routes() {
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("multiply_{name}_{len}"))),
                &len,
                |b, _| {
                    b.iter(|| {
                        kernel(
                            std::hint::black_box(&frame),
                            std::hint::black_box(&window),
                            std::hint::black_box(&mut mul_out),
                        )
                    });
                },
            );
        }
    }
    group.finish();
}

fn short_time(c: &mut Criterion) {
    let region = pools();
    let mut group = c.benchmark_group("short_time");
    for len in consts::FFT_LENS {
        group.throughput(Throughput::Elements(
            u64::try_from(len).expect("length fits u64"),
        ));
        let fft_len = FftLen::new(len).expect("bench lengths match supported FFT sizes");
        let mut kernel = ShortTime::new(Fft::new(fft_len).expect("the FFT builds"), &region)
            .expect("the kernel fits the region");
        let input = tone(len);
        let mut output = vec![0.0_f32; len];
        kernel
            .process(
                std::hint::black_box(&input),
                std::hint::black_box(&mut output),
                |_| {},
            )
            .expect("prime");
        group.bench_with_input(
            BenchmarkId::new("case", canonical_id(format!("{}_{}", "process", len))),
            &len,
            |b, _| {
                b.iter(|| {
                    kernel
                        .process(
                            std::hint::black_box(&input),
                            std::hint::black_box(&mut output),
                            |_| {},
                        )
                        .is_ok()
                });
            },
        );
    }
    group.finish();
}

fn prediction(c: &mut Criterion) {
    let mut group = c.benchmark_group("prediction_difference");
    group.sample_size(20);
    for size in [1, 3, 17, 64, 513, 1024] {
        group.throughput(Throughput::Elements(
            u64::try_from(size).expect("size fits u64"),
        ));
        let re = tone(size);
        let im: Vec<f32> = re.iter().rev().copied().collect();
        let mut history: [Vec<f32>; 4] = std::array::from_fn(|_| vec![0.0; size + 1]);
        group.bench_with_input(
            BenchmarkId::new("case", canonical_id(size)),
            &size,
            |b, _| {
                b.iter(|| {
                    prediction_difference(
                        [std::hint::black_box(&re), std::hint::black_box(&im)],
                        std::hint::black_box(&mut history)
                            .each_mut()
                            .map(Vec::as_mut_slice),
                    )
                });
            },
        );
        for (name, kernel) in kithara_dsp::routes::prediction_difference::routes() {
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("route_{name}_{size}"))),
                &size,
                |b, _| {
                    b.iter(|| {
                        kernel(
                            [std::hint::black_box(&re), std::hint::black_box(&im)],
                            std::hint::black_box(&mut history)
                                .each_mut()
                                .map(Vec::as_mut_slice),
                        )
                    });
                },
            );
        }
    }
    group.finish();
}

fn autocorrelation(c: &mut Criterion) {
    let region = pools();
    let mut group = c.benchmark_group("autocorrelation");
    for size in SIZES {
        group.throughput(Throughput::Elements(
            u64::try_from(size).expect("size fits u64"),
        ));
        let frame = tone(size);
        let mut acf = Autocorrelation::new(
            NonZeroUsize::new(size).expect("bench sizes are non-zero"),
            &region,
        )
        .expect("the padding fits the region");
        let mut output = vec![0.0_f32; size];
        group.bench_with_input(
            BenchmarkId::new("case", canonical_id(format!("{}_{}", "process", size))),
            &size,
            |b, _| {
                b.iter(|| acf.process(std::hint::black_box(&frame), &mut output));
            },
        );
        for (name, kernel) in correlate::routes() {
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("correlate_{name}_{size}"))),
                &size,
                |b, _| {
                    b.iter(|| {
                        kernel(
                            std::hint::black_box(&frame),
                            std::hint::black_box(&frame[..size.min(64)]),
                            std::hint::black_box(&mut output),
                        )
                    });
                },
            );
        }
    }
    group.finish();
}

fn low_pass() -> Coefficients<f64> {
    Coefficients::from_params(
        Type::LowPass,
        Hertz::from_hz(48_000.0).expect("positive rate"),
        Hertz::from_hz(4_000.0).expect("positive cutoff"),
        FRAC_1_SQRT_2,
    )
    .expect("valid low-pass")
}

fn biquad(c: &mut Criterion) {
    const FRAMES: usize = 1_024;
    let low_pass = low_pass();
    let mut group = c.benchmark_group("biquad");
    group.throughput(Throughput::Elements(
        u64::try_from(FRAMES).expect("frame count fits u64"),
    ));
    for channels in [1_usize, 2, 8] {
        for sections in [1_usize, 4] {
            let mut filter = Biquad::new(
                NonZeroUsize::new(channels).expect("bench channels are non-zero"),
                NonZeroUsize::new(sections).expect("bench sections are non-zero"),
            )
            .expect("filter builds");
            for section in 0..sections {
                filter.retune(section, low_pass).expect("section in range");
            }
            let mut planes = vec![vec![0.25_f32; FRAMES]; channels];
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("{channels}ch_{sections}"))),
                &sections,
                |b, _| {
                    b.iter(|| {
                        filter
                            .process(std::hint::black_box(&mut planes), 0..FRAMES)
                            .is_ok()
                    });
                },
            );
        }
    }
    let route_template = [
        tone(FRAMES),
        tone(FRAMES).into_iter().map(|sample| -sample).collect(),
    ];
    for (name, run) in biquad_cascade::routes() {
        group.bench_function(
            BenchmarkId::new("case", canonical_id(format!("route_2ch_2_{name}"))),
            |b| {
                b.iter_batched_ref(
                    || {
                        (
                            biquad_cascade::Runner::new(consts::TWO, consts::TWO, low_pass)
                                .expect("routed biquad runner"),
                            route_template.clone(),
                        )
                    },
                    |(runner, [ch0, ch1])| {
                        let _ = run(
                            runner,
                            std::hint::black_box(&mut [ch0.as_mut_slice(), ch1.as_mut_slice()]),
                            0..FRAMES,
                        );
                    },
                    BatchSize::NumIterations(64),
                );
            },
        );
    }
    let coeffs = [[0.5_f32, 0.25, 0.125, -0.25, 0.125]; 4];
    for (name, kernel) in cascade_process::routes() {
        group.bench_function(
            BenchmarkId::new("case", canonical_id(format!("cascade_process_{name}"))),
            |b| {
                b.iter_batched_ref(
                    || ([[0.0_f32; 4]; 4], route_template.clone()),
                    |(state, [ch0, ch1])| {
                        kernel(
                            std::hint::black_box(&coeffs),
                            std::hint::black_box(state),
                            consts::TWO,
                            std::hint::black_box(&mut [ch0.as_mut_slice(), ch1.as_mut_slice()]),
                            0..FRAMES,
                        );
                    },
                    BatchSize::SmallInput,
                );
            },
        );
    }
    group.finish();
}

fn svf(c: &mut Criterion) {
    let mut group = c.benchmark_group("svf");
    let rate = NonZeroU32::new(48_000).expect("bench rate");
    for frames in [128_usize, 1_024] {
        let samples: Vec<_> = tone(frames)
            .into_iter()
            .map(|sample| 0.25 * sample)
            .collect();
        let template = [samples.clone(), samples];
        let cutoffs = vec![4_000.0; frames];
        group.throughput(Throughput::Elements(
            u64::try_from(frames * 2).expect("stereo frame count fits u64"),
        ));
        for response in [Response::LowPass, Response::HighPass] {
            let mut filter = StateVariableFilter::<2>::new();
            let mut probe = template.clone();
            assert!(
                filter
                    .process(
                        &mut probe,
                        0..frames,
                        &cutoffs,
                        rate,
                        FRAC_1_SQRT_2,
                        response
                    )
                    .is_ok()
            );
            assert!(probe.iter().flatten().all(|sample| sample.is_finite()));
            assert!(probe.iter().flatten().any(|sample| *sample != 0.0));
            filter.reset();
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("2ch_{response:?}_{frames}"))),
                &frames,
                |b, &frames| {
                    b.iter_batched_ref(
                        || template.clone(),
                        |planes| {
                            let result = filter.process(
                                std::hint::black_box(&mut *planes),
                                0..frames,
                                std::hint::black_box(&cutoffs),
                                rate,
                                FRAC_1_SQRT_2,
                                response,
                            );
                            std::hint::black_box(result.is_ok());
                            std::hint::black_box(planes);
                        },
                        BatchSize::SmallInput,
                    );
                },
            );
        }
    }
    group.finish();
}

fn biquad_decay(c: &mut Criterion) {
    const FRAMES: usize = 1_024;
    let low_pass = low_pass();
    let mut group = c.benchmark_group("biquad_decay");
    group.throughput(Throughput::Elements(
        u64::try_from(FRAMES).expect("frame count fits u64"),
    ));
    let mut filter = Biquad::new(consts::TWO, NonZeroUsize::MIN).expect("filter builds");
    filter.retune(0, low_pass).expect("section 0 exists");
    let burst: Vec<f32> = (0..FRAMES)
        .map(|frame| if frame < 64 { 0.5 } else { 0.0 })
        .collect();
    let template = vec![burst; consts::TWO.get()];
    let mut planes = template.clone();
    group.bench_function(
        BenchmarkId::new("case", canonical_id("burst_into_silence_2ch")),
        |b| {
            b.iter(|| {
                planes.clone_from(&template);
                for start in (0..FRAMES).step_by(64) {
                    let _ = std::hint::black_box(filter.process(&mut planes, start..start + 64));
                }
            });
        },
    );
    group.finish();
}

fn interp(c: &mut Criterion) {
    const FRAMES: usize = 1_024;
    let window: Vec<f32> = std::iter::successors(Some(0.0_f32), |phase| Some(phase + 0.05))
        .map(f32::sin)
        .take(FRAMES + 4)
        .collect();
    let mut group = c.benchmark_group("interp");
    for ratio in [0.5_f64, 1.001, 2.0] {
        let positions: Vec<f32> =
            std::iter::successors(Some(1.0_f64), |position| Some(position + ratio))
                .take_while(|position| *position < 1_024.0)
                .filter_map(|position| position.to_f32())
                .collect();
        let mut output = vec![0.0_f32; positions.len()];
        group.throughput(Throughput::Elements(
            u64::try_from(positions.len()).expect("position count fits u64"),
        ));
        for method in [
            Interpolation::Linear,
            Interpolation::Quadratic,
            Interpolation::Hermite,
            Interpolation::Watte,
        ] {
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("{method:?}_{ratio}"))),
                &ratio,
                |b, _| {
                    b.iter(|| {
                        interpolate(
                            method,
                            std::hint::black_box(&window),
                            std::hint::black_box(&positions),
                            &mut output,
                        )
                        .is_ok()
                    });
                },
            );
        }
        for (name, kernel) in kithara_dsp::routes::interpolate::routes() {
            group.bench_with_input(
                BenchmarkId::new("case", canonical_id(format!("route_{name}_{ratio}"))),
                &ratio,
                |b, _| {
                    b.iter(|| {
                        kernel(
                            Interpolation::Hermite,
                            std::hint::black_box(&window),
                            std::hint::black_box(&positions),
                            std::hint::black_box(&mut output),
                        )
                        .is_ok()
                    });
                },
            );
        }
    }
    group.finish();
}

fn rate_ramp_positions(c: &mut Criterion) {
    let mut group = c.benchmark_group("rate_ramp_positions");
    let ramp_frames = NonZeroU32::MIN.saturating_add(63);
    for frames in [64, 128, 256, 512, 1024] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let mut output = vec![0.0_f32; frames];
        let ramp = RateRamp::new(1.0, 1.5, ramp_frames);
        let cutoff_end = ramp.offset(frames.saturating_mul(3) / 4);
        for (case, spec, end) in [
            ("hold", RateRamp::hold(1.25), f64::INFINITY),
            ("ramp", ramp, f64::INFINITY),
            ("cutoff", ramp, cutoff_end),
        ] {
            for (name, kernel) in rate_ramp_positions::routes() {
                group.bench_function(
                    BenchmarkId::new("case", canonical_id(format!("{case}_{name}_{frames}"))),
                    |b| {
                        b.iter(|| {
                            std::hint::black_box(kernel(
                                std::hint::black_box(spec),
                                std::hint::black_box(0.0),
                                std::hint::black_box(end),
                                std::hint::black_box(&mut output),
                            ))
                        });
                    },
                );
            }
        }
    }
    group.finish();
}

type Crossfade = fn(&[f32], &mut [f32], NonZeroUsize, usize, usize) -> usize;

/// The scalar audio-join law is an independent timing control.
fn previous_audio_crossfade(
    outgoing: &[f32],
    output: &mut [f32],
    channels: NonZeroUsize,
    first: usize,
    frames: usize,
) -> usize {
    let mut frame = u16::try_from(first).expect("benchmark position");
    let frames = u16::try_from(frames).expect("benchmark denominator");
    for (old, incoming) in outgoing
        .chunks_exact(channels.get())
        .zip(output.chunks_exact_mut(channels.get()))
    {
        if frame >= frames {
            break;
        }
        let gain = f32::from(frame) / f32::from(frames);
        for (&old, incoming) in old.iter().zip(incoming) {
            if old.to_bits() != incoming.to_bits() {
                *incoming = old.mul_add(1.0 - gain, *incoming * gain);
            }
        }
        frame += 1;
    }
    usize::from(frame) - first
}

fn crossfade(c: &mut Criterion) {
    let old_sample = 0.314_159_f32;
    let new_sample = -0.271_828_f32;
    let mut kernels: Vec<(String, Crossfade)> = vec![
        ("crossfade_linear".to_owned(), kithara_dsp::crossfade_linear),
        (
            "crossfade_previous_audio".to_owned(),
            previous_audio_crossfade,
        ),
    ];
    for (route_name, kernel) in crossfade_linear::routes() {
        kernels.push((format!("crossfade_linear_{route_name}"), kernel));
    }
    for (name, kernel) in kernels {
        let mut group = c.benchmark_group(name);
        group.sample_size(20);
        let mut shapes = Vec::new();
        for frames in SIZES {
            for channels in [NonZeroUsize::MIN, consts::TWO, consts::SIX] {
                shapes.push((channels, frames, frames.to_string(), 0, frames, new_sample));
            }
        }
        shapes.extend([
            (consts::TWO, 7, "7".to_owned(), 0, 7, new_sample),
            (consts::SIX, 127, "127".to_owned(), 0, 127, new_sample),
            (consts::TWO, 127, "127-tail".to_owned(), 1, 127, new_sample),
            (
                consts::TWO,
                4096,
                "4096-chunk128".to_owned(),
                0,
                128,
                new_sample,
            ),
            (consts::TWO, 7, "7-identity".to_owned(), 0, 7, old_sample),
        ]);
        for (channels, frames, shape, tail, chunk, input_sample) in shapes {
            let old = vec![old_sample; frames * channels.get() + tail];
            let apply = |output: &mut [f32]| {
                let mut processed = 0;
                for (outgoing, incoming) in std::hint::black_box(&old)
                    .chunks(chunk * channels.get())
                    .zip(output.chunks_mut(chunk * channels.get()))
                {
                    processed += kernel(outgoing, incoming, channels, processed, frames);
                }
                processed
            };
            let mut expected = vec![input_sample; old.len()];
            assert_eq!(
                previous_audio_crossfade(&old, &mut expected, channels, 0, frames),
                frames
            );
            let mut actual = vec![input_sample; old.len()];
            assert_eq!(apply(&mut actual), frames);
            assert!(
                actual
                    .iter()
                    .zip(&expected)
                    .all(|(actual, expected)| actual.to_bits() == expected.to_bits()),
                "kernel timing control must preserve the scalar law and tail"
            );
            group.throughput(Throughput::Elements(
                u64::try_from(frames).expect("frame count"),
            ));
            group.bench_function(
                BenchmarkId::new("case", canonical_id(format!("{channels}ch_{shape}"))),
                |b| {
                    b.iter_batched_ref(
                        || vec![input_sample; old.len()],
                        |output| std::hint::black_box(apply(std::hint::black_box(output))),
                        BatchSize::SmallInput,
                    );
                },
            );
        }
        group.finish();
    }
}

fn source_frames(c: &mut Criterion) {
    let mut group = c.benchmark_group("source_frames");
    for channels in [1_usize, 2, 4, 6, 9] {
        let samples = vec![0.25; channels * 33];
        let offsets = std::array::from_fn::<_, 33, _>(|tap| tap * channels);
        let weights = [0.125; 33];
        let mut frame = vec![0.0; channels];
        let mut sums = vec![0.0; channels];
        group.throughput(Throughput::Elements(
            u64::try_from(channels).expect("channels"),
        ));
        group.bench_function(
            BenchmarkId::new(
                "case",
                canonical_id(format!("{}_{}", "interpolate", channels)),
            ),
            |b| {
                b.iter(|| {
                    interpolate_frame(
                        std::hint::black_box(&samples[..channels]),
                        std::hint::black_box(&samples[channels..2 * channels]),
                        std::hint::black_box(0.531_589_7),
                        &mut frame,
                    );
                    std::hint::black_box(&frame);
                });
            },
        );
        group.bench_function(
            BenchmarkId::new("case", canonical_id(format!("{}_{}", "weighted", channels))),
            |b| {
                b.iter(|| {
                    weighted_frames(
                        std::hint::black_box(&samples),
                        std::hint::black_box(&offsets),
                        std::hint::black_box(&weights),
                        channels,
                        &mut sums,
                    )
                    .expect("resolved taps");
                    std::hint::black_box(&sums);
                });
            },
        );
    }
    group.finish();
}

fn criterion_benchmarks(c: &mut Criterion) {
    pcm16_conversion(c);
    pcm16_quantization(c);
    pcm_comparisons(c);
    typed_pcm_comparisons(c);
    last_loud(c);
    svf_fixed(c);
    routed_svf(c);
    crossfade(c);
    kernels(c);
    routed_layout(c);
    vector(c);
    curve(c);
    ratio_ramp(c);
    narrow_f64(c);
    multiply_squared(c);
    routed_window(c);
    routed_ramp(c);
    routed_div(c);
    routed_mul_add(c);
    routed_centred_windows(c);
    downmix(c);
    biquad(c);
    bench(c);
    biquad_decay(c);
    svf(c);
    interp(c);
    rate_ramp_positions(c);
    source_frames(c);
    spectrum(c);
    short_time(c);
    prediction(c);
    autocorrelation(c);
}

include!("support/kernels.rs");
include!("support/pcm16.rs");
include!("support/pcm_comparisons.rs");
include!("support/typed_pcm.rs");
include!("support/layout.rs");

struct ShortTimePrepared {
    kernel: ShortTime,
    input: Vec<f32>,
    output: Vec<f32>,
}

fn prepare_short_time(len: usize) -> ShortTimePrepared {
    let region = pools();
    let mut kernel = ShortTime::new(
        Fft::new(FftLen::new(len).expect("FFT length")).expect("FFT"),
        &region,
    )
    .expect("kernel");
    let input = tone(len);
    let mut output = vec![0.0_f32; len];
    kernel.process(&input, &mut output, |_| {}).expect("prime");
    ShortTimePrepared {
        kernel,
        input,
        output,
    }
}

#[metabench::benchmark(KERNEL_SHORT_TIME, "short_time", "case", gungraun_setup = prepare_short_time)]
#[bench::case_process_1024(1024_usize)]
#[bench::case_process_3072(3072_usize)]
#[bench::case_process_4096(4096_usize)]
fn native_short_time(mut prepared: ShortTimePrepared) -> ShortTimePrepared {
    prepared
        .kernel
        .process(
            std::hint::black_box(&prepared.input),
            std::hint::black_box(&mut prepared.output),
            |_| {},
        )
        .expect("process");
    prepared
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [
        KERNEL_PCM16_DECODE,
        KERNEL_PCM16_ENCODE,
        KERNEL_PCM16_QUANTIZATION,
        KERNEL_LLC_I32,
        KERNEL_LLC_DYADIC_I16,
        KERNEL_LLC_DYADIC_I32,
        KERNEL_HALF_I16,
        KERNEL_HALF_U16,
        KERNEL_HALF_I24,
        KERNEL_HALF_U24,
        KERNEL_HALF_I32,
        KERNEL_HALF_U32,
        KERNEL_HALF_I64,
        KERNEL_HALF_F32,
        KERNEL_HALF_F64,
        KERNEL_TYPED_LAYOUT,
        KERNEL_LAST_LOUD,
        KERNEL_SVF_FIXED,
        KERNEL_CROSSFADE_LINEAR,
        KERNEL_CROSSFADE_PREVIOUS,
        KERNEL_LAYOUT,
        KERNEL_LAYOUT_ROUTES,
        KERNEL_VECTOR,
        KERNEL_CURVE_HOLD,
        KERNEL_CURVE_LINEAR,
        KERNEL_CURVE_CUBIC,
        KERNEL_RATIO_RAMP,
        KERNEL_NARROW,
        KERNEL_MULTIPLY_SQUARED,
        KERNEL_RAMP,
        KERNEL_DIV,
        KERNEL_MUL_ADD,
        KERNEL_DOWNMIX,
        KERNEL_BIQUAD,
        KERNEL_CROSSOVER,
        KERNEL_DECAY,
        KERNEL_SVF,
        KERNEL_INTERP,
        KERNEL_RATE_RAMP_POSITIONS,
        KERNEL_SOURCE_FRAMES,
        KERNEL_SPECTRUM,
        KERNEL_SHORT_TIME,
        KERNEL_PREDICTION,
        KERNEL_AUTOCORRELATION,
    ],
    allocator = std::alloc::System,
);
