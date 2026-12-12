use kithara_dsp::routes::layout_deinterleave;
use kithara_dsp::routes::layout_deinterleave_major;
use kithara_dsp::routes::layout_downmix;
use kithara_dsp::routes::layout_interleave;

#[derive(Clone, Copy)]
enum LayoutKind {
    Interleave,
    Split,
    Downmix,
}

enum RoutedLayout {
    Interleave {
        input: PlanarBuffer,
        output: Vec<f32>,
        kernel: layout_interleave::Kernel,
    },
    Split {
        input: Vec<f32>,
        output: Vec<f32>,
        channels: NonZeroUsize,
        stride: NonZeroUsize,
        range: std::ops::Range<usize>,
        kernel: layout_deinterleave_major::Kernel,
    },
    Downmix {
        input: Vec<f32>,
        output: Vec<f32>,
        channels: NonZeroUsize,
        kernel: layout_downmix::Kernel,
    },
}

impl RoutedLayout {
    fn run(&mut self) -> usize {
        match self {
            Self::Interleave {
                input,
                output,
                kernel,
            } => kernel(
                std::hint::black_box(input.view()),
                std::hint::black_box(output),
            ),
            Self::Split {
                input,
                output,
                channels,
                stride,
                range,
                kernel,
            } => kernel(
                std::hint::black_box(input),
                *channels,
                std::hint::black_box(output),
                *stride,
                range.clone(),
            ),
            Self::Downmix {
                input,
                output,
                channels,
                kernel,
            } => kernel(
                std::hint::black_box(input),
                *channels,
                std::hint::black_box(output),
            ),
        }
    }
}

fn prepare_routed_layout(
    frames: usize,
    channels: NonZeroUsize,
    form: &'static str,
    kind: LayoutKind,
) -> RoutedLayout {
    let input = vec![0.25; frames * channels.get()];
    match kind {
        LayoutKind::Interleave => RoutedLayout::Interleave {
            input: prepare_planar(&input, channels, frames),
            output: vec![0.0; input.len()],
            kernel: layout_interleave::routes()
                .find(|(name, _)| *name == form)
                .expect("available route")
                .1,
        },
        LayoutKind::Split => {
            let stride = NonZeroUsize::new(frames + 3).expect("positive stride");
            RoutedLayout::Split {
                input,
                output: vec![0.0; channels.get() * stride.get()],
                channels,
                stride,
                range: 1..1 + frames,
                kernel: layout_deinterleave_major::routes()
                    .find(|(name, _)| *name == form)
                    .expect("available route")
                    .1,
            }
        }
        LayoutKind::Downmix => RoutedLayout::Downmix {
            input,
            output: vec![0.0; frames],
            channels,
            kernel: layout_downmix::routes()
                .find(|(name, _)| *name == form)
                .expect("available route")
                .1,
        },
    }
}

#[metabench::benchmark(KERNEL_LAYOUT_ROUTES, "layout_routes", "case", gungraun_setup = prepare_routed_layout)]
#[bench::case_interleave_scalar_6ch_1024(args = (1024_usize, consts::SIX, "scalar", LayoutKind::Interleave))]
#[bench::case_interleave_simd_6ch_1024(args = (1024_usize, consts::SIX, "simd", LayoutKind::Interleave))]
#[bench::case_interleave_entry_6ch_1024(args = (1024_usize, consts::SIX, "entry", LayoutKind::Interleave))]
#[bench::case_split_scalar_6ch_1024(args = (1024_usize, consts::SIX, "scalar", LayoutKind::Split))]
#[bench::case_split_simd_6ch_1024(args = (1024_usize, consts::SIX, "simd", LayoutKind::Split))]
#[bench::case_split_entry_6ch_1024(args = (1024_usize, consts::SIX, "entry", LayoutKind::Split))]
#[bench::case_downmix_scalar_6ch_1024(args = (1024_usize, consts::SIX, "scalar", LayoutKind::Downmix))]
#[bench::case_downmix_simd_6ch_1024(args = (1024_usize, consts::SIX, "simd", LayoutKind::Downmix))]
#[bench::case_downmix_entry_6ch_1024(args = (1024_usize, consts::SIX, "entry", LayoutKind::Downmix))]
fn native_layout_routes(mut prepared: RoutedLayout) -> RoutedLayout {
    std::hint::black_box(prepared.run());
    prepared
}

fn routed_layout(c: &mut Criterion) {
    let mut group = c.benchmark_group("layout_routes");
    group.sample_size(20);
    for frames in [64, 1024] {
        for channels in [
            consts::TWO,
            consts::SIX,
            NonZeroUsize::MIN.saturating_add(11),
        ] {
            group.throughput(Throughput::Elements(
                u64::try_from(frames * channels.get()).expect("sample count fits u64"),
            ));
            for (kind, operation) in [
                (LayoutKind::Interleave, "interleave"),
                (LayoutKind::Split, "split"),
                (LayoutKind::Downmix, "downmix"),
            ] {
                let names: Vec<_> = match kind {
                    LayoutKind::Interleave => layout_interleave::routes()
                        .map(|(name, _)| name)
                        .collect(),
                    LayoutKind::Split => layout_deinterleave_major::routes()
                        .map(|(name, _)| name)
                        .collect(),
                    LayoutKind::Downmix => layout_downmix::routes()
                        .map(|(name, _)| name)
                        .collect(),
                };
                for name in names {
                    let mut prepared = prepare_routed_layout(frames, channels, name, kind);
                    group.bench_function(
                        BenchmarkId::new(
                            "case",
                            canonical_id(format!("{operation}_{name}_{channels}ch_{frames}")),
                        ),
                        |b| b.iter(|| std::hint::black_box(prepared.run())),
                    );
                }
            }
        }
    }
    for frames in [64, 1024] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames * 2).expect("stereo sample count fits u64"),
        ));
        let input = vec![0.25_f32; frames * 2];
        let mut planes = [vec![0.0_f32; frames], vec![0.0_f32; frames]];
        for (name, kernel) in layout_deinterleave::routes() {
            group.bench_function(
                BenchmarkId::new(
                    "case",
                    canonical_id(format!("deinterleave_{name}_2ch_{frames}")),
                ),
                |b| {
                    b.iter(|| {
                        let mut slices = planes.each_mut().map(Vec::as_mut_slice);
                        std::hint::black_box(kernel(
                            std::hint::black_box(&input),
                            consts::TWO,
                            std::hint::black_box(&mut slices),
                            0..frames,
                        ))
                    });
                },
            );
        }
    }
    group.finish();
}
