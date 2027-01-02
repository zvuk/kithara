use kithara_bufpool::{HasPool, OverallBudget, PoolConfig, PoolKey, PoolRegion, PoolSlot};
use kithara_dsp::{
    deinterleave_channels_into_at, deinterleave_typed_into_at, interleave_into,
    interleave_typed_into,
    pcm::{self, BinaryGain, PcmError, Route, Store, routes},
};
use kithara_sample::{I24, Sample, SampleRepr, SampleSlice, U24};
use kithara_signal::{Interleaved, InterleavedView, Planar};

const TYPED_SIZES: [usize; 3] = [128, 512, 513];

struct TypedPools<K: PoolKey>(PoolSlot<K>);

impl<K: PoolKey> HasPool<K> for TypedPools<K> {
    fn __slot(&self) -> &PoolSlot<K> {
        &self.0
    }
}

fn typed_pools<K: PoolKey>() -> PoolRegion<TypedPools<K>> {
    PoolRegion::__build(OverallBudget(256 * 1024), |c| {
        Ok(TypedPools(
            c.slot(PoolConfig::builder().max_buffers(8).build())?,
        ))
    })
    .expect("typed bench pool")
}

fn typed_codes<T: SampleRepr>(codes: &[T::Raw]) -> Vec<Sample<T>> {
    codes
        .iter()
        .map(|&c| Sample::new(c).expect("code"))
        .collect()
}

fn even_i16(len: usize) -> Vec<i16> {
    (0..len)
        .map(|i| (i16::try_from(i % 32).unwrap_or(0) - 16) * 2)
        .collect()
}

fn even_u16(len: usize) -> Vec<u16> {
    even_i16(len)
        .into_iter()
        .map(|v| 32_768_u16.wrapping_add_signed(v))
        .collect()
}

fn even_i32(len: usize) -> Vec<i32> {
    even_i16(len)
        .into_iter()
        .map(|v| i32::from(v) << 16)
        .collect()
}

fn even_u32(len: usize) -> Vec<u32> {
    even_i32(len)
        .into_iter()
        .map(|v| 0x8000_0000_u32.wrapping_add_signed(v))
        .collect()
}

fn even_i24(len: usize) -> Vec<i32> {
    even_i16(len)
        .into_iter()
        .map(|v| i32::from(v) << 8)
        .collect()
}

fn even_u24(len: usize) -> Vec<u32> {
    even_i24(len)
        .into_iter()
        .map(|v| (1_u32 << 23).wrapping_add_signed(v))
        .collect()
}

fn even_i64(len: usize) -> Vec<i64> {
    even_i16(len)
        .into_iter()
        .map(|v| i64::from(v) << 48)
        .collect()
}

fn dyadic_f64(len: usize) -> Vec<f64> {
    dyadic_f32(len).into_iter().map(f64::from).collect()
}

fn prepare_typed_planar<T: SampleRepr>(
    planes: &[Vec<Sample<T>>],
    spec: AudioSpec,
    frames: usize,
) -> Planar<T>
where
    Sample<T>: Send,
{
    let region = typed_pools();
    let mut planar = Planar::<T>::new(&region, spec, FrameCount::new(frames)).expect("planar");
    for (channel, src) in planes.iter().enumerate() {
        planar
            .channel_mut(channel)
            .expect("channel")
            .copy_from_slice(&src[..frames]);
    }
    planar
}

fn bench_layout<T, F>(c: &mut Criterion, name: &str, poison: T::Raw, fill: F, wide: bool)
where
    T: SampleRepr,
    Sample<T>: Send + PartialEq,
    F: Fn(usize) -> Vec<T::Raw>,
{
    let mut group = c.benchmark_group(name);
    let channels = consts::TWO;
    let poison = Sample::<T>::new(poison).expect("valid poison");
    let spec = AudioSpec::stereo(NonZeroU32::MIN);
    let split = |source: Interleaved<'_, T>, planes: &mut [Vec<Sample<T>>]| {
        let [l, r] = planes else {
            unreachable!("stereo")
        };
        deinterleave_typed_into_at(source, &mut [l.as_mut_slice(), r.as_mut_slice()], 0)
            .expect("split");
    };
    for frames in TYPED_SIZES {
        let size = frames * channels.get();
        for off in [0_usize, 1] {
            let (input, start) = prefixed(&typed_codes::<T>(&fill(size)), off, poison);
            let source = || {
                let s = SampleSlice::try_from_samples(&input[start..]).expect("samples");
                Interleaved::new(s, spec, FrameCount::new(frames)).expect("stereo shape")
            };
            let mut planes = vec![vec![poison; frames]; channels.get()];
            split(source(), &mut planes);
            for (channel, plane) in planes.iter().enumerate() {
                let expected = input[start + channel..].iter().step_by(channels.get());
                assert!(plane.iter().eq(expected));
            }
            assert!(input[..start].iter().all(|code| *code == poison));
            let planar = prepare_typed_planar(&planes, spec, frames);
            let (mut joined, join_start) = prefixed(&vec![poison; size], off, poison);
            joined.extend(std::iter::repeat_n(poison, SUFFIX));
            let join_end = join_start + size;
            let written = interleave_typed_into(planar.view(), &mut joined[join_start..join_end])
                .expect("interleave");
            assert_eq!(written.frames().get(), frames);
            assert_eq!(&joined[join_start..join_end], &input[start..]);
            assert!(
                joined[..join_start]
                    .iter()
                    .chain(&joined[join_end..])
                    .all(|code| *code == poison)
            );
            throughput(&mut group, size);
            let split_id = case_id(channels.get(), off, "split", size, lane_width(wide));
            group.bench_function(split_id, move |b| {
                b.iter(|| split(std::hint::black_box(source()), &mut planes));
            });
            let join_id = case_id(channels.get(), off, "interleave", size, lane_width(wide));
            group.bench_function(join_id, move |b| {
                b.iter(|| {
                    let out = interleave_typed_into(
                        std::hint::black_box(planar.view()),
                        std::hint::black_box(&mut joined[join_start..join_end]),
                    )
                    .expect("interleave");
                    std::hint::black_box(out.frames());
                });
            });
        }
    }
    group.finish();
}

