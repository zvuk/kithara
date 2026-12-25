#![forbid(unsafe_code)]

use std::num::NonZeroUsize;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput};
use kithara_dsp::{
    filter::{Biquad, Coefficients, Hertz, Type, TypedFilter},
    pcm::Store,
    routes::biquad_window,
};
use kithara_sample::Sample;
use num_traits::ToPrimitive;

use self::consts::{PLANES, SECTIONS};

mod consts {
    use std::num::NonZeroUsize;
    pub(super) const PLANES: NonZeroUsize = NonZeroUsize::MIN.saturating_add(7);
    pub(super) const SECTIONS: NonZeroUsize = NonZeroUsize::MIN.saturating_add(1);
}

fn design(plane: usize) -> Coefficients<f64> {
    let (kind, cutoff) = [
        (Type::LowPass, 155.0),
        (Type::HighPass, 155.0),
        (Type::HighPass, 1_040.0),
        (Type::HighPass, 6_950.0),
    ][plane % 4];
    Coefficients::from_params(
        kind,
        Hertz::from_hz(44_100.0).expect("positive rate"),
        Hertz::from_hz(cutoff).expect("positive cutoff"),
        std::f64::consts::FRAC_1_SQRT_2,
    )
    .expect("valid band design")
}

fn filters() -> (Biquad, Vec<Biquad>) {
    let mut together = Biquad::new(PLANES, SECTIONS).expect("eight planes");
    let individual = (0..PLANES.get())
        .map(|plane| {
            let mut single = Biquad::new(NonZeroUsize::MIN, SECTIONS).expect("one plane");
            for section in 0..SECTIONS.get() {
                let coefficients = design(plane);
                single.retune(section, coefficients).expect("valid section");
                together
                    .retune_plane(plane, section, coefficients)
                    .expect("valid plane");
            }
            single
        })
        .collect();
    (together, individual)
}

struct Prepared {
    together: Biquad,
    individual: Vec<Biquad>,
    template: Vec<Vec<f32>>,
    planes: Vec<Vec<f32>>,
}

fn plane_tone(frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|frame| (frame.to_f32().expect("bounded frame") * 0.0625).sin() * 0.5)
        .collect()
}

fn prepare(frames: usize) -> Prepared {
    let (mut together, mut individual) = filters();
    let template = vec![plane_tone(frames); PLANES.get()];
    let mut expected = template.clone();
    let mut actual = template.clone();
    for (filter, plane) in individual.iter_mut().zip(&mut expected) {
        filter.reset();
        filter
            .process(std::slice::from_mut(plane), 0..frames)
            .expect("one plane");
    }
    together.reset();
    together
        .process(&mut actual, 0..frames)
        .expect("eight planes");
    assert!(
        actual
            .iter()
            .flatten()
            .zip(expected.iter().flatten())
            .all(|(a, b)| a.to_bits() == b.to_bits())
    );
    let planes = template.clone();
    Prepared {
        together,
        individual,
        template,
        planes,
    }
}

fn process_individual(filters: &mut [Biquad], planes: &mut [Vec<f32>], frames: usize) {
    for (filter, plane) in filters.iter_mut().zip(&mut *planes) {
        filter.reset();
        filter
            .process(std::slice::from_mut(plane), 0..frames)
            .expect("one plane");
    }
    std::hint::black_box(planes);
}

fn process_together(filter: &mut Biquad, planes: &mut [Vec<f32>], frames: usize) {
    filter.reset();
    filter
        .process(std::hint::black_box(&mut *planes), 0..frames)
        .expect("eight planes");
    std::hint::black_box(planes);
}

#[metabench::benchmark(BIQUAD_INDIVIDUAL, "biquad_planes", "eight_individual", gungraun_setup = prepare)]
#[bench::frames_128(128_usize)]
#[bench::frames_512(512_usize)]
#[bench::frames_4096(4096_usize)]
fn individual_case(mut prepared: Prepared) -> Prepared {
    let frames = prepared.planes[0].len();
    process_individual(&mut prepared.individual, &mut prepared.planes, frames);
    prepared
}

#[metabench::benchmark(BIQUAD_TOGETHER, "biquad_planes", "eight_together", gungraun_setup = prepare)]
#[bench::frames_128(128_usize)]
#[bench::frames_512(512_usize)]
#[bench::frames_4096(4096_usize)]
fn together_case(mut prepared: Prepared) -> Prepared {
    let frames = prepared.planes[0].len();
    process_together(&mut prepared.together, &mut prepared.planes, frames);
    prepared
}

fn bench_planes(c: &mut Criterion) {
    let mut group = c.benchmark_group("biquad_planes");
    for frames in [128, 512, 4_096] {
        let Prepared {
            mut together,
            mut individual,
            template,
            ..
        } = prepare(frames);
        group.throughput(Throughput::Elements(
            u64::try_from(frames * PLANES.get()).expect("bounded samples"),
        ));
        group.bench_function(
            BenchmarkId::new("eight_individual", format!("frames_{frames}")),
            |b| {
                b.iter_batched_ref(
                    || template.clone(),
                    |planes| process_individual(&mut individual, planes, frames),
                    BatchSize::SmallInput,
                );
            },
        );
        group.bench_function(
            BenchmarkId::new("eight_together", format!("frames_{frames}")),
            |b| {
                b.iter_batched_ref(
                    || template.clone(),
                    |planes| process_together(&mut together, planes, frames),
                    BatchSize::SmallInput,
                );
            },
        );
    }
    group.finish();
}

