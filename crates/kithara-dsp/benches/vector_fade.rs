#![forbid(unsafe_code)]

mod signal;

use std::num::NonZeroU32;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput};
use kithara_dsp::{
    deinterleave_channels_into_at, deinterleave_typed_into_at,
    envelope::AttackRelease,
    fade::{self, FadeCurve},
    filter::Fir,
    pcm::{self, BinaryGain, PcmError, Route, Store, Working, routes as pcm_routes},
    routes::{
        add, affine, attack_release, fir_begin_block, fir_magnitude, fir_process,
        multiply_in_place, scale_add, scale_in_place, sub,
    },
};
use kithara_sample::{Sample, SampleSlice};
use kithara_signal::{AudioSpec, FrameCount, Interleaved, InterleavedView};
use num_traits::ToPrimitive;

use crate::signal::{SIZES, tone};

fn vector(c: &mut Criterion) {
    let mut group = c.benchmark_group("vector");
    for size in SIZES {
        group.throughput(Throughput::Elements(
            u64::try_from(size).expect("size fits u64"),
        ));
        let samples = tone(size);
        // Every in-place kernel keeps its buffer finite and away from
        // subnormals over any number of iterations.
        let mut output = tone(size);
        group.bench_with_input(
            BenchmarkId::new("ramp", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter(|| kithara_dsp::ramp(std::hint::black_box(&mut output), 0.0, 1.0));
            },
        );
        group.bench_with_input(
            BenchmarkId::new("div", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter(|| kithara_dsp::div(std::hint::black_box(&mut output), -1.0));
            },
        );
        group.bench_with_input(
            BenchmarkId::new("scale_in_place", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter(|| {
                    let samples: &mut Vec<f32> = std::hint::black_box(&mut output);
                    kithara_dsp::scale_in_place(samples, -1.0)
                });
            },
        );
        group.bench_with_input(
            BenchmarkId::new("affine", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter(|| kithara_dsp::affine(std::hint::black_box(&mut output), 0.5, 0.25));
            },
        );
        group.bench_with_input(
            BenchmarkId::new("sub", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter(|| {
                    kithara_dsp::sub(
                        std::hint::black_box(&mut output),
                        std::hint::black_box(&samples),
                    )
                });
            },
        );
        group.bench_with_input(
            BenchmarkId::new("scale_add", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter(|| {
                    kithara_dsp::scale_add(
                        std::hint::black_box(&samples),
                        0.5,
                        std::hint::black_box(&mut output),
                    )
                });
            },
        );
        group.bench_with_input(
            BenchmarkId::new("mul_add", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter(|| {
                    kithara_dsp::mul_add(
                        std::hint::black_box(&samples),
                        std::hint::black_box(&samples),
                        std::hint::black_box(&mut output),
                    )
                });
            },
        );
        group.bench_with_input(
            BenchmarkId::new("add", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter(|| {
                    kithara_dsp::add(
                        std::hint::black_box(&samples),
                        std::hint::black_box(&mut output),
                    )
                });
            },
        );
    }
    group.finish();
}

fn fade_gains(c: &mut Criterion) {
    let mut group = c.benchmark_group("fade_gains");
    for size in SIZES {
        group.throughput(Throughput::Elements(
            u64::try_from(size).expect("size fits u64"),
        ));
        let mut positions = vec![0.0_f32; size];
        kithara_dsp::ramp(&mut positions, 0.0, 1.0);
        kithara_dsp::div(&mut positions, size.to_f32().expect("size is finite"));
        let mut outgoing = vec![0.0_f32; size];
        let mut incoming = vec![0.0_f32; size];
        for (label, curve) in [
            ("equal_power_3db", FadeCurve::EqualPower3dB),
            ("equal_power_6db", FadeCurve::EqualPower6dB),
            ("square_root", FadeCurve::SquareRoot),
            ("linear", FadeCurve::Linear),
        ] {
            group.bench_with_input(
                BenchmarkId::new("gains", format!("{label}_size_{size}")),
                &size,
                |b, _| {
                    b.iter(|| {
                        fade::gains(
                            curve,
                            std::hint::black_box(&positions),
                            std::hint::black_box(&mut outgoing),
                            std::hint::black_box(&mut incoming),
                        )
                    });
                },
            );
        }
    }
    group.finish();
}

fn render_products(c: &mut Criterion) {
    let mut group = c.benchmark_group("render_products");
    for size in [1, 128, 257, 1023] {
        let samples: Vec<_> = tone(size)
            .into_iter()
            .map(|sample| sample + 0.125)
            .collect();
        let gains = vec![0.7; size];
        group.bench_with_input(
            BenchmarkId::new("scalar_scale", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter_batched_ref(
                    || samples.clone(),
                    |samples| {
                        let gain = std::hint::black_box(0.7);
                        for sample in std::hint::black_box(samples) {
                            *sample *= gain;
                        }
                    },
                    BatchSize::SmallInput,
                );
            },
        );
        group.bench_with_input(
            BenchmarkId::new("scale", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter_batched_ref(
                    || samples.clone(),
                    |samples| {
                        let samples: &mut Vec<f32> = std::hint::black_box(samples);
                        let gain = std::hint::black_box(0.7);
                        kithara_dsp::scale_in_place(samples, gain)
                    },
                    BatchSize::SmallInput,
                );
            },
        );
        group.bench_with_input(
            BenchmarkId::new("scalar_product", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter_batched_ref(
                    || samples.clone(),
                    |samples| {
                        for (sample, gain) in std::hint::black_box(samples)
                            .iter_mut()
                            .zip(std::hint::black_box(&gains))
                        {
                            *sample *= *gain;
                        }
                    },
                    BatchSize::SmallInput,
                );
            },
        );
        group.bench_with_input(
            BenchmarkId::new("product", format!("size_{size}")),
            &size,
            |b, _| {
                b.iter_batched_ref(
                    || samples.clone(),
                    |samples| {
                        let samples: &mut Vec<f32> = std::hint::black_box(samples);
                        let gains: &Vec<f32> = std::hint::black_box(&gains);
                        kithara_dsp::multiply_in_place(samples, gains)
                    },
                    BatchSize::SmallInput,
                );
            },
        );
    }
    group.finish();
}