fn bench_layout_f32_pair(c: &mut Criterion) {
    let mut group = c.benchmark_group("typed_layout_f32_pair");
    let channels = consts::TWO;
    let spec = AudioSpec::stereo(NonZeroU32::MIN);
    let poison_typed = Sample::<f32>::new(POISON32).expect("valid poison");
    for frames in TYPED_SIZES {
        let size = frames * channels.get();
        let raw_input = dyadic_f32(size);
        let typed_input = typed_codes::<f32>(&raw_input);
        let raw_view =
            InterleavedView::new(&raw_input, spec, FrameCount::new(frames)).expect("raw stereo");
        let typed_slice = SampleSlice::try_from_samples(&typed_input).expect("typed samples");
        let typed_view =
            Interleaved::new(typed_slice, spec, FrameCount::new(frames)).expect("typed stereo");
        let mut raw_planes = [vec![POISON32; frames], vec![POISON32; frames]];
        let mut typed_planes = [vec![poison_typed; frames], vec![poison_typed; frames]];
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
        let raw_planar = prepare_planar(
            &[raw_planes[0].as_slice(), raw_planes[1].as_slice()].concat(),
            channels,
            frames,
        );
        let typed_planar = prepare_typed_planar(&typed_planes, spec, frames);
        let mut raw_out = vec![POISON32; size + SUFFIX];
        let mut typed_out = vec![poison_typed; size + SUFFIX];
        interleave_into(raw_planar.view(), &mut raw_out[..size]).expect("raw interleave");
        interleave_typed_into(typed_planar.view(), &mut typed_out[..size])
            .expect("typed interleave");
        assert!(
            raw_out[..size]
                .iter()
                .zip(&typed_out[..size])
                .all(|(a, b)| a.to_bits() == b.get().to_bits())
        );
        assert!(
            raw_out[size..]
                .iter()
                .all(|v| v.to_bits() == POISON32.to_bits())
        );
        assert!(typed_out[size..].iter().all(|v| *v == poison_typed));
        throughput(&mut group, size);
        group.bench_function(BenchmarkId::new("float_split", frames), |b| {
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
        group.bench_function(BenchmarkId::new("typed_split", frames), |b| {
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
        group.bench_function(BenchmarkId::new("float_interleave", frames), |b| {
            b.iter(|| {
                let written = interleave_into(
                    std::hint::black_box(raw_planar.view()),
                    std::hint::black_box(&mut raw_out[..size]),
                )
                .expect("raw interleave");
                std::hint::black_box(written.frames());
            });
        });
        group.bench_function(BenchmarkId::new("typed_interleave", frames), |b| {
            b.iter(|| {
                let written = interleave_typed_into(
                    std::hint::black_box(typed_planar.view()),
                    std::hint::black_box(&mut typed_out[..size]),
                )
                .expect("typed interleave");
                std::hint::black_box(written.frames());
            });
        });
    }
    group.finish();
}

#[derive(Clone, Copy)]
enum TypedLayoutCase {
    FloatInterleave,
    FloatSplit,
    TypedF32Interleave,
    TypedF32Split,
    TypedI16Interleave,
    TypedI16Split,
    TypedI32Interleave,
    TypedI32Split,
    TypedF64Interleave,
    TypedF64Split,
}

trait SameBits: SampleRepr {
    fn same_bits(a: Self::Raw, b: Self::Raw) -> bool;
}

impl SameBits for f32 {
    fn same_bits(a: f32, b: f32) -> bool {
        a.to_bits() == b.to_bits()
    }
}

impl SameBits for f64 {
    fn same_bits(a: f64, b: f64) -> bool {
        a.to_bits() == b.to_bits()
    }
}

impl SameBits for i16 {
    fn same_bits(a: i16, b: i16) -> bool {
        a == b
    }
}

impl SameBits for i32 {
    fn same_bits(a: i32, b: i32) -> bool {
        a == b
    }
}

struct TypedJoin<T: SampleRepr> {
    input: Planar<T>,
    output: Vec<Sample<T>>,
}

impl<T: SameBits> TypedJoin<T> {
    fn prepare(raw: &[T::Raw], poison: T::Raw, frames: usize) -> Self
    where
        Sample<T>: Send,
    {
        let spec = AudioSpec::stereo(NonZeroU32::MIN);
        let codes = typed_codes::<T>(raw);
        let planes = vec![
            codes.iter().copied().step_by(2).collect(),
            codes.iter().copied().skip(1).step_by(2).collect(),
        ];
        let input = prepare_typed_planar(&planes, spec, frames);
        let poison = Sample::<T>::new(poison).expect("valid poison");
        let mut output = vec![poison; frames * 2];
        let written = interleave_typed_into(input.view(), &mut output).expect("interleave");
        assert_eq!(written.frames().get(), frames);
        assert!(
            output
                .iter()
                .zip(&codes)
                .all(|(actual, expected)| T::same_bits(actual.get(), expected.get()))
        );
        output.fill(poison);
        Self { input, output }
    }

    fn run(&mut self) -> usize {
        let written = interleave_typed_into(
            std::hint::black_box(self.input.view()),
            std::hint::black_box(&mut self.output),
        )
        .expect("interleave");
        std::hint::black_box(written.frames().get())
    }
}

struct TypedSplit<T: SampleRepr> {
    input: Vec<Sample<T>>,
    spec: AudioSpec,
    frames: usize,
    planes: [Vec<Sample<T>>; 2],
}

impl<T: SampleRepr> TypedSplit<T> {
    fn prepare(raw: &[T::Raw], poison: T::Raw, frames: usize) -> Self {
        let poison = Sample::<T>::new(poison).expect("valid poison");
        Self {
            input: typed_codes::<T>(raw),
            spec: AudioSpec::stereo(NonZeroU32::MIN),
            frames,
            planes: [vec![poison; frames], vec![poison; frames]],
        }
    }

    fn run(&mut self) -> usize {
        let slice = SampleSlice::try_from_samples(&self.input).expect("samples");
        let source =
            Interleaved::new(slice, self.spec, FrameCount::new(self.frames)).expect("stereo");
        let [l, r] = &mut self.planes;
        deinterleave_typed_into_at(
            std::hint::black_box(source),
            &mut [l.as_mut_slice(), r.as_mut_slice()],
            0,
        )
        .expect("split");
        std::hint::black_box(&self.planes);
        self.frames
    }
}

enum TypedLayoutPrepared {
    FloatInterleave {
        input: PlanarBuffer,
        output: Vec<f32>,
    },
    FloatSplit {
        input: Vec<f32>,
        spec: AudioSpec,
        frames: usize,
        planes: [Vec<f32>; 2],
    },
    TypedF32Interleave(TypedJoin<f32>),
    TypedF32Split(TypedSplit<f32>),
    TypedI16Interleave(TypedJoin<i16>),
    TypedI16Split(TypedSplit<i16>),
    TypedI32Interleave(TypedJoin<i32>),
    TypedI32Split(TypedSplit<i32>),
    TypedF64Interleave(TypedJoin<f64>),
    TypedF64Split(TypedSplit<f64>),
}

impl TypedLayoutPrepared {
    fn run(&mut self) -> usize {
        match self {
            Self::FloatInterleave { input, output } => {
                let written = interleave_into(
                    std::hint::black_box(input.view()),
                    std::hint::black_box(output),
                )
                .expect("raw interleave");
                std::hint::black_box(written.frames().get())
            }
            Self::FloatSplit {
                input,
                spec,
                frames,
                planes,
            } => {
                let source =
                    InterleavedView::new(input, *spec, FrameCount::new(*frames)).expect("stereo");
                let [l, r] = planes;
                deinterleave_channels_into_at(
                    std::hint::black_box(source),
                    &mut [l.as_mut_slice(), r.as_mut_slice()],
                    0,
                )
                .expect("raw split");
                std::hint::black_box(planes);
                *frames
            }
            Self::TypedF32Interleave(work) => work.run(),
            Self::TypedF32Split(work) => work.run(),
            Self::TypedI16Interleave(work) => work.run(),
            Self::TypedI16Split(work) => work.run(),
            Self::TypedI32Interleave(work) => work.run(),
            Self::TypedI32Split(work) => work.run(),
            Self::TypedF64Interleave(work) => work.run(),
            Self::TypedF64Split(work) => work.run(),
        }
    }
}

fn prepare_typed_layout(frames: usize, case: TypedLayoutCase) -> TypedLayoutPrepared {
    let size = frames * consts::TWO.get();
    let spec = AudioSpec::stereo(NonZeroU32::MIN);
    match case {
        TypedLayoutCase::FloatInterleave => {
            let raw = dyadic_f32(size);
            let mut channel_major: Vec<f32> = raw.iter().copied().step_by(2).collect();
            channel_major.extend(raw.iter().copied().skip(1).step_by(2));
            let input = prepare_planar(&channel_major, consts::TWO, frames);
            let mut output = vec![POISON32; size];
            let written = interleave_into(input.view(), &mut output).expect("raw interleave");
            assert_eq!(written.frames().get(), frames);
            assert!(
                output
                    .iter()
                    .zip(&raw)
                    .all(|(actual, expected)| actual.to_bits() == expected.to_bits())
            );
            output.fill(POISON32);
            TypedLayoutPrepared::FloatInterleave { input, output }
        }
        TypedLayoutCase::FloatSplit => TypedLayoutPrepared::FloatSplit {
            input: dyadic_f32(size),
            spec,
            frames,
            planes: [vec![POISON32; frames], vec![POISON32; frames]],
        },
        TypedLayoutCase::TypedF32Interleave => TypedLayoutPrepared::TypedF32Interleave(
            TypedJoin::prepare(&dyadic_f32(size), POISON32, frames),
        ),
        TypedLayoutCase::TypedF32Split => TypedLayoutPrepared::TypedF32Split(TypedSplit::prepare(
            &dyadic_f32(size),
            POISON32,
            frames,
        )),
        TypedLayoutCase::TypedI16Interleave => TypedLayoutPrepared::TypedI16Interleave(
            TypedJoin::prepare(&even_i16(size), POISON16, frames),
        ),
        TypedLayoutCase::TypedI16Split => TypedLayoutPrepared::TypedI16Split(TypedSplit::prepare(
            &even_i16(size),
            POISON16,
            frames,
        )),
        TypedLayoutCase::TypedI32Interleave => TypedLayoutPrepared::TypedI32Interleave(
            TypedJoin::prepare(&even_i32(size), 1_234, frames),
        ),
        TypedLayoutCase::TypedI32Split => {
            TypedLayoutPrepared::TypedI32Split(TypedSplit::prepare(&even_i32(size), 1_234, frames))
        }
        TypedLayoutCase::TypedF64Interleave => TypedLayoutPrepared::TypedF64Interleave(
            TypedJoin::prepare(&dyadic_f64(size), 7.0, frames),
        ),
        TypedLayoutCase::TypedF64Split => {
            TypedLayoutPrepared::TypedF64Split(TypedSplit::prepare(&dyadic_f64(size), 7.0, frames))
        }
    }
}

#[metabench::benchmark(KERNEL_TYPED_LAYOUT, "typed_layout", "case", gungraun_setup = prepare_typed_layout)]
#[bench::case_float_interleave_128(args = (128_usize, TypedLayoutCase::FloatInterleave))]
#[bench::case_typed_f32_interleave_128(args = (128_usize, TypedLayoutCase::TypedF32Interleave))]
#[bench::case_float_split_128(args = (128_usize, TypedLayoutCase::FloatSplit))]
#[bench::case_typed_f32_split_128(args = (128_usize, TypedLayoutCase::TypedF32Split))]
#[bench::case_typed_i16_interleave_128(args = (128_usize, TypedLayoutCase::TypedI16Interleave))]
#[bench::case_typed_i16_split_128(args = (128_usize, TypedLayoutCase::TypedI16Split))]
#[bench::case_typed_i32_interleave_128(args = (128_usize, TypedLayoutCase::TypedI32Interleave))]
#[bench::case_typed_i32_split_128(args = (128_usize, TypedLayoutCase::TypedI32Split))]
#[bench::case_typed_f64_interleave_128(args = (128_usize, TypedLayoutCase::TypedF64Interleave))]
#[bench::case_typed_f64_split_128(args = (128_usize, TypedLayoutCase::TypedF64Split))]
#[bench::case_float_interleave_513(args = (513_usize, TypedLayoutCase::FloatInterleave))]
#[bench::case_typed_f32_interleave_513(args = (513_usize, TypedLayoutCase::TypedF32Interleave))]
#[bench::case_float_split_513(args = (513_usize, TypedLayoutCase::FloatSplit))]
#[bench::case_typed_f32_split_513(args = (513_usize, TypedLayoutCase::TypedF32Split))]
#[bench::case_typed_i16_interleave_513(args = (513_usize, TypedLayoutCase::TypedI16Interleave))]
#[bench::case_typed_i16_split_513(args = (513_usize, TypedLayoutCase::TypedI16Split))]
#[bench::case_typed_i32_interleave_513(args = (513_usize, TypedLayoutCase::TypedI32Interleave))]
#[bench::case_typed_i32_split_513(args = (513_usize, TypedLayoutCase::TypedI32Split))]
#[bench::case_typed_f64_interleave_513(args = (513_usize, TypedLayoutCase::TypedF64Interleave))]
#[bench::case_typed_f64_split_513(args = (513_usize, TypedLayoutCase::TypedF64Split))]
fn native_typed_layout(mut prepared: TypedLayoutPrepared) -> TypedLayoutPrepared {
    std::hint::black_box(prepared.run());
    prepared
}

fn gain_pair<T: pcm::Kernel, F: Fn(Sample<T>) -> Sample<T>>(
    c: &mut Criterion,
    name: &str,
    input: &[Sample<T>],
    gain: T::Gain,
    scale: F,
) where
    Sample<T>: PartialEq,
{
    let mut group = c.benchmark_group(format!("typed_gain_{name}_{}", input.len()));
    let scalar = |samples: &mut [Sample<T>]| {
        for sample in samples {
            *sample = scale(*sample);
        }
    };
    let mut expected = input.to_vec();
    scalar(&mut expected);
    throughput(&mut group, input.len());
    group.bench_function("independent_scalar", |b| {
        b.iter_batched_ref(|| input.to_vec(), |buf| scalar(buf), BatchSize::SmallInput);
    });
    for route in [Route::Scalar, Route::Simd, Route::Default] {
        let mut actual = input.to_vec();
        let result = routes::scale_in_place(&mut actual, gain, Store::Checked, route);
        if matches!(result, Err(PcmError::SimdUnavailable)) {
            assert_eq!(route, Route::Simd);
            continue;
        }
        let (_, meta) = result.expect("available gain route");
        assert_eq!(actual, expected);
        let id = format!("{route:?}_{:?}_{}", meta.working, meta.target);
        group.bench_function(id, |b| {
            b.iter_batched_ref(
                || input.to_vec(),
                |buf| {
                    routes::scale_in_place(buf, gain, Store::Checked, route).expect("gain");
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

#[derive(Clone, Copy)]
struct GainShape {
    size: usize,
    offset: usize,
    route: Route,
}

fn gain_shapes<T: pcm::Kernel>(
    gain: T::Gain,
    route: Route,
    channels: usize,
    offset: usize,
) -> Vec<GainShape> {
    let empty: &mut [Sample<T>] = &mut [];
    let result = routes::scale_in_place(empty, gain, Store::Checked, route);
    if matches!(result, Err(PcmError::SimdUnavailable)) {
        assert_eq!(route, Route::Simd);
        return Vec::new();
    }
    let (count, meta) = result.expect("available gain route");
    assert_eq!(count, 0);
    assert_eq!(meta.working, T::WORKING);
    if route == Route::Simd {
        assert_eq!(meta.form, Route::Simd);
        assert_ne!(meta.target, "none");
    }

    let frames_by_case_index = [
        0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 128, 256, 511, 512, 1_024, 4_096,
    ];
    frames_by_case_index
        .into_iter()
        .map(|frames| GainShape {
            size: frames * channels,
            offset,
            route,
        })
        .collect()
}

struct HalfGain<T: pcm::Kernel> {
    data: Vec<Sample<T>>,
    start: usize,
    shape: GainShape,
    gain: T::Gain,
}

impl<T: pcm::Kernel> HalfGain<T> {
    fn run(&mut self) -> usize {
        let data = &mut self.data[self.start..self.start + self.shape.size];
        let (count, meta) =
            routes::scale_in_place(data, self.gain, Store::Checked, self.shape.route)
                .expect("available gain route");
        std::hint::black_box((meta, data));
        count
    }
}

fn prepare_half_gain<T, F>(
    shape: GainShape,
    gain: T::Gain,
    poison: T::Raw,
    convert: F,
) -> HalfGain<T>
where
    T: pcm::Kernel,
    Sample<T>: PartialEq,
    F: Fn(i16) -> T::Raw,
{
    let poison = Sample::<T>::new(poison).expect("valid poison");
    let sample = |code| Sample::<T>::new(convert(code)).expect("dyadic input");
    let codes = dyadic_i16(shape.size);
    let input: Vec<_> = codes.iter().copied().map(sample).collect();
    let (mut data, start) = prefixed(&input, shape.offset, poison);
    data.extend(std::iter::repeat_n(poison, SUFFIX));
    let mut work = HalfGain {
        data,
        start,
        shape,
        gain,
    };
    assert_eq!(work.run(), shape.size);
    let end = start + shape.size;
    let expected = codes.iter().map(|&code| sample(code / 2));
    assert!(work.data[start..end].iter().copied().eq(expected));
    assert!(
        work.data[..start]
            .iter()
            .chain(&work.data[end..])
            .all(|&v| v == poison)
    );
    work.data[start..end].copy_from_slice(&input);
    work
}

fn half_gain() -> BinaryGain {
    BinaryGain::try_new(1, 1).expect("half")
}

fn bench_half_matrix<T: pcm::Kernel>(
    c: &mut Criterion,
    group_name: &str,
    gain: T::Gain,
    prepare: fn(GainShape) -> HalfGain<T>,
    native: fn(HalfGain<T>) -> HalfGain<T>,
) {
    let mut group = c.benchmark_group(group_name);
    let mut cases = Vec::new();
    for (name, route, channels, offset) in [
        ("case_scalar_1ch_off0", Route::Scalar, 1, 0),
        ("case_scalar_1ch_off1", Route::Scalar, 1, 1),
        ("case_scalar_2ch_off0", Route::Scalar, 2, 0),
        ("case_scalar_2ch_off1", Route::Scalar, 2, 1),
        ("case_simd_1ch_off0", Route::Simd, 1, 0),
        ("case_simd_1ch_off1", Route::Simd, 1, 1),
        ("case_simd_2ch_off0", Route::Simd, 2, 0),
        ("case_simd_2ch_off1", Route::Simd, 2, 1),
        ("case_default_1ch_off0", Route::Default, 1, 0),
        ("case_default_1ch_off1", Route::Default, 1, 1),
        ("case_default_2ch_off0", Route::Default, 2, 0),
        ("case_default_2ch_off1", Route::Default, 2, 1),
    ] {
        let shapes = gain_shapes::<T>(gain, route, channels, offset);
        for (index, shape) in shapes.into_iter().enumerate() {
            let id = BenchmarkId::new("case", format!("{name}_{index}"));
            cases.push((id, shape));
        }
    }
    cases.sort_by_key(|(_, shape)| shape.size);
    for (id, shape) in cases {
        throughput(&mut group, shape.size);
        group.bench_function(id, |b| {
            b.iter_batched(|| prepare(shape), native, BatchSize::SmallInput);
        });
    }
    group.finish();
}

fn prepare_half_i16(shape: GainShape) -> HalfGain<i16> {
    prepare_half_gain(shape, half_gain(), POISON16, |x| x)
}

#[metabench::benchmark(KERNEL_HALF_I16, "pcm_half_gain_i16", "case", gungraun_setup = prepare_half_i16)]
#[benches::case_scalar_1ch_off0(iter = gain_shapes::<i16>(half_gain(), Route::Scalar, 1, 0))]
#[benches::case_scalar_1ch_off1(iter = gain_shapes::<i16>(half_gain(), Route::Scalar, 1, 1))]
#[benches::case_scalar_2ch_off0(iter = gain_shapes::<i16>(half_gain(), Route::Scalar, 2, 0))]
#[benches::case_scalar_2ch_off1(iter = gain_shapes::<i16>(half_gain(), Route::Scalar, 2, 1))]
#[benches::case_simd_1ch_off0(iter = gain_shapes::<i16>(half_gain(), Route::Simd, 1, 0))]
#[benches::case_simd_1ch_off1(iter = gain_shapes::<i16>(half_gain(), Route::Simd, 1, 1))]
#[benches::case_simd_2ch_off0(iter = gain_shapes::<i16>(half_gain(), Route::Simd, 2, 0))]
#[benches::case_simd_2ch_off1(iter = gain_shapes::<i16>(half_gain(), Route::Simd, 2, 1))]
#[benches::case_default_1ch_off0(iter = gain_shapes::<i16>(half_gain(), Route::Default, 1, 0))]
#[benches::case_default_1ch_off1(iter = gain_shapes::<i16>(half_gain(), Route::Default, 1, 1))]
#[benches::case_default_2ch_off0(iter = gain_shapes::<i16>(half_gain(), Route::Default, 2, 0))]
#[benches::case_default_2ch_off1(iter = gain_shapes::<i16>(half_gain(), Route::Default, 2, 1))]
fn native_half_i16(mut work: HalfGain<i16>) -> HalfGain<i16> {
    std::hint::black_box(work.run());
    work
}

fn prepare_half_u16(shape: GainShape) -> HalfGain<u16> {
    prepare_half_gain(shape, half_gain(), 34_002, |x| {
        32_768_u16.wrapping_add_signed(x)
    })
}

#[metabench::benchmark(KERNEL_HALF_U16, "pcm_half_gain_u16", "case", gungraun_setup = prepare_half_u16)]
#[benches::case_scalar_1ch_off0(iter = gain_shapes::<u16>(half_gain(), Route::Scalar, 1, 0))]
#[benches::case_scalar_1ch_off1(iter = gain_shapes::<u16>(half_gain(), Route::Scalar, 1, 1))]
#[benches::case_scalar_2ch_off0(iter = gain_shapes::<u16>(half_gain(), Route::Scalar, 2, 0))]
#[benches::case_scalar_2ch_off1(iter = gain_shapes::<u16>(half_gain(), Route::Scalar, 2, 1))]
#[benches::case_simd_1ch_off0(iter = gain_shapes::<u16>(half_gain(), Route::Simd, 1, 0))]
#[benches::case_simd_1ch_off1(iter = gain_shapes::<u16>(half_gain(), Route::Simd, 1, 1))]
#[benches::case_simd_2ch_off0(iter = gain_shapes::<u16>(half_gain(), Route::Simd, 2, 0))]
#[benches::case_simd_2ch_off1(iter = gain_shapes::<u16>(half_gain(), Route::Simd, 2, 1))]
#[benches::case_default_1ch_off0(iter = gain_shapes::<u16>(half_gain(), Route::Default, 1, 0))]
#[benches::case_default_1ch_off1(iter = gain_shapes::<u16>(half_gain(), Route::Default, 1, 1))]
#[benches::case_default_2ch_off0(iter = gain_shapes::<u16>(half_gain(), Route::Default, 2, 0))]
#[benches::case_default_2ch_off1(iter = gain_shapes::<u16>(half_gain(), Route::Default, 2, 1))]
fn native_half_u16(mut work: HalfGain<u16>) -> HalfGain<u16> {
    std::hint::black_box(work.run());
    work
}

fn prepare_half_i24(shape: GainShape) -> HalfGain<I24> {
    prepare_half_gain(shape, half_gain(), 1_234, |x| i32::from(x) << 8)
}

#[metabench::benchmark(KERNEL_HALF_I24, "pcm_half_gain_i24", "case", gungraun_setup = prepare_half_i24)]
#[benches::case_scalar_1ch_off0(iter = gain_shapes::<I24>(half_gain(), Route::Scalar, 1, 0))]
#[benches::case_scalar_1ch_off1(iter = gain_shapes::<I24>(half_gain(), Route::Scalar, 1, 1))]
#[benches::case_scalar_2ch_off0(iter = gain_shapes::<I24>(half_gain(), Route::Scalar, 2, 0))]
#[benches::case_scalar_2ch_off1(iter = gain_shapes::<I24>(half_gain(), Route::Scalar, 2, 1))]
#[benches::case_simd_1ch_off0(iter = gain_shapes::<I24>(half_gain(), Route::Simd, 1, 0))]
#[benches::case_simd_1ch_off1(iter = gain_shapes::<I24>(half_gain(), Route::Simd, 1, 1))]
#[benches::case_simd_2ch_off0(iter = gain_shapes::<I24>(half_gain(), Route::Simd, 2, 0))]
#[benches::case_simd_2ch_off1(iter = gain_shapes::<I24>(half_gain(), Route::Simd, 2, 1))]
#[benches::case_default_1ch_off0(iter = gain_shapes::<I24>(half_gain(), Route::Default, 1, 0))]
#[benches::case_default_1ch_off1(iter = gain_shapes::<I24>(half_gain(), Route::Default, 1, 1))]
#[benches::case_default_2ch_off0(iter = gain_shapes::<I24>(half_gain(), Route::Default, 2, 0))]
#[benches::case_default_2ch_off1(iter = gain_shapes::<I24>(half_gain(), Route::Default, 2, 1))]
fn native_half_i24(mut work: HalfGain<I24>) -> HalfGain<I24> {
    std::hint::black_box(work.run());
    work
}

fn prepare_half_u24(shape: GainShape) -> HalfGain<U24> {
    prepare_half_gain(shape, half_gain(), (1_u32 << 23) + 1_234, |x| {
        (1_u32 << 23).wrapping_add_signed(i32::from(x) << 8)
    })
}

#[metabench::benchmark(KERNEL_HALF_U24, "pcm_half_gain_u24", "case", gungraun_setup = prepare_half_u24)]
#[benches::case_scalar_1ch_off0(iter = gain_shapes::<U24>(half_gain(), Route::Scalar, 1, 0))]
#[benches::case_scalar_1ch_off1(iter = gain_shapes::<U24>(half_gain(), Route::Scalar, 1, 1))]
#[benches::case_scalar_2ch_off0(iter = gain_shapes::<U24>(half_gain(), Route::Scalar, 2, 0))]
#[benches::case_scalar_2ch_off1(iter = gain_shapes::<U24>(half_gain(), Route::Scalar, 2, 1))]
#[benches::case_simd_1ch_off0(iter = gain_shapes::<U24>(half_gain(), Route::Simd, 1, 0))]
#[benches::case_simd_1ch_off1(iter = gain_shapes::<U24>(half_gain(), Route::Simd, 1, 1))]
#[benches::case_simd_2ch_off0(iter = gain_shapes::<U24>(half_gain(), Route::Simd, 2, 0))]
#[benches::case_simd_2ch_off1(iter = gain_shapes::<U24>(half_gain(), Route::Simd, 2, 1))]
#[benches::case_default_1ch_off0(iter = gain_shapes::<U24>(half_gain(), Route::Default, 1, 0))]
#[benches::case_default_1ch_off1(iter = gain_shapes::<U24>(half_gain(), Route::Default, 1, 1))]
#[benches::case_default_2ch_off0(iter = gain_shapes::<U24>(half_gain(), Route::Default, 2, 0))]
#[benches::case_default_2ch_off1(iter = gain_shapes::<U24>(half_gain(), Route::Default, 2, 1))]
fn native_half_u24(mut work: HalfGain<U24>) -> HalfGain<U24> {
    std::hint::black_box(work.run());
    work
}

fn prepare_half_i32(shape: GainShape) -> HalfGain<i32> {
    prepare_half_gain(shape, half_gain(), 1_234, |x| i32::from(x) << 16)
}

#[metabench::benchmark(KERNEL_HALF_I32, "pcm_half_gain_i32", "case", gungraun_setup = prepare_half_i32)]
#[benches::case_scalar_1ch_off0(iter = gain_shapes::<i32>(half_gain(), Route::Scalar, 1, 0))]
#[benches::case_scalar_1ch_off1(iter = gain_shapes::<i32>(half_gain(), Route::Scalar, 1, 1))]
#[benches::case_scalar_2ch_off0(iter = gain_shapes::<i32>(half_gain(), Route::Scalar, 2, 0))]
#[benches::case_scalar_2ch_off1(iter = gain_shapes::<i32>(half_gain(), Route::Scalar, 2, 1))]
#[benches::case_simd_1ch_off0(iter = gain_shapes::<i32>(half_gain(), Route::Simd, 1, 0))]
#[benches::case_simd_1ch_off1(iter = gain_shapes::<i32>(half_gain(), Route::Simd, 1, 1))]
#[benches::case_simd_2ch_off0(iter = gain_shapes::<i32>(half_gain(), Route::Simd, 2, 0))]
#[benches::case_simd_2ch_off1(iter = gain_shapes::<i32>(half_gain(), Route::Simd, 2, 1))]
#[benches::case_default_1ch_off0(iter = gain_shapes::<i32>(half_gain(), Route::Default, 1, 0))]
#[benches::case_default_1ch_off1(iter = gain_shapes::<i32>(half_gain(), Route::Default, 1, 1))]
#[benches::case_default_2ch_off0(iter = gain_shapes::<i32>(half_gain(), Route::Default, 2, 0))]
#[benches::case_default_2ch_off1(iter = gain_shapes::<i32>(half_gain(), Route::Default, 2, 1))]
fn native_half_i32(mut work: HalfGain<i32>) -> HalfGain<i32> {
    std::hint::black_box(work.run());
    work
}

fn prepare_half_u32(shape: GainShape) -> HalfGain<u32> {
    prepare_half_gain(shape, half_gain(), 0x8000_04d2, |x| {
        0x8000_0000_u32.wrapping_add_signed(i32::from(x) << 16)
    })
}

#[metabench::benchmark(KERNEL_HALF_U32, "pcm_half_gain_u32", "case", gungraun_setup = prepare_half_u32)]
#[benches::case_scalar_1ch_off0(iter = gain_shapes::<u32>(half_gain(), Route::Scalar, 1, 0))]
#[benches::case_scalar_1ch_off1(iter = gain_shapes::<u32>(half_gain(), Route::Scalar, 1, 1))]
#[benches::case_scalar_2ch_off0(iter = gain_shapes::<u32>(half_gain(), Route::Scalar, 2, 0))]
#[benches::case_scalar_2ch_off1(iter = gain_shapes::<u32>(half_gain(), Route::Scalar, 2, 1))]
#[benches::case_simd_1ch_off0(iter = gain_shapes::<u32>(half_gain(), Route::Simd, 1, 0))]
#[benches::case_simd_1ch_off1(iter = gain_shapes::<u32>(half_gain(), Route::Simd, 1, 1))]
#[benches::case_simd_2ch_off0(iter = gain_shapes::<u32>(half_gain(), Route::Simd, 2, 0))]
#[benches::case_simd_2ch_off1(iter = gain_shapes::<u32>(half_gain(), Route::Simd, 2, 1))]
#[benches::case_default_1ch_off0(iter = gain_shapes::<u32>(half_gain(), Route::Default, 1, 0))]
#[benches::case_default_1ch_off1(iter = gain_shapes::<u32>(half_gain(), Route::Default, 1, 1))]
#[benches::case_default_2ch_off0(iter = gain_shapes::<u32>(half_gain(), Route::Default, 2, 0))]
#[benches::case_default_2ch_off1(iter = gain_shapes::<u32>(half_gain(), Route::Default, 2, 1))]
fn native_half_u32(mut work: HalfGain<u32>) -> HalfGain<u32> {
    std::hint::black_box(work.run());
    work
}

fn prepare_half_i64(shape: GainShape) -> HalfGain<i64> {
    prepare_half_gain(shape, half_gain(), 1_234, |x| i64::from(x) << 48)
}

#[metabench::benchmark(KERNEL_HALF_I64, "pcm_half_gain_i64", "case", gungraun_setup = prepare_half_i64)]
#[benches::case_scalar_1ch_off0(iter = gain_shapes::<i64>(half_gain(), Route::Scalar, 1, 0))]
#[benches::case_scalar_1ch_off1(iter = gain_shapes::<i64>(half_gain(), Route::Scalar, 1, 1))]
#[benches::case_scalar_2ch_off0(iter = gain_shapes::<i64>(half_gain(), Route::Scalar, 2, 0))]
#[benches::case_scalar_2ch_off1(iter = gain_shapes::<i64>(half_gain(), Route::Scalar, 2, 1))]
#[benches::case_simd_1ch_off0(iter = gain_shapes::<i64>(half_gain(), Route::Simd, 1, 0))]
#[benches::case_simd_1ch_off1(iter = gain_shapes::<i64>(half_gain(), Route::Simd, 1, 1))]
#[benches::case_simd_2ch_off0(iter = gain_shapes::<i64>(half_gain(), Route::Simd, 2, 0))]
#[benches::case_simd_2ch_off1(iter = gain_shapes::<i64>(half_gain(), Route::Simd, 2, 1))]
#[benches::case_default_1ch_off0(iter = gain_shapes::<i64>(half_gain(), Route::Default, 1, 0))]
#[benches::case_default_1ch_off1(iter = gain_shapes::<i64>(half_gain(), Route::Default, 1, 1))]
#[benches::case_default_2ch_off0(iter = gain_shapes::<i64>(half_gain(), Route::Default, 2, 0))]
#[benches::case_default_2ch_off1(iter = gain_shapes::<i64>(half_gain(), Route::Default, 2, 1))]
fn native_half_i64(mut work: HalfGain<i64>) -> HalfGain<i64> {
    std::hint::black_box(work.run());
    work
}

fn prepare_half_f32(shape: GainShape) -> HalfGain<f32> {
    prepare_half_gain(shape, GAIN32, POISON32, |x| f32::from(x) / 32_768.0)
}

#[metabench::benchmark(KERNEL_HALF_F32, "pcm_half_gain_f32", "case", gungraun_setup = prepare_half_f32)]
#[benches::case_scalar_1ch_off0(iter = gain_shapes::<f32>(GAIN32, Route::Scalar, 1, 0))]
#[benches::case_scalar_1ch_off1(iter = gain_shapes::<f32>(GAIN32, Route::Scalar, 1, 1))]
#[benches::case_scalar_2ch_off0(iter = gain_shapes::<f32>(GAIN32, Route::Scalar, 2, 0))]
#[benches::case_scalar_2ch_off1(iter = gain_shapes::<f32>(GAIN32, Route::Scalar, 2, 1))]
#[benches::case_simd_1ch_off0(iter = gain_shapes::<f32>(GAIN32, Route::Simd, 1, 0))]
#[benches::case_simd_1ch_off1(iter = gain_shapes::<f32>(GAIN32, Route::Simd, 1, 1))]
#[benches::case_simd_2ch_off0(iter = gain_shapes::<f32>(GAIN32, Route::Simd, 2, 0))]
#[benches::case_simd_2ch_off1(iter = gain_shapes::<f32>(GAIN32, Route::Simd, 2, 1))]
#[benches::case_default_1ch_off0(iter = gain_shapes::<f32>(GAIN32, Route::Default, 1, 0))]
#[benches::case_default_1ch_off1(iter = gain_shapes::<f32>(GAIN32, Route::Default, 1, 1))]
#[benches::case_default_2ch_off0(iter = gain_shapes::<f32>(GAIN32, Route::Default, 2, 0))]
#[benches::case_default_2ch_off1(iter = gain_shapes::<f32>(GAIN32, Route::Default, 2, 1))]
fn native_half_f32(mut work: HalfGain<f32>) -> HalfGain<f32> {
    std::hint::black_box(work.run());
    work
}

fn prepare_half_f64(shape: GainShape) -> HalfGain<f64> {
    prepare_half_gain(shape, GAIN64, 7.0, |x| f64::from(x) / 32_768.0)
}

#[metabench::benchmark(KERNEL_HALF_F64, "pcm_half_gain_f64", "case", gungraun_setup = prepare_half_f64)]
#[benches::case_scalar_1ch_off0(iter = gain_shapes::<f64>(GAIN64, Route::Scalar, 1, 0))]
#[benches::case_scalar_1ch_off1(iter = gain_shapes::<f64>(GAIN64, Route::Scalar, 1, 1))]
#[benches::case_scalar_2ch_off0(iter = gain_shapes::<f64>(GAIN64, Route::Scalar, 2, 0))]
#[benches::case_scalar_2ch_off1(iter = gain_shapes::<f64>(GAIN64, Route::Scalar, 2, 1))]
#[benches::case_simd_1ch_off0(iter = gain_shapes::<f64>(GAIN64, Route::Simd, 1, 0))]
#[benches::case_simd_1ch_off1(iter = gain_shapes::<f64>(GAIN64, Route::Simd, 1, 1))]
#[benches::case_simd_2ch_off0(iter = gain_shapes::<f64>(GAIN64, Route::Simd, 2, 0))]
#[benches::case_simd_2ch_off1(iter = gain_shapes::<f64>(GAIN64, Route::Simd, 2, 1))]
#[benches::case_default_1ch_off0(iter = gain_shapes::<f64>(GAIN64, Route::Default, 1, 0))]
#[benches::case_default_1ch_off1(iter = gain_shapes::<f64>(GAIN64, Route::Default, 1, 1))]
#[benches::case_default_2ch_off0(iter = gain_shapes::<f64>(GAIN64, Route::Default, 2, 0))]
#[benches::case_default_2ch_off1(iter = gain_shapes::<f64>(GAIN64, Route::Default, 2, 1))]
fn native_half_f64(mut work: HalfGain<f64>) -> HalfGain<f64> {
    std::hint::black_box(work.run());
    work
}

fn typed_pcm_comparisons(c: &mut Criterion) {
    bench_layout_f32_pair(c);
    bench_layout::<f32, _>(c, "typed_layout_f32", POISON32, dyadic_f32, false);
    bench_layout::<i16, _>(c, "typed_layout_i16", POISON16, even_i16, false);
    bench_layout::<u16, _>(c, "typed_layout_u16", 34_002, even_u16, false);
    bench_layout::<i32, _>(c, "typed_layout_i32", 1_234, even_i32, false);
    bench_layout::<I24, _>(c, "typed_layout_i24", 1_234, even_i24, false);
    bench_layout::<f64, _>(c, "typed_layout_f64", 7.0, dyadic_f64, true);
    let half = half_gain();
    bench_half_matrix(
        c,
        "pcm_half_gain_i16",
        half,
        prepare_half_i16,
        native_half_i16,
    );
    bench_half_matrix(
        c,
        "pcm_half_gain_u16",
        half,
        prepare_half_u16,
        native_half_u16,
    );
    bench_half_matrix(
        c,
        "pcm_half_gain_i24",
        half,
        prepare_half_i24,
        native_half_i24,
    );
    bench_half_matrix(
        c,
        "pcm_half_gain_u24",
        half,
        prepare_half_u24,
        native_half_u24,
    );
    bench_half_matrix(
        c,
        "pcm_half_gain_i32",
        half,
        prepare_half_i32,
        native_half_i32,
    );
    bench_half_matrix(
        c,
        "pcm_half_gain_u32",
        half,
        prepare_half_u32,
        native_half_u32,
    );
    bench_half_matrix(
        c,
        "pcm_half_gain_i64",
        half,
        prepare_half_i64,
        native_half_i64,
    );
    bench_half_matrix(
        c,
        "pcm_half_gain_f32",
        GAIN32,
        prepare_half_f32,
        native_half_f32,
    );
    bench_half_matrix(
        c,
        "pcm_half_gain_f64",
        GAIN64,
        prepare_half_f64,
        native_half_f64,
    );
    for size in TYPED_SIZES {
        let input = typed_codes::<i16>(&even_i16(size));
        gain_pair(c, "i16", &input, half, |x| {
            Sample::new(x.get() / 2).expect("even half")
        });
        let input = typed_codes::<u16>(&even_u16(size));
        gain_pair(c, "u16", &input, half, |x| {
            let centered = i32::from(x.get()) - 32_768;
            let raw = u16::try_from(32_768 + centered / 2).expect("even u16 half");
            Sample::new(raw).expect("u16 half")
        });
        let input = typed_codes::<I24>(&even_i24(size));
        gain_pair(c, "i24", &input, half, |x| {
            Sample::new(x.get() / 2).expect("even i24 half")
        });
        let input = typed_codes::<U24>(&even_u24(size));
        gain_pair(c, "u24", &input, half, |x| {
            let centered = i64::from(x.get()) - 8_388_608;
            let raw = u32::try_from(8_388_608 + centered / 2).expect("even u24 half");
            Sample::new(raw).expect("u24 half")
        });
        let input = typed_codes::<i32>(&even_i32(size));
        gain_pair(c, "i32", &input, half, |x| {
            Sample::new(x.get() / 2).expect("even i32 half")
        });
        let input = typed_codes::<u32>(&even_u32(size));
        gain_pair(c, "u32", &input, half, |x| {
            let centered = i64::from(x.get()) - 0x8000_0000_i64;
            let raw = u32::try_from(0x8000_0000_i64 + centered / 2).expect("even u32 half");
            Sample::new(raw).expect("u32 half")
        });
        let input = typed_codes::<i64>(&even_i64(size));
        gain_pair(c, "i64", &input, half, |x| {
            Sample::new(x.get() / 2).expect("even i64 half")
        });
        let input = typed_codes::<f32>(&dyadic_f32(size));
        gain_pair(c, "f32", &input, GAIN32, |x| {
            x.checked_scale(GAIN32).expect("finite gain")
        });
        let input = typed_codes::<f64>(&dyadic_f64(size));
        gain_pair(c, "f64", &input, GAIN64, |x| {
            x.checked_scale(GAIN64).expect("finite gain")
        });
    }
}
