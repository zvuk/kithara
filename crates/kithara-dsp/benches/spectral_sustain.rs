#![forbid(unsafe_code)]

use criterion::{BenchmarkId, Criterion, Throughput};
use kithara_dsp::spectrum::{Fft, FftLen, HopFraction, SpectralSustain};
use kithara_test_utils::bufpool::pools;
use num_traits::ToPrimitive;

mod consts {
    use super::HopFraction;

    pub(super) const BLOCK: usize = 256;
    pub(super) const CASES: [(&str, usize, HopFraction); 6] = [
        ("n_2048_half", 2048, HopFraction::Half),
        ("n_2048_quarter", 2048, HopFraction::Quarter),
        ("n_4096_half", 4096, HopFraction::Half),
        ("n_4096_quarter", 4096, HopFraction::Quarter),
        ("n_8192_half", 8192, HopFraction::Half),
        ("n_8192_quarter", 8192, HopFraction::Quarter),
    ];
    pub(super) const SEED: u64 = 1;
}

struct Prepared {
    kernel: SpectralSustain,
    block: Vec<f32>,
    window: Vec<f32>,
}

fn tone(len: usize) -> Vec<f32> {
    const TONE_GAIN: f32 = 0.5;
    const TONE_STEP: f32 = 0.07;

    (0..len)
        .map(|n| (n.to_f32().expect("frame index fits f32") * TONE_STEP).sin() * TONE_GAIN)
        .collect()
}

fn prepare_hop(index: usize) -> Prepared {
    let &(_, len, hop_fraction) = consts::CASES
        .get(index)
        .expect("declared spectral_sustain case");
    let region = pools();
    let fft = Fft::new(FftLen::new(len).expect("FFT length")).expect("FFT builds");
    let mut kernel =
        SpectralSustain::new(fft, hop_fraction, consts::SEED, &region).expect("kernel fits");
    let window = tone(len);
    let block = vec![0.0_f32; consts::BLOCK];
    for _ in 0..(len / kernel.hop()) {
        kernel.step_hop(&window).expect("prime hop");
    }
    Prepared {
        kernel,
        block,
        window,
    }
}

fn prepare_block(index: usize) -> Prepared {
    let &(_, len, hop_fraction) = consts::CASES
        .get(index)
        .expect("declared spectral_sustain case");
    let region = pools();
    let fft = Fft::new(FftLen::new(len).expect("FFT length")).expect("FFT builds");
    let mut kernel =
        SpectralSustain::new(fft, hop_fraction, consts::SEED, &region).expect("kernel fits");
    let window = tone(len);
    let mut block = vec![0.0_f32; consts::BLOCK];
    kernel.process(&window, &mut block).expect("prime block");
    Prepared {
        kernel,
        block,
        window,
    }
}

fn criterion_benchmarks(c: &mut Criterion) {
    let mut group = c.benchmark_group("spectral_sustain");
    for (index, &(id, _, _)) in consts::CASES.iter().enumerate() {
        let mut prepared = prepare_hop(index);
        group.throughput(Throughput::Elements(
            u64::try_from(prepared.kernel.hop()).expect("hop fits u64"),
        ));
        group.bench_with_input(BenchmarkId::new("single_hop", id), &index, |b, _| {
            b.iter(|| {
                prepared
                    .kernel
                    .step_hop(std::hint::black_box(&prepared.window))
                    .expect("hop");
            });
        });
    }
    for (index, &(id, _, _)) in consts::CASES.iter().enumerate() {
        let mut prepared = prepare_block(index);
        group.throughput(Throughput::Elements(
            u64::try_from(consts::BLOCK).expect("block fits u64"),
        ));
        group.bench_with_input(BenchmarkId::new("process_block", id), &index, |b, _| {
            b.iter(|| {
                prepared
                    .kernel
                    .process(
                        std::hint::black_box(&prepared.window),
                        std::hint::black_box(&mut prepared.block),
                    )
                    .expect("block");
            });
        });
    }
    group.finish();
}

#[metabench::benchmark(
    SPECTRAL_SUSTAIN_HOP,
    "spectral_sustain",
    "single_hop",
    gungraun_setup = prepare_hop
)]
#[bench::n_2048_half(0_usize)]
#[bench::n_2048_quarter(1_usize)]
#[bench::n_4096_half(2_usize)]
#[bench::n_4096_quarter(3_usize)]
#[bench::n_8192_half(4_usize)]
#[bench::n_8192_quarter(5_usize)]
fn single_hop_case(mut prepared: Prepared) -> Prepared {
    prepared
        .kernel
        .step_hop(std::hint::black_box(&prepared.window))
        .expect("hop");
    prepared
}

#[metabench::benchmark(
    SPECTRAL_SUSTAIN_BLOCK,
    "spectral_sustain",
    "process_block",
    gungraun_setup = prepare_block
)]
#[bench::n_2048_half(0_usize)]
#[bench::n_2048_quarter(1_usize)]
#[bench::n_4096_half(2_usize)]
#[bench::n_4096_quarter(3_usize)]
#[bench::n_8192_half(4_usize)]
#[bench::n_8192_quarter(5_usize)]
fn process_block_case(mut prepared: Prepared) -> Prepared {
    prepared
        .kernel
        .process(
            std::hint::black_box(&prepared.window),
            std::hint::black_box(&mut prepared.block),
        )
        .expect("block");
    prepared
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [SPECTRAL_SUSTAIN_HOP, SPECTRAL_SUSTAIN_BLOCK],
    allocator = std::alloc::System,
);