fn detector(c: &mut Criterion) {
    let mut group = c.benchmark_group("fir_history");
    group.sample_size(20);
    for frames in [128, 256, 257, 600] {
        for (label, amplitude) in [("quiet", 0.125), ("overloaded", 2.0)] {
            let input: Vec<f32> = tone(frames)
                .into_iter()
                .map(|sample| sample * amplitude)
                .collect();
            let detector = Fir::<17, 7, 1, 9>::new([[0.125; 17]; 7]);
            let mut output = vec![0.0; frames];
            group.bench_function(BenchmarkId::new(label, format!("size_{frames}")), |b| {
                b.iter_batched_ref(
                    || (detector.clone(), input.clone()),
                    |(detector, input)| {
                        detector.begin_block(&[input.as_mut_slice()], 0.98);
                        detector.process(
                            0,
                            std::hint::black_box(input.as_slice()),
                            std::hint::black_box(input.as_slice()),
                            std::hint::black_box(output.as_mut_slice()),
                        );
                        std::hint::black_box(&output);
                    },
                    BatchSize::SmallInput,
                );
            });
        }
    }
    group.finish();
}

fn envelope(c: &mut Criterion) {
    let mut group = c.benchmark_group("attack_release");
    group.sample_size(20);
    for frames in [128, 256, 257, 600] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("frame count fits u64"),
        ));
        let envelope = AttackRelease::new(0.999_583_4);
        let targets: Vec<f32> = [1.0, 0.25, 0.8, 0.99]
            .into_iter()
            .cycle()
            .take(frames)
            .collect();
        group.bench_function(BenchmarkId::new("process", format!("size_{frames}")), |b| {
            b.iter_batched_ref(
                || (envelope.clone(), targets.clone()),
                |(envelope, targets)| {
                    envelope.process(std::hint::black_box(targets.as_mut_slice()));
                    std::hint::black_box(targets.as_slice());
                },
                BatchSize::SmallInput,
            );
        });
        for (name, kernel) in attack_release::routes() {
            group.bench_function(
                BenchmarkId::new("route", format!("{name}_size_{frames}")),
                |b| {
                    b.iter_batched_ref(
                        || (1.0_f32, targets.clone()),
                        |(gain, targets)| {
                            kernel(
                                std::hint::black_box(0.999_583_4),
                                std::hint::black_box(gain),
                                std::hint::black_box(targets.as_mut_slice()),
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

fn routed_vector_fade(c: &mut Criterion) {
    let mut group = c.benchmark_group("routes/vector_fade");
    for size in [128_usize, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(size).expect("size fits u64"),
        ));
        let samples = tone(size);
        let gains = vec![0.7_f32; size];
        for (name, kernel) in scale_in_place::routes() {
            group.bench_function(
                BenchmarkId::new("scale_in_place", format!("{name}_{size}")),
                |b| {
                    b.iter_batched_ref(
                        || samples.clone(),
                        |out| kernel(std::hint::black_box(out), 0.7),
                        BatchSize::SmallInput,
                    );
                },
            );
        }
        for (name, kernel) in affine::routes() {
            group.bench_function(BenchmarkId::new("affine", format!("{name}_{size}")), |b| {
                b.iter_batched_ref(
                    || samples.clone(),
                    |out| kernel(std::hint::black_box(out), 0.5, 0.25),
                    BatchSize::SmallInput,
                );
            });
        }
        for (name, kernel) in sub::routes() {
            group.bench_function(BenchmarkId::new("sub", format!("{name}_{size}")), |b| {
                b.iter_batched_ref(
                    || samples.clone(),
                    |out| kernel(std::hint::black_box(out), std::hint::black_box(&samples)),
                    BatchSize::SmallInput,
                );
            });
        }
        for (name, kernel) in scale_add::routes() {
            group.bench_function(
                BenchmarkId::new("scale_add", format!("{name}_{size}")),
                |b| {
                    b.iter_batched_ref(
                        || samples.clone(),
                        |out| {
                            kernel(
                                std::hint::black_box(&samples),
                                0.5,
                                std::hint::black_box(out),
                            )
                        },
                        BatchSize::SmallInput,
                    );
                },
            );
        }
        for (name, kernel) in add::routes() {
            group.bench_function(BenchmarkId::new("add", format!("{name}_{size}")), |b| {
                b.iter_batched_ref(
                    || samples.clone(),
                    |out| kernel(std::hint::black_box(&samples), std::hint::black_box(out)),
                    BatchSize::SmallInput,
                );
            });
        }
        for (name, kernel) in multiply_in_place::routes() {
            group.bench_function(
                BenchmarkId::new("multiply_in_place", format!("{name}_{size}")),
                |b| {
                    b.iter_batched_ref(
                        || samples.clone(),
                        |out| kernel(std::hint::black_box(out), std::hint::black_box(&gains)),
                        BatchSize::SmallInput,
                    );
                },
            );
        }
        let mut outgoing = vec![0.0_f32; size];
        let mut incoming = vec![0.0_f32; size];
        for (name, kernel) in kithara_dsp::routes::fade_gains::routes() {
            group.bench_function(
                BenchmarkId::new("fade_gains", format!("{name}_{size}")),
                |b| {
                    b.iter(|| {
                        kernel(
                            FadeCurve::Linear,
                            std::hint::black_box(&gains),
                            std::hint::black_box(&mut outgoing),
                            std::hint::black_box(&mut incoming),
                        )
                    });
                },
            );
        }
        let detector = Fir::<17, 7, 1, 9>::new([[0.125; 17]; 7]);
        let mut peaks = vec![0.0_f32; size];
        for (name, kernel) in fir_begin_block::routes() {
            group.bench_function(
                BenchmarkId::new("fir_begin_block", format!("{name}_{size}")),
                |b| {
                    b.iter_batched_ref(
                        || (detector.clone(), samples.clone()),
                        |(d, raw)| kernel(d, &[raw.as_mut_slice()], 0.98),
                        BatchSize::SmallInput,
                    );
                },
            );
        }
        for (name, kernel) in fir_process::routes() {
            group.bench_function(
                BenchmarkId::new("fir_process", format!("{name}_{size}")),
                |b| {
                    b.iter_batched_ref(
                        || detector.clone(),
                        |d| {
                            kernel(
                                d,
                                0,
                                std::hint::black_box(&samples),
                                std::hint::black_box(&samples),
                                std::hint::black_box(&mut peaks),
                            )
                        },
                        BatchSize::SmallInput,
                    );
                },
            );
        }
        for (name, kernel) in fir_magnitude::routes() {
            group.bench_function(
                BenchmarkId::new("fir_magnitude", format!("{name}_{size}")),
                |b| {
                    b.iter_batched_ref(
                        || detector.clone(),
                        |d| {
                            kernel(
                                d,
                                0,
                                std::hint::black_box(&samples),
                                std::hint::black_box(&samples),
                                std::hint::black_box(&mut peaks),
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

fn dyadic_f32(len: usize) -> Vec<f32> {
    (0..len)
        .map(|i| (f32::from(u8::try_from(i % 17).unwrap_or(0)) - 8.0) / 16.0)
        .collect()
}

fn even_i16(len: usize) -> Vec<i16> {
    (0..len)
        .map(|i| (i16::try_from(i % 32).unwrap_or(0) - 16) * 2)
        .collect()
}

fn typed_vector_gain(c: &mut Criterion) {
    let scale = |samples: &mut [Sample<f32>]| {
        pcm::scale_in_place(samples, -1.0, Store::Checked).expect("finite gain")
    };
    let mut group = c.benchmark_group("typed_gain");
    for size in [128_usize, 513] {
        let mut float = tone(size);
        let mut typed: Vec<_> = float
            .iter()
            .map(|&code| Sample::<f32>::new(code).expect("finite tone"))
            .collect();
        kithara_dsp::scale_in_place(&mut float, -1.0);
        scale(&mut typed);
        for (reference, sample) in float.iter().zip(&typed) {
            assert_eq!(reference.to_bits(), sample.get().to_bits());
        }
        group.throughput(Throughput::Elements(u64::try_from(size).expect("size")));
        group.bench_function(BenchmarkId::new("f32_float_entry", size), |b| {
            b.iter(|| kithara_dsp::scale_in_place(std::hint::black_box(&mut float), -1.0));
        });
        group.bench_function(BenchmarkId::new("f32_typed_entry", size), |b| {
            b.iter(|| scale(std::hint::black_box(&mut typed)));
        });
        bench_typed_routes(&mut group, size);
        bench_typed_layout_pair(&mut group, size);
    }
    group.finish();
}

fn bench_typed_routes(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    size: usize,
) {
    let raw_f32 = dyadic_f32(size);
    let src_f32: Vec<_> = raw_f32
        .iter()
        .map(|&v| Sample::<f32>::new(v).expect("dyadic"))
        .collect();
    let mut expected_add = raw_f32.clone();
    kithara_dsp::scale_add(&raw_f32, 0.5, &mut expected_add);
    group.bench_function(BenchmarkId::new("f32_float_scale_add", size), |b| {
        b.iter_batched_ref(
            || raw_f32.clone(),
            |acc| {
                kithara_dsp::scale_add(
                    std::hint::black_box(&raw_f32),
                    0.5,
                    std::hint::black_box(acc),
                );
            },
            BatchSize::SmallInput,
        );
    });
    for route in [Route::Scalar, Route::Simd, Route::Default] {
        let mut probe = src_f32.clone();
        let result = pcm_routes::scale_add(&src_f32, 0.5, &mut probe, Store::Checked, route);
        if matches!(result, Err(PcmError::SimdUnavailable)) {
            assert_eq!(route, Route::Simd);
            continue;
        }
        let (_, meta) = result.expect("scale_add route");
        assert_eq!(meta.working, Working::F32);
        for (actual, reference) in probe.iter().zip(&expected_add) {
            assert_eq!(actual.get().to_bits(), reference.to_bits());
        }
        let label = format!("f32_typed_scale_add_{route:?}_{}", meta.target);
        group.bench_function(BenchmarkId::new(label, size), |b| {
            b.iter_batched_ref(
                || src_f32.clone(),
                |acc| {
                    pcm_routes::scale_add(
                        std::hint::black_box(&src_f32),
                        0.5,
                        std::hint::black_box(acc),
                        Store::Checked,
                        route,
                    )
                    .expect("scale_add");
                },
                BatchSize::SmallInput,
            );
        });
    }
    let half = BinaryGain::try_new(1, 1).expect("half");
    let raw_i16 = even_i16(size);
    let src_i16: Vec<_> = raw_i16
        .iter()
        .map(|&v| Sample::<i16>::new(v).expect("even i16"))
        .collect();
    let src_u16: Vec<_> = raw_i16
        .iter()
        .map(|&v| Sample::<u16>::new(32_768_u16.wrapping_add_signed(v)).expect("even u16"))
        .collect();
    let src_f64: Vec<_> = raw_f32
        .iter()
        .map(|&v| Sample::<f64>::new(f64::from(v)).expect("dyadic f64"))
        .collect();
    for route in [Route::Scalar, Route::Simd, Route::Default] {
        bench_typed_scale_route(group, "i16", size, &src_i16, half, Working::I128, route);
        bench_typed_scale_route(group, "u16", size, &src_u16, half, Working::I128, route);
        bench_typed_scale_route(group, "f64", size, &src_f64, 0.5, Working::F64, route);
    }
}

fn bench_typed_scale_route<T: pcm::Kernel>(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    name: &str,
    size: usize,
    input: &[Sample<T>],
    gain: T::Gain,
    working: Working,
    route: Route,
) {
    let mut probe = input.to_vec();
    let result = pcm_routes::scale_in_place(&mut probe, gain, Store::Checked, route);
    if matches!(result, Err(PcmError::SimdUnavailable)) {
        assert_eq!(route, Route::Simd);
        return;
    }
    let (count, meta) = result.expect("available route");
    assert_eq!((count, meta.working), (size, working));
    let label = format!("{name}_typed_gain_{route:?}_{}", meta.target);
    group.bench_function(BenchmarkId::new(label, size), |b| {
        b.iter_batched_ref(
            || input.to_vec(),
            |buf| {
                pcm_routes::scale_in_place(std::hint::black_box(buf), gain, Store::Checked, route)
                    .expect("scale");
            },
            BatchSize::SmallInput,
        );
    });
}

fn bench_typed_layout_pair(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    frames: usize,
) {
    let spec = AudioSpec::stereo(NonZeroU32::MIN);
    let raw = dyadic_f32(frames * 2);
    let typed: Vec<_> = raw
        .iter()
        .map(|&v| Sample::<f32>::new(v).expect("dyadic"))
        .collect();
    let raw_view = InterleavedView::new(&raw, spec, FrameCount::new(frames)).expect("raw stereo");
    let typed_slice = SampleSlice::try_from_samples(&typed).expect("typed samples");
    let typed_view =
        Interleaved::new(typed_slice, spec, FrameCount::new(frames)).expect("typed stereo");
    let mut raw_planes = [vec![0.0_f32; frames], vec![0.0_f32; frames]];
    let mut typed_planes = [
        vec![Sample::<f32>::new(0.0).expect("zero"); frames],
        vec![Sample::<f32>::new(0.0).expect("zero"); frames],
    ];
    {
        let [l, r] = &mut raw_planes;
        deinterleave_channels_into_at(raw_view, &mut [l.as_mut_slice(), r.as_mut_slice()], 0)
            .expect("raw split");
    }
    {
        let [l, r] = &mut typed_planes;
        deinterleave_typed_into_at(typed_view, &mut [l.as_mut_slice(), r.as_mut_slice()], 0)
            .expect("typed split");
    }
    for (raw_ch, typed_ch) in raw_planes.iter().zip(&typed_planes) {
        assert!(
            raw_ch
                .iter()
                .zip(typed_ch)
                .all(|(a, b)| a.to_bits() == b.get().to_bits())
        );
    }
    group.bench_function(BenchmarkId::new("f32_float_split", frames), |b| {
        b.iter(|| {
            let [l, r] = &mut raw_planes;
            deinterleave_channels_into_at(
                std::hint::black_box(raw_view),
                &mut [l.as_mut_slice(), r.as_mut_slice()],
                0,
            )
            .expect("raw split");
            std::hint::black_box(&raw_planes);
        });
    });
    group.bench_function(BenchmarkId::new("f32_typed_split", frames), |b| {
        b.iter(|| {
            let [l, r] = &mut typed_planes;
            deinterleave_typed_into_at(
                std::hint::black_box(typed_view),
                &mut [l.as_mut_slice(), r.as_mut_slice()],
                0,
            )
            .expect("typed split");
            std::hint::black_box(&typed_planes);
        });
    });
}

fn criterion_benchmarks(c: &mut Criterion) {
    vector(c);
    fade_gains(c);
    render_products(c);
    detector(c);
    envelope(c);
    routed_vector_fade(c);
    typed_vector_gain(c);
}

struct VectorPrepared {
    samples: Vec<f32>,
    output: Vec<f32>,
}

fn vector_prepare(size: usize) -> VectorPrepared {
    VectorPrepared {
        samples: tone(size),
        output: tone(size),
    }
}

#[metabench::benchmark(VECTOR_RAMP, "vector", "ramp", gungraun_setup = vector_prepare)]
#[bench::size_64(64_usize)]
#[bench::size_128(128_usize)]
#[bench::size_256(256_usize)]
#[bench::size_512(512_usize)]
#[bench::size_1024(1024_usize)]
#[bench::size_4096(4096_usize)]
fn native_ramp(mut prepared: VectorPrepared) -> VectorPrepared {
    kithara_dsp::ramp(std::hint::black_box(&mut prepared.output), 0.0, 1.0);
    prepared
}

#[metabench::benchmark(VECTOR_DIV, "vector", "div", gungraun_setup = vector_prepare)]
#[bench::size_64(64_usize)]
#[bench::size_128(128_usize)]
#[bench::size_256(256_usize)]
#[bench::size_512(512_usize)]
#[bench::size_1024(1024_usize)]
#[bench::size_4096(4096_usize)]
fn native_div(mut prepared: VectorPrepared) -> VectorPrepared {
    kithara_dsp::div(std::hint::black_box(&mut prepared.output), -1.0);
    prepared
}

#[metabench::benchmark(VECTOR_SCALE_IN_PLACE, "vector", "scale_in_place", gungraun_setup = vector_prepare)]
#[bench::size_64(64_usize)]
#[bench::size_128(128_usize)]
#[bench::size_256(256_usize)]
#[bench::size_512(512_usize)]
#[bench::size_1024(1024_usize)]
#[bench::size_4096(4096_usize)]
fn native_scale_in_place(mut prepared: VectorPrepared) -> VectorPrepared {
    kithara_dsp::scale_in_place(std::hint::black_box(&mut prepared.output), -1.0);
    prepared
}

#[metabench::benchmark(VECTOR_AFFINE, "vector", "affine", gungraun_setup = vector_prepare)]
#[bench::size_64(64_usize)]
#[bench::size_128(128_usize)]
#[bench::size_256(256_usize)]
#[bench::size_512(512_usize)]
#[bench::size_1024(1024_usize)]
#[bench::size_4096(4096_usize)]
fn native_affine(mut prepared: VectorPrepared) -> VectorPrepared {
    kithara_dsp::affine(std::hint::black_box(&mut prepared.output), 0.5, 0.25);
    prepared
}

#[metabench::benchmark(VECTOR_SUB, "vector", "sub", gungraun_setup = vector_prepare)]
#[bench::size_64(64_usize)]
#[bench::size_128(128_usize)]
#[bench::size_256(256_usize)]
#[bench::size_512(512_usize)]
#[bench::size_1024(1024_usize)]
#[bench::size_4096(4096_usize)]
fn native_sub(mut prepared: VectorPrepared) -> VectorPrepared {
    kithara_dsp::sub(
        std::hint::black_box(&mut prepared.output),
        std::hint::black_box(&prepared.samples),
    );
    prepared
}

#[metabench::benchmark(VECTOR_SCALE_ADD, "vector", "scale_add", gungraun_setup = vector_prepare)]
#[bench::size_64(64_usize)]
#[bench::size_128(128_usize)]
#[bench::size_256(256_usize)]
#[bench::size_512(512_usize)]
#[bench::size_1024(1024_usize)]
#[bench::size_4096(4096_usize)]
fn native_scale_add(mut prepared: VectorPrepared) -> VectorPrepared {
    kithara_dsp::scale_add(
        std::hint::black_box(&prepared.samples),
        0.5,
        std::hint::black_box(&mut prepared.output),
    );
    prepared
}

#[metabench::benchmark(VECTOR_MUL_ADD, "vector", "mul_add", gungraun_setup = vector_prepare)]
#[bench::size_64(64_usize)]
#[bench::size_128(128_usize)]
#[bench::size_256(256_usize)]
#[bench::size_512(512_usize)]
#[bench::size_1024(1024_usize)]
#[bench::size_4096(4096_usize)]
fn native_mul_add(mut prepared: VectorPrepared) -> VectorPrepared {
    kithara_dsp::mul_add(
        std::hint::black_box(&prepared.samples),
        std::hint::black_box(&prepared.samples),
        std::hint::black_box(&mut prepared.output),
    );
    prepared
}

#[metabench::benchmark(VECTOR_ADD, "vector", "add", gungraun_setup = vector_prepare)]
#[bench::size_64(64_usize)]
#[bench::size_128(128_usize)]
#[bench::size_256(256_usize)]
#[bench::size_512(512_usize)]
#[bench::size_1024(1024_usize)]
#[bench::size_4096(4096_usize)]
fn native_add(mut prepared: VectorPrepared) -> VectorPrepared {
    kithara_dsp::add(
        std::hint::black_box(&prepared.samples),
        std::hint::black_box(&mut prepared.output),
    );
    prepared
}

struct FadePrepared {
    curve: FadeCurve,
    positions: Vec<f32>,
    outgoing: Vec<f32>,
    incoming: Vec<f32>,
}

fn fade_prepare(index: usize) -> FadePrepared {
    let size = SIZES[index % SIZES.len()];
    let curve = [
        FadeCurve::EqualPower3dB,
        FadeCurve::EqualPower6dB,
        FadeCurve::SquareRoot,
        FadeCurve::Linear,
    ][index / SIZES.len()];
    let mut positions = vec![0.0_f32; size];
    kithara_dsp::ramp(&mut positions, 0.0, 1.0);
    kithara_dsp::div(&mut positions, size.to_f32().expect("size is finite"));
    FadePrepared {
        curve,
        positions,
        outgoing: vec![0.0; size],
        incoming: vec![0.0; size],
    }
}

#[metabench::benchmark(FADE_GAINS, "fade_gains", "gains", gungraun_setup = fade_prepare)]
#[bench::equal_power_3db_size_64(0_usize)]
#[bench::equal_power_3db_size_128(1_usize)]
#[bench::equal_power_3db_size_256(2_usize)]
#[bench::equal_power_3db_size_512(3_usize)]
#[bench::equal_power_3db_size_1024(4_usize)]
#[bench::equal_power_3db_size_4096(5_usize)]
#[bench::equal_power_6db_size_64(6_usize)]
#[bench::equal_power_6db_size_128(7_usize)]
#[bench::equal_power_6db_size_256(8_usize)]
#[bench::equal_power_6db_size_512(9_usize)]
#[bench::equal_power_6db_size_1024(10_usize)]
#[bench::equal_power_6db_size_4096(11_usize)]
#[bench::square_root_size_64(12_usize)]
#[bench::square_root_size_128(13_usize)]
#[bench::square_root_size_256(14_usize)]
#[bench::square_root_size_512(15_usize)]
#[bench::square_root_size_1024(16_usize)]
#[bench::square_root_size_4096(17_usize)]
#[bench::linear_size_64(18_usize)]
#[bench::linear_size_128(19_usize)]
#[bench::linear_size_256(20_usize)]
#[bench::linear_size_512(21_usize)]
#[bench::linear_size_1024(22_usize)]
#[bench::linear_size_4096(23_usize)]
fn native_fade_gains(mut prepared: FadePrepared) -> FadePrepared {
    fade::gains(
        prepared.curve,
        std::hint::black_box(&prepared.positions),
        std::hint::black_box(&mut prepared.outgoing),
        std::hint::black_box(&mut prepared.incoming),
    );
    prepared
}

struct ProductPrepared {
    samples: Vec<f32>,
    gains: Vec<f32>,
}

fn product_prepare(size: usize) -> ProductPrepared {
    let samples = tone(size)
        .into_iter()
        .map(|sample| sample + 0.125)
        .collect();
    ProductPrepared {
        samples,
        gains: vec![0.7; size],
    }
}

#[metabench::benchmark(PRODUCT_SCALAR_SCALE, "render_products", "scalar_scale", gungraun_setup = product_prepare)]
#[bench::size_1(1_usize)]
#[bench::size_128(128_usize)]
#[bench::size_257(257_usize)]
#[bench::size_1023(1023_usize)]
fn native_scalar_scale(mut prepared: ProductPrepared) -> ProductPrepared {
    for sample in std::hint::black_box(&mut prepared.samples) {
        *sample *= 0.7;
    }
    prepared
}

#[metabench::benchmark(PRODUCT_SCALE, "render_products", "scale", gungraun_setup = product_prepare)]
#[bench::size_1(1_usize)]
#[bench::size_128(128_usize)]
#[bench::size_257(257_usize)]
#[bench::size_1023(1023_usize)]
fn native_scale(mut prepared: ProductPrepared) -> ProductPrepared {
    kithara_dsp::scale_in_place(std::hint::black_box(&mut prepared.samples), 0.7);
    prepared
}

#[metabench::benchmark(PRODUCT_SCALAR_PRODUCT, "render_products", "scalar_product", gungraun_setup = product_prepare)]
#[bench::size_1(1_usize)]
#[bench::size_128(128_usize)]
#[bench::size_257(257_usize)]
#[bench::size_1023(1023_usize)]
fn native_scalar_product(mut prepared: ProductPrepared) -> ProductPrepared {
    for (sample, gain) in std::hint::black_box(&mut prepared.samples)
        .iter_mut()
        .zip(std::hint::black_box(&prepared.gains))
    {
        *sample *= *gain;
    }
    prepared
}

#[metabench::benchmark(PRODUCT_PRODUCT, "render_products", "product", gungraun_setup = product_prepare)]
#[bench::size_1(1_usize)]
#[bench::size_128(128_usize)]
#[bench::size_257(257_usize)]
#[bench::size_1023(1023_usize)]
fn native_product(mut prepared: ProductPrepared) -> ProductPrepared {
    kithara_dsp::multiply_in_place(
        std::hint::black_box(&mut prepared.samples),
        std::hint::black_box(&prepared.gains),
    );
    prepared
}

struct DetectorPrepared {
    detector: Fir<17, 7, 1, 9>,
    input: Vec<f32>,
    output: Vec<f32>,
}

fn detector_prepare(index: usize) -> DetectorPrepared {
    let frames = [128_usize, 256, 257, 600][index % 4];
    let amplitude = if index < 4 { 0.125 } else { 2.0 };
    let input = tone(frames)
        .into_iter()
        .map(|sample| sample * amplitude)
        .collect();
    DetectorPrepared {
        detector: Fir::<17, 7, 1, 9>::new([[0.125; 17]; 7]),
        input,
        output: vec![0.0; frames],
    }
}

fn detector_action(mut prepared: DetectorPrepared) -> DetectorPrepared {
    prepared
        .detector
        .begin_block(&[prepared.input.as_mut_slice()], 0.98);
    prepared.detector.process(
        0,
        std::hint::black_box(prepared.input.as_slice()),
        std::hint::black_box(prepared.input.as_slice()),
        std::hint::black_box(prepared.output.as_mut_slice()),
    );
    std::hint::black_box(&prepared.output);
    prepared
}

#[metabench::benchmark(DETECTOR_QUIET, "fir_history", "quiet", gungraun_setup = detector_prepare)]
#[bench::size_128(0_usize)]
#[bench::size_256(1_usize)]
#[bench::size_257(2_usize)]
#[bench::size_600(3_usize)]
fn native_detector_quiet(prepared: DetectorPrepared) -> DetectorPrepared {
    detector_action(prepared)
}

#[metabench::benchmark(DETECTOR_OVERLOADED, "fir_history", "overloaded", gungraun_setup = detector_prepare)]
#[bench::size_128(4_usize)]
#[bench::size_256(5_usize)]
#[bench::size_257(6_usize)]
#[bench::size_600(7_usize)]
fn native_detector_overloaded(prepared: DetectorPrepared) -> DetectorPrepared {
    detector_action(prepared)
}

struct EnvelopePrepared {
    envelope: AttackRelease,
    targets: Vec<f32>,
}

fn envelope_prepare(frames: usize) -> EnvelopePrepared {
    EnvelopePrepared {
        envelope: AttackRelease::new(0.999_583_4),
        targets: [1.0, 0.25, 0.8, 0.99]
            .into_iter()
            .cycle()
            .take(frames)
            .collect(),
    }
}

#[metabench::benchmark(ENVELOPE_PROCESS, "attack_release", "process", gungraun_setup = envelope_prepare)]
#[bench::size_128(128_usize)]
#[bench::size_256(256_usize)]
#[bench::size_257(257_usize)]
#[bench::size_600(600_usize)]
fn native_envelope(mut prepared: EnvelopePrepared) -> EnvelopePrepared {
    prepared
        .envelope
        .process(std::hint::black_box(prepared.targets.as_mut_slice()));
    std::hint::black_box(prepared.targets.as_slice());
    prepared
}

#[derive(Clone, Copy)]
enum TypedGainCase {
    F32FloatEntry,
    F32TypedDefault,
    F32FloatScaleAdd,
    F32TypedScaleAddDefault,
    F64TypedDefault,
    I16TypedDefault,
    U16TypedDefault,
    F32FloatSplit,
    F32TypedSplit,
}

enum TypedGainPrepared {
    F32FloatEntry(Vec<f32>),
    F32TypedDefault(Vec<Sample<f32>>),
    F32FloatScaleAdd {
        acc: Vec<f32>,
        src: Vec<f32>,
    },
    F32TypedScaleAddDefault {
        acc: Vec<Sample<f32>>,
        src: Vec<Sample<f32>>,
    },
    F64TypedDefault(Vec<Sample<f64>>),
    I16TypedDefault(Vec<Sample<i16>>),
    U16TypedDefault(Vec<Sample<u16>>),
    F32FloatSplit {
        input: Vec<f32>,
        spec: AudioSpec,
        frames: usize,
        planes: [Vec<f32>; 2],
    },
    F32TypedSplit {
        input: Vec<Sample<f32>>,
        spec: AudioSpec,
        frames: usize,
        planes: [Vec<Sample<f32>>; 2],
    },
}

fn prepare_typed_gain(size: usize, case: TypedGainCase) -> TypedGainPrepared {
    let spec = AudioSpec::stereo(NonZeroU32::MIN);
    match case {
        TypedGainCase::F32FloatEntry => TypedGainPrepared::F32FloatEntry(dyadic_f32(size)),
        TypedGainCase::F32TypedDefault => TypedGainPrepared::F32TypedDefault(
            dyadic_f32(size)
                .into_iter()
                .map(|v| Sample::<f32>::new(v).expect("dyadic"))
                .collect(),
        ),
        TypedGainCase::F32FloatScaleAdd => {
            let src = dyadic_f32(size);
            TypedGainPrepared::F32FloatScaleAdd {
                acc: src.clone(),
                src,
            }
        }
        TypedGainCase::F32TypedScaleAddDefault => {
            let src: Vec<_> = dyadic_f32(size)
                .into_iter()
                .map(|v| Sample::<f32>::new(v).expect("dyadic"))
                .collect();
            TypedGainPrepared::F32TypedScaleAddDefault {
                acc: src.clone(),
                src,
            }
        }
        TypedGainCase::F64TypedDefault => TypedGainPrepared::F64TypedDefault(
            dyadic_f32(size)
                .into_iter()
                .map(|v| Sample::<f64>::new(f64::from(v)).expect("dyadic f64"))
                .collect(),
        ),
        TypedGainCase::I16TypedDefault => TypedGainPrepared::I16TypedDefault(
            even_i16(size)
                .into_iter()
                .map(|v| Sample::<i16>::new(v).expect("even i16"))
                .collect(),
        ),
        TypedGainCase::U16TypedDefault => TypedGainPrepared::U16TypedDefault(
            even_i16(size)
                .into_iter()
                .map(|v| Sample::<u16>::new(32_768_u16.wrapping_add_signed(v)).expect("even u16"))
                .collect(),
        ),
        TypedGainCase::F32FloatSplit => TypedGainPrepared::F32FloatSplit {
            input: dyadic_f32(size * 2),
            spec,
            frames: size,
            planes: [vec![0.0; size], vec![0.0; size]],
        },
        TypedGainCase::F32TypedSplit => TypedGainPrepared::F32TypedSplit {
            input: dyadic_f32(size * 2)
                .into_iter()
                .map(|v| Sample::<f32>::new(v).expect("dyadic"))
                .collect(),
            spec,
            frames: size,
            planes: [
                vec![Sample::<f32>::new(0.0).expect("zero"); size],
                vec![Sample::<f32>::new(0.0).expect("zero"); size],
            ],
        },
    }
}

#[metabench::benchmark(TYPED_VECTOR_GAIN, "typed_gain", "case", gungraun_setup = prepare_typed_gain)]
#[bench::f32_float_entry_128(args = (128_usize, TypedGainCase::F32FloatEntry))]
#[bench::f32_typed_default_128(args = (128_usize, TypedGainCase::F32TypedDefault))]
#[bench::f32_float_scale_add_128(args = (128_usize, TypedGainCase::F32FloatScaleAdd))]
#[bench::f32_typed_scale_add_default_128(args = (128_usize, TypedGainCase::F32TypedScaleAddDefault))]
#[bench::f64_typed_default_128(args = (128_usize, TypedGainCase::F64TypedDefault))]
#[bench::i16_typed_default_128(args = (128_usize, TypedGainCase::I16TypedDefault))]
#[bench::u16_typed_default_128(args = (128_usize, TypedGainCase::U16TypedDefault))]
#[bench::f32_float_split_128(args = (128_usize, TypedGainCase::F32FloatSplit))]
#[bench::f32_typed_split_128(args = (128_usize, TypedGainCase::F32TypedSplit))]
#[bench::f32_float_entry_513(args = (513_usize, TypedGainCase::F32FloatEntry))]
#[bench::f32_typed_default_513(args = (513_usize, TypedGainCase::F32TypedDefault))]
#[bench::f32_float_scale_add_513(args = (513_usize, TypedGainCase::F32FloatScaleAdd))]
#[bench::f32_typed_scale_add_default_513(args = (513_usize, TypedGainCase::F32TypedScaleAddDefault))]
#[bench::f64_typed_default_513(args = (513_usize, TypedGainCase::F64TypedDefault))]
#[bench::i16_typed_default_513(args = (513_usize, TypedGainCase::I16TypedDefault))]
#[bench::u16_typed_default_513(args = (513_usize, TypedGainCase::U16TypedDefault))]
#[bench::f32_float_split_513(args = (513_usize, TypedGainCase::F32FloatSplit))]
#[bench::f32_typed_split_513(args = (513_usize, TypedGainCase::F32TypedSplit))]
fn native_typed_gain(mut prepared: TypedGainPrepared) -> TypedGainPrepared {
    let half = BinaryGain::try_new(1, 1).expect("half");
    match &mut prepared {
        TypedGainPrepared::F32FloatEntry(samples) => {
            std::hint::black_box(kithara_dsp::scale_in_place(
                std::hint::black_box(samples),
                -1.0,
            ));
        }
        TypedGainPrepared::F32TypedDefault(samples) => {
            std::hint::black_box(
                pcm::scale_in_place(std::hint::black_box(samples), -1.0, Store::Checked)
                    .expect("scale"),
            );
        }
        TypedGainPrepared::F32FloatScaleAdd { acc, src } => {
            std::hint::black_box(kithara_dsp::scale_add(
                std::hint::black_box(src),
                0.5,
                std::hint::black_box(acc),
            ));
        }
        TypedGainPrepared::F32TypedScaleAddDefault { acc, src } => {
            std::hint::black_box(
                pcm::scale_add(
                    std::hint::black_box(src),
                    0.5,
                    std::hint::black_box(acc),
                    Store::Checked,
                )
                .expect("scale_add"),
            );
        }
        TypedGainPrepared::F64TypedDefault(samples) => {
            std::hint::black_box(
                pcm::scale_in_place(std::hint::black_box(samples), 0.5, Store::Checked)
                    .expect("scale"),
            );
        }
        TypedGainPrepared::I16TypedDefault(samples) => {
            std::hint::black_box(
                pcm::scale_in_place(std::hint::black_box(samples), half, Store::Checked)
                    .expect("scale"),
            );
        }
        TypedGainPrepared::U16TypedDefault(samples) => {
            std::hint::black_box(
                pcm::scale_in_place(std::hint::black_box(samples), half, Store::Checked)
                    .expect("scale"),
            );
        }
        TypedGainPrepared::F32FloatSplit {
            input,
            spec,
            frames,
            planes,
        } => {
            let view =
                InterleavedView::new(input, *spec, FrameCount::new(*frames)).expect("raw stereo");
            let [l, r] = planes;
            deinterleave_channels_into_at(
                std::hint::black_box(view),
                &mut [l.as_mut_slice(), r.as_mut_slice()],
                0,
            )
            .expect("raw split");
            std::hint::black_box(planes);
        }
        TypedGainPrepared::F32TypedSplit {
            input,
            spec,
            frames,
            planes,
        } => {
            let slice = SampleSlice::try_from_samples(input).expect("typed samples");
            let view =
                Interleaved::new(slice, *spec, FrameCount::new(*frames)).expect("typed stereo");
            let [l, r] = planes;
            deinterleave_typed_into_at(
                std::hint::black_box(view),
                &mut [l.as_mut_slice(), r.as_mut_slice()],
                0,
            )
            .expect("typed split");
            std::hint::black_box(planes);
        }
    }
    prepared
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [
        VECTOR_RAMP,
        VECTOR_DIV,
        VECTOR_SCALE_IN_PLACE,
        VECTOR_AFFINE,
        VECTOR_SUB,
        VECTOR_SCALE_ADD,
        VECTOR_MUL_ADD,
        VECTOR_ADD,
        FADE_GAINS,
        PRODUCT_SCALAR_SCALE,
        PRODUCT_SCALE,
        PRODUCT_SCALAR_PRODUCT,
        PRODUCT_PRODUCT,
        DETECTOR_QUIET,
        DETECTOR_OVERLOADED,
        ENVELOPE_PROCESS,
        TYPED_VECTOR_GAIN,
    ],
    allocator = std::alloc::System,
);