fn fixed_window(_plane: usize, section: usize) -> [f32; 5] {
    if section == 0 {
        [0.5, 0.25, 0.125, -0.25, 0.125]
    } else {
        [0.25, -0.125, 0.0625, -0.5, 0.125]
    }
}

fn bench_windows(c: &mut Criterion) {
    let (mut together, mut individual) = filters();
    let mut group = c.benchmark_group("biquad_windows");
    for frames in [128, 512, 4_096] {
        let tone = plane_tone(frames);
        let packed: Vec<_> = tone.iter().flat_map(|sample| [*sample; 8]).collect();
        let template = vec![tone; PLANES.get()];
        let mut expected = template.clone();
        let mut actual = packed.clone();
        for (filter, plane) in individual.iter_mut().zip(&mut expected) {
            filter
                .process_window(std::hint::black_box(plane.as_mut_slice()), 0..frames)
                .expect("finite plane");
        }
        together
            .process_window(&mut actual, 0..frames)
            .expect("finite window");
        for (frame, lanes) in actual.as_chunks::<8>().0.iter().enumerate() {
            assert!(
                lanes
                    .iter()
                    .zip(&expected)
                    .all(|(a, plane)| (a - plane[frame]).abs() <= 0.000_05)
            );
        }
        group.throughput(Throughput::Elements(
            u64::try_from(frames * PLANES.get()).expect("bounded samples"),
        ));
        group.bench_function(BenchmarkId::new("eight_individual", frames), |b| {
            b.iter_batched_ref(
                || template.clone(),
                |planes| {
                    for (filter, plane) in individual.iter_mut().zip(&mut *planes) {
                        filter
                            .process_window(std::hint::black_box(plane.as_mut_slice()), 0..frames)
                            .expect("finite plane");
                    }
                    std::hint::black_box(planes);
                },
                BatchSize::SmallInput,
            );
        });
        group.bench_function(BenchmarkId::new("eight_together", frames), |b| {
            b.iter_batched_ref(
                || packed.clone(),
                |samples| {
                    together
                        .process_window(std::hint::black_box(samples.as_mut_slice()), 0..frames)
                        .expect("finite window");
                    std::hint::black_box(samples);
                },
                BatchSize::SmallInput,
            );
        });
        for (name, kernel) in biquad_window::routes() {
            group.bench_function(BenchmarkId::new(format!("routes_{name}"), frames), |b| {
                b.iter_batched_ref(
                    || packed.clone(),
                    |samples| {
                        kernel(
                            std::hint::black_box(samples.as_mut_slice()),
                            PLANES.get(),
                            SECTIONS.get(),
                            fixed_window,
                        );
                        std::hint::black_box(samples);
                    },
                    BatchSize::SmallInput,
                );
            });
        }
    }
    group.finish();
}

fn bench_typed(c: &mut Criterion) {
    let mut group = c.benchmark_group("biquad_planes_typed");
    for frames in [128, 512, 4096] {
        let block = NonZeroUsize::new(frames).expect("nonzero block");
        let coefficients = design(0);
        let mut typed = TypedFilter::<f32>::new(PLANES, block, coefficients).unwrap();
        let mut partitioned = TypedFilter::<f32>::new(PLANES, block, coefficients).unwrap();
        let mut raw = Biquad::new(PLANES, NonZeroUsize::MIN).unwrap();
        raw.retune(0, coefficients).unwrap();
        let template: Vec<Vec<Sample<f32>>> = vec![
            plane_tone(frames)
                .into_iter()
                .map(|x| Sample::new(x).unwrap())
                .collect();
            PLANES.get()
        ];
        let mut actual = template.clone();
        let mut expected = template.clone();
        typed
            .process(&mut actual, 0..frames, Store::Checked)
            .unwrap();
        for start in (0..frames).step_by(31) {
            partitioned
                .process(
                    &mut expected,
                    start..(start + 31).min(frames),
                    Store::Checked,
                )
                .unwrap();
        }
        assert_eq!(actual, expected);
        let raw_template: Vec<Vec<f32>> = template
            .iter()
            .map(|p| p.iter().map(|s| s.get()).collect())
            .collect();
        let mut raw_output = raw_template.clone();
        raw.process(&mut raw_output, 0..frames).unwrap();
        assert!(
            actual
                .iter()
                .flatten()
                .zip(raw_output.iter().flatten())
                .all(|(a, b)| (a.get() - b).abs() < 0.003)
        );
        let bytes = typed.storage_bytes();
        group.throughput(Throughput::Elements(
            u64::try_from(frames * PLANES.get()).unwrap(),
        ));
        group.bench_function(
            BenchmarkId::new(format!("checked_bytes_{bytes}"), frames),
            |b| {
                b.iter_batched_ref(
                    || template.clone(),
                    |planes| {
                        typed.reset();
                        typed
                            .process(std::hint::black_box(planes), 0..frames, Store::Checked)
                            .unwrap();
                    },
                    BatchSize::SmallInput,
                );
            },
        );
        group.bench_function(BenchmarkId::new("raw_float", frames), |b| {
            b.iter_batched_ref(
                || raw_template.clone(),
                |planes| {
                    raw.reset();
                    raw.process(std::hint::black_box(planes), 0..frames)
                        .unwrap();
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}
fn criterion_benchmarks(c: &mut Criterion) {
    bench_planes(c);
    bench_windows(c);
    bench_typed(c);
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [BIQUAD_INDIVIDUAL, BIQUAD_TOGETHER],
    allocator = std::alloc::System,
);
