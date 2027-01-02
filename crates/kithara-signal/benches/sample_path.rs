use criterion::{BatchSize, BenchmarkId, Criterion, Throughput};
use kithara_bufpool::{HasPool, OverallBudget, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_sample::RawLayoutRepr;
use kithara_signal::{
    AudioChunkInfo, AudioSpec, ChannelLayout, Chunk, Finite, FrameCount, I24, Interleaved,
    InterleavedView, Planar, Sample, SampleRepr, SampleSliceMut, U24, sanitize_sample,
};

mod consts {
    use std::num::NonZeroU32;

    pub(super) const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("nonzero rate");
    pub(super) const FIXTURES: &[(usize, u64)] = &[
        (64, 0xe075_07c1_e365_683e),
        (256, 0xf648_9d61_1ea9_accf),
        (1024, 0xf4eb_2c0f_1d97_4435),
    ];
}

fn fixture_hash(data: &[f32]) -> u64 {
    data.iter()
        .copied()
        .flat_map(f32::to_le_bytes)
        .fold(0xcbf2_9ce4_8422_2325_u64, |a, b| {
            (a ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
}

struct SamplePath {
    raw: Vec<f32>,
    scratch: Vec<f32>,
    spec: AudioSpec,
    frames: FrameCount,
}

impl SamplePath {
    fn prepare(frames: usize) -> Self {
        let raw = (0..frames * 2)
            .map(|i| (f32::from(u8::try_from(i % 23).expect("remainder below 23")) - 11.0) * 0.05)
            .collect();
        Self {
            raw,
            scratch: vec![0.0; (frames - 1) * 2],
            spec: AudioSpec::new(ChannelLayout::unspecified(2), consts::RATE),
            frames: FrameCount::new(frames),
        }
    }

    fn buffers(&mut self) -> (InterleavedView<'_>, &mut [f32]) {
        let view = InterleavedView::new(std::hint::black_box(&self.raw), self.spec, self.frames)
            .expect("stereo fixture")
            .range(1..self.frames.get())
            .expect("retained frames");
        (view, &mut self.scratch)
    }

    fn typed_path(&mut self) {
        let (view, scratch) = self.buffers();
        let samples = view.try_as_samples().expect("finite samples");
        let mut dst =
            SampleSliceMut::<f32, Finite>::try_from_raw_mut(scratch).expect("finite scratch");
        dst.copy_from(samples).expect("matching length");
        dst.checked_scale(0.5).expect("finite scale");
        std::hint::black_box(dst.as_raw().iter().copied().sum::<f32>());
    }

    fn raw_checked_ctrl(&mut self) {
        let (view, scratch) = self.buffers();
        let samples = view.samples();
        assert!(
            samples
                .iter()
                .all(|x| x.is_finite() && (x * 0.5).is_finite())
        );
        for (dst, &x) in scratch.iter_mut().zip(samples) {
            *dst = x * 0.5;
        }
        std::hint::black_box(scratch.iter().copied().sum::<f32>());
    }

    fn raw_sanitize_ctrl(&mut self) {
        let (view, scratch) = self.buffers();
        let samples = view.samples();
        for (dst, &x) in scratch.iter_mut().zip(samples) {
            *dst = sanitize_sample(x) * 0.5;
        }
        std::hint::black_box(scratch.iter().copied().sum::<f32>());
    }
}

fn bench_signal_sample_path(c: &mut Criterion, name: &str) {
    let mut group = c.benchmark_group(name);
    for &(frames, expected) in consts::FIXTURES {
        let mut path = SamplePath::prepare(frames);
        assert_eq!(fixture_hash(&path.raw), expected);
        let id = |op| case_id(name, op, frames);
        group.bench_function(id("typed_path"), |b| b.iter(|| path.typed_path()));
        group.bench_function(id("raw_checked_ctrl"), |b| {
            b.iter(|| path.raw_checked_ctrl());
        });
        group.bench_function(id("raw_sanitize_ctrl"), |b| {
            b.iter(|| path.raw_sanitize_ctrl());
        });
        assert_eq!(fixture_hash(&path.raw), expected);
    }
    group.finish();
}

struct PcmPools<T: SampleRepr>
where
    Sample<T>: Send,
{
    samples: PoolSlot<VecKey<Sample<T>, 8>>,
}

impl<T: SampleRepr> HasPool<VecKey<Sample<T>, 8>> for PcmPools<T>
where
    Sample<T>: Send,
{
    fn __slot(&self) -> &PoolSlot<VecKey<Sample<T>, 8>> {
        &self.samples
    }
}

struct Storage<T: RawLayoutRepr>
where
    Sample<T>: Send,
{
    raw: &'static [T::Raw],
    admitted: Interleaved<'static, T>,
    pools: PoolRegion<PcmPools<T>>,
    chunk: Chunk<T>,
    planar: Planar<T>,
    recycled: Vec<T::Raw>,
}

impl<T: RawLayoutRepr> Storage<T>
where
    Sample<T>: Send,
{
    fn new(raw: &'static [T::Raw], frames: usize) -> Self {
        let pools = PoolRegion::__build(OverallBudget(1 << 20), |context| {
            Ok(PcmPools::<T> {
                samples: context.slot(PoolConfig::builder().max_buffers(8).build())?,
            })
        })
        .expect("benchmark region");
        let spec = AudioSpec::stereo(consts::RATE);
        let count = FrameCount::new(frames);
        let admitted = Interleaved::<T>::try_from_raw(raw, spec, count).expect("admitted fixture");
        let chunk = Self::make_chunk(&pools, admitted);
        let planar = Planar::<T>::new(&pools, spec, count).expect("planes");
        Self {
            raw,
            admitted,
            pools,
            chunk,
            planar,
            recycled: raw.to_vec(),
        }
    }

    fn make_chunk(pools: &PoolRegion<PcmPools<T>>, view: Interleaved<'_, T>) -> Chunk<T> {
        let frames = u32::try_from(view.frames().get()).expect("fixture frames");
        let spec = view.spec();
        let meta = AudioChunkInfo {
            spec,
            frames,
            end_timestamp: spec.duration_for(u64::from(frames)).expect("duration"),
            ..AudioChunkInfo::default()
        };
        let mut samples = pools.get::<VecKey<Sample<T>, 8>>();
        samples.try_reserve(view.samples().len()).expect("capacity");
        samples
            .try_extend(view.samples().iter().copied())
            .expect("samples");
        Chunk::new(meta, samples).expect("chunk")
    }

    fn first_admission(&self) {
        std::hint::black_box(
            Interleaved::<T>::try_from_raw(
                std::hint::black_box(self.raw),
                self.admitted.spec(),
                self.admitted.frames(),
            )
            .expect("admit"),
        );
    }

    fn admitted_range(&self) {
        std::hint::black_box(
            std::hint::black_box(self.admitted)
                .range(1..self.admitted.frames().get())
                .expect("range"),
        );
    }

    fn raw_range(&self) {
        std::hint::black_box(&std::hint::black_box(self.raw)[2..self.admitted.frames().get() * 2]);
    }

    fn active_trim(&mut self) {
        trim(&mut self.chunk);
    }

    fn raw_compact_trim(&mut self) {
        compact(&mut self.recycled);
    }

    fn raw_recycled_capacity(&mut self) {
        self.recycled.clear();
        self.recycled
            .resize(self.raw.len(), T::to_raw(T::EQUILIBRIUM));
        std::hint::black_box(self.recycled.as_slice());
    }

    fn recycled_capacity(&mut self) {
        self.planar.clear();
        self.planar
            .extend_frames(self.admitted.frames())
            .expect("recycled frames");
        std::hint::black_box(self.planar.as_samples());
    }
}

fn trim<T: SampleRepr>(chunk: &mut Chunk<T>) {
    chunk.trim_start(FrameCount::new(1)).expect("trim");
    std::hint::black_box(chunk);
}

fn compact<T: Copy>(samples: &mut Vec<T>) {
    samples.copy_within(2.., 0);
    samples.truncate(samples.len() - 2);
    std::hint::black_box(samples);
}

fn storage_path<T: RawLayoutRepr>(c: &mut Criterion, name: &str, prepare: fn(usize) -> Storage<T>)
where
    Sample<T>: Send,
    T::Raw: PartialEq,
{
    let mut group = c.benchmark_group(name);
    for &(frames, _) in consts::FIXTURES {
        let mut case = prepare(frames);
        let id = |op| case_id(name, op, frames);
        let raw = case.raw;
        let admitted = case.admitted;
        assert_eq!(admitted.samples().as_raw(), raw);
        let carrier_bytes = |samples: usize| {
            Throughput::Bytes(
                u64::try_from(samples * size_of::<Sample<T>>()).expect("carrier bytes"),
            )
        };
        group.throughput(carrier_bytes(raw.len()));
        group.bench_function(id("first_admission"), |b| b.iter(|| case.first_admission()));
        let retained = &raw[2..];
        assert_eq!(
            admitted.range(1..frames).expect("range").samples().as_raw(),
            retained
        );
        group.throughput(carrier_bytes(retained.len()));
        group.bench_function(id("admitted_range"), |b| b.iter(|| case.admitted_range()));
        group.bench_function(id("raw_range"), |b| b.iter(|| case.raw_range()));
        {
            let mut control = raw.to_vec();
            control.swap(0, 1);
            let view = Interleaved::<T>::try_from_raw(&control, admitted.spec(), admitted.frames())
                .expect("control");
            let mut chunk = Storage::make_chunk(&case.pools, view);
            trim(&mut chunk);
            compact(&mut control);
            assert_eq!(control, retained);
            assert_eq!(chunk.samples().expect("trimmed").as_raw(), control);
        }
        group.bench_function(id("active_trim"), |b| {
            b.iter_batched_ref(
                || Storage::make_chunk(&case.pools, admitted),
                trim::<T>,
                BatchSize::PerIteration,
            );
        });
        group.bench_function(id("raw_compact_trim"), |b| {
            b.iter_batched_ref(|| raw.to_vec(), compact, BatchSize::PerIteration);
        });
        let equilibrium = T::to_raw(T::EQUILIBRIUM);
        let capacity = case.recycled.capacity();
        group.throughput(carrier_bytes(raw.len()));
        group.bench_function(id("raw_recycled_capacity"), |b| {
            b.iter(|| case.raw_recycled_capacity());
            assert!(case.recycled.iter().all(|&sample| sample == equilibrium));
        });
        assert_eq!(case.recycled.capacity(), capacity);
        let charged = case.pools.stats().allocated_bytes;
        group.bench_function(id("recycled_capacity"), |b| {
            b.iter(|| case.recycled_capacity());
        });
        assert_eq!(case.pools.stats().allocated_bytes, charged);
        assert!(
            case.planar
                .view()
                .channels()
                .flatten()
                .all(|sample| sample.get() == equilibrium)
        );
    }
    group.finish();
}

fn case_id(group: &str, operation: &str, frames: usize) -> BenchmarkId {
    let path = format!("{group}/{operation}");
    let size = frames.to_string();
    assert!(
        PROBES
            .iter()
            .any(|id| id.group_name() == path && id.benchmark_name() == size)
    );
    BenchmarkId::new(operation, frames)
}

struct Setup;

macro_rules! probe_setup {
    ($id:ident $run:ident, $state:ty) => {
        impl Setup {
            fn $run() -> Box<$state> {
                let frames = $id.benchmark_name().parse().expect("fixture frames");
                Box::new(<$state>::prepare(frames))
            }
        }
    };
}

macro_rules! matrix {
    ($($group:literal, $state:ty {
        $($op:ident => $id64:ident $run64:ident, $id256:ident $run256:ident, $id1024:ident $run1024:ident;)+
    })+) => {
        $($(
            probe_setup!($id64 $run64, $state);
            probe_setup!($id256 $run256, $state);
            probe_setup!($id1024 $run1024, $state);
        )+)+
        const PROBES: &[metabench::BenchmarkIdentity] = &[$($($id64, $id256, $id1024,)+)+];
        metabench::main!(
            criterion = criterion_benchmarks,
            benchmarks = [$($($id64, $id256, $id1024,)+)+],
            allocator = std::alloc::System,
        );
    };
}

macro_rules! formats {
    ($sample:literal $paths:tt $($ty:ty, $group:literal, $values:expr, $ops:tt)+) => {
        $(
            impl Storage<$ty> {
                fn prepare(frames: usize) -> Self {
                    static INPUT: [[<$ty as SampleRepr>::Raw; 2]; 1024] = [$values; 1024];
                    Self::new(INPUT[..frames].as_flattened(), frames)
                }
            }
        )+

        fn criterion_benchmarks(c: &mut Criterion) {
            bench_signal_sample_path(c, $sample);
            $(storage_path(c, $group, Storage::<$ty>::prepare);)+
        }

        matrix! {
            $sample, SamplePath $paths
            $($group, Storage<$ty> $ops)+
        }
    };
}

formats! {
    "signal_sample_path" {
        typed_path => TYPED_64 typed_64, TYPED_256 typed_256, TYPED_1024 typed_1024;
        raw_checked_ctrl => CHECKED_64 checked_64, CHECKED_256 checked_256, CHECKED_1024 checked_1024;
        raw_sanitize_ctrl => SANITIZE_64 sanitize_64, SANITIZE_256 sanitize_256, SANITIZE_1024 sanitize_1024;
    }
    f32, "signal_storage/f32", [-0.0, f32::from_bits(1)], {
        first_admission => F32_ADMIT_64 f32_admit_64, F32_ADMIT_256 f32_admit_256, F32_ADMIT_1024 f32_admit_1024;
        admitted_range => F32_RANGE_64 f32_range_64, F32_RANGE_256 f32_range_256, F32_RANGE_1024 f32_range_1024;
        raw_range => F32_RAW_64 f32_raw_64, F32_RAW_256 f32_raw_256, F32_RAW_1024 f32_raw_1024;
        active_trim => F32_TRIM_64 f32_trim_64, F32_TRIM_256 f32_trim_256, F32_TRIM_1024 f32_trim_1024;
        raw_compact_trim => F32_COMPACT_64 f32_compact_64, F32_COMPACT_256 f32_compact_256, F32_COMPACT_1024 f32_compact_1024;
        raw_recycled_capacity => F32_RESIZE_64 f32_resize_64, F32_RESIZE_256 f32_resize_256, F32_RESIZE_1024 f32_resize_1024;
        recycled_capacity => F32_REUSE_64 f32_reuse_64, F32_REUSE_256 f32_reuse_256, F32_REUSE_1024 f32_reuse_1024;
    }
    f64, "signal_storage/f64", [1.0, f64::from_bits(1.0_f64.to_bits() + 1)], {
        first_admission => F64_ADMIT_64 f64_admit_64, F64_ADMIT_256 f64_admit_256, F64_ADMIT_1024 f64_admit_1024;
        admitted_range => F64_RANGE_64 f64_range_64, F64_RANGE_256 f64_range_256, F64_RANGE_1024 f64_range_1024;
        raw_range => F64_RAW_64 f64_raw_64, F64_RAW_256 f64_raw_256, F64_RAW_1024 f64_raw_1024;
        active_trim => F64_TRIM_64 f64_trim_64, F64_TRIM_256 f64_trim_256, F64_TRIM_1024 f64_trim_1024;
        raw_compact_trim => F64_COMPACT_64 f64_compact_64, F64_COMPACT_256 f64_compact_256, F64_COMPACT_1024 f64_compact_1024;
        raw_recycled_capacity => F64_RESIZE_64 f64_resize_64, F64_RESIZE_256 f64_resize_256, F64_RESIZE_1024 f64_resize_1024;
        recycled_capacity => F64_REUSE_64 f64_reuse_64, F64_REUSE_256 f64_reuse_256, F64_REUSE_1024 f64_reuse_1024;
    }
    i8, "signal_storage/i8", [-127, 126], {
        first_admission => I8_ADMIT_64 i8_admit_64, I8_ADMIT_256 i8_admit_256, I8_ADMIT_1024 i8_admit_1024;
        admitted_range => I8_RANGE_64 i8_range_64, I8_RANGE_256 i8_range_256, I8_RANGE_1024 i8_range_1024;
        raw_range => I8_RAW_64 i8_raw_64, I8_RAW_256 i8_raw_256, I8_RAW_1024 i8_raw_1024;
        active_trim => I8_TRIM_64 i8_trim_64, I8_TRIM_256 i8_trim_256, I8_TRIM_1024 i8_trim_1024;
        raw_compact_trim => I8_COMPACT_64 i8_compact_64, I8_COMPACT_256 i8_compact_256, I8_COMPACT_1024 i8_compact_1024;
        raw_recycled_capacity => I8_RESIZE_64 i8_resize_64, I8_RESIZE_256 i8_resize_256, I8_RESIZE_1024 i8_resize_1024;
        recycled_capacity => I8_REUSE_64 i8_reuse_64, I8_REUSE_256 i8_reuse_256, I8_REUSE_1024 i8_reuse_1024;
    }
    u8, "signal_storage/u8", [1, 254], {
        first_admission => U8_ADMIT_64 u8_admit_64, U8_ADMIT_256 u8_admit_256, U8_ADMIT_1024 u8_admit_1024;
        admitted_range => U8_RANGE_64 u8_range_64, U8_RANGE_256 u8_range_256, U8_RANGE_1024 u8_range_1024;
        raw_range => U8_RAW_64 u8_raw_64, U8_RAW_256 u8_raw_256, U8_RAW_1024 u8_raw_1024;
        active_trim => U8_TRIM_64 u8_trim_64, U8_TRIM_256 u8_trim_256, U8_TRIM_1024 u8_trim_1024;
        raw_compact_trim => U8_COMPACT_64 u8_compact_64, U8_COMPACT_256 u8_compact_256, U8_COMPACT_1024 u8_compact_1024;
        raw_recycled_capacity => U8_RESIZE_64 u8_resize_64, U8_RESIZE_256 u8_resize_256, U8_RESIZE_1024 u8_resize_1024;
        recycled_capacity => U8_REUSE_64 u8_reuse_64, U8_REUSE_256 u8_reuse_256, U8_REUSE_1024 u8_reuse_1024;
    }
    i16, "signal_storage/i16", [-32_767, 32_766], {
        first_admission => I16_ADMIT_64 i16_admit_64, I16_ADMIT_256 i16_admit_256, I16_ADMIT_1024 i16_admit_1024;
        admitted_range => I16_RANGE_64 i16_range_64, I16_RANGE_256 i16_range_256, I16_RANGE_1024 i16_range_1024;
        raw_range => I16_RAW_64 i16_raw_64, I16_RAW_256 i16_raw_256, I16_RAW_1024 i16_raw_1024;
        active_trim => I16_TRIM_64 i16_trim_64, I16_TRIM_256 i16_trim_256, I16_TRIM_1024 i16_trim_1024;
        raw_compact_trim => I16_COMPACT_64 i16_compact_64, I16_COMPACT_256 i16_compact_256, I16_COMPACT_1024 i16_compact_1024;
        raw_recycled_capacity => I16_RESIZE_64 i16_resize_64, I16_RESIZE_256 i16_resize_256, I16_RESIZE_1024 i16_resize_1024;
        recycled_capacity => I16_REUSE_64 i16_reuse_64, I16_REUSE_256 i16_reuse_256, I16_REUSE_1024 i16_reuse_1024;
    }
    u16, "signal_storage/u16", [1, 65_534], {
        first_admission => U16_ADMIT_64 u16_admit_64, U16_ADMIT_256 u16_admit_256, U16_ADMIT_1024 u16_admit_1024;
        admitted_range => U16_RANGE_64 u16_range_64, U16_RANGE_256 u16_range_256, U16_RANGE_1024 u16_range_1024;
        raw_range => U16_RAW_64 u16_raw_64, U16_RAW_256 u16_raw_256, U16_RAW_1024 u16_raw_1024;
        active_trim => U16_TRIM_64 u16_trim_64, U16_TRIM_256 u16_trim_256, U16_TRIM_1024 u16_trim_1024;
        raw_compact_trim => U16_COMPACT_64 u16_compact_64, U16_COMPACT_256 u16_compact_256, U16_COMPACT_1024 u16_compact_1024;
        raw_recycled_capacity => U16_RESIZE_64 u16_resize_64, U16_RESIZE_256 u16_resize_256, U16_RESIZE_1024 u16_resize_1024;
        recycled_capacity => U16_REUSE_64 u16_reuse_64, U16_REUSE_256 u16_reuse_256, U16_REUSE_1024 u16_reuse_1024;
    }
    I24, "signal_storage/i24", [-8_388_607, 8_388_606], {
        first_admission => I24_ADMIT_64 i24_admit_64, I24_ADMIT_256 i24_admit_256, I24_ADMIT_1024 i24_admit_1024;
        admitted_range => I24_RANGE_64 i24_range_64, I24_RANGE_256 i24_range_256, I24_RANGE_1024 i24_range_1024;
        raw_range => I24_RAW_64 i24_raw_64, I24_RAW_256 i24_raw_256, I24_RAW_1024 i24_raw_1024;
        active_trim => I24_TRIM_64 i24_trim_64, I24_TRIM_256 i24_trim_256, I24_TRIM_1024 i24_trim_1024;
        raw_compact_trim => I24_COMPACT_64 i24_compact_64, I24_COMPACT_256 i24_compact_256, I24_COMPACT_1024 i24_compact_1024;
        raw_recycled_capacity => I24_RESIZE_64 i24_resize_64, I24_RESIZE_256 i24_resize_256, I24_RESIZE_1024 i24_resize_1024;
        recycled_capacity => I24_REUSE_64 i24_reuse_64, I24_REUSE_256 i24_reuse_256, I24_REUSE_1024 i24_reuse_1024;
    }
    U24, "signal_storage/u24", [1, 16_777_214], {
        first_admission => U24_ADMIT_64 u24_admit_64, U24_ADMIT_256 u24_admit_256, U24_ADMIT_1024 u24_admit_1024;
        admitted_range => U24_RANGE_64 u24_range_64, U24_RANGE_256 u24_range_256, U24_RANGE_1024 u24_range_1024;
        raw_range => U24_RAW_64 u24_raw_64, U24_RAW_256 u24_raw_256, U24_RAW_1024 u24_raw_1024;
        active_trim => U24_TRIM_64 u24_trim_64, U24_TRIM_256 u24_trim_256, U24_TRIM_1024 u24_trim_1024;
        raw_compact_trim => U24_COMPACT_64 u24_compact_64, U24_COMPACT_256 u24_compact_256, U24_COMPACT_1024 u24_compact_1024;
        raw_recycled_capacity => U24_RESIZE_64 u24_resize_64, U24_RESIZE_256 u24_resize_256, U24_RESIZE_1024 u24_resize_1024;
        recycled_capacity => U24_REUSE_64 u24_reuse_64, U24_REUSE_256 u24_reuse_256, U24_REUSE_1024 u24_reuse_1024;
    }
    i32, "signal_storage/i32", [i32::MIN + 1, i32::MAX - 1], {
        first_admission => I32_ADMIT_64 i32_admit_64, I32_ADMIT_256 i32_admit_256, I32_ADMIT_1024 i32_admit_1024;
        admitted_range => I32_RANGE_64 i32_range_64, I32_RANGE_256 i32_range_256, I32_RANGE_1024 i32_range_1024;
        raw_range => I32_RAW_64 i32_raw_64, I32_RAW_256 i32_raw_256, I32_RAW_1024 i32_raw_1024;
        active_trim => I32_TRIM_64 i32_trim_64, I32_TRIM_256 i32_trim_256, I32_TRIM_1024 i32_trim_1024;
        raw_compact_trim => I32_COMPACT_64 i32_compact_64, I32_COMPACT_256 i32_compact_256, I32_COMPACT_1024 i32_compact_1024;
        raw_recycled_capacity => I32_RESIZE_64 i32_resize_64, I32_RESIZE_256 i32_resize_256, I32_RESIZE_1024 i32_resize_1024;
        recycled_capacity => I32_REUSE_64 i32_reuse_64, I32_REUSE_256 i32_reuse_256, I32_REUSE_1024 i32_reuse_1024;
    }
    u32, "signal_storage/u32", [1, u32::MAX - 1], {
        first_admission => U32_ADMIT_64 u32_admit_64, U32_ADMIT_256 u32_admit_256, U32_ADMIT_1024 u32_admit_1024;
        admitted_range => U32_RANGE_64 u32_range_64, U32_RANGE_256 u32_range_256, U32_RANGE_1024 u32_range_1024;
        raw_range => U32_RAW_64 u32_raw_64, U32_RAW_256 u32_raw_256, U32_RAW_1024 u32_raw_1024;
        active_trim => U32_TRIM_64 u32_trim_64, U32_TRIM_256 u32_trim_256, U32_TRIM_1024 u32_trim_1024;
        raw_compact_trim => U32_COMPACT_64 u32_compact_64, U32_COMPACT_256 u32_compact_256, U32_COMPACT_1024 u32_compact_1024;
        raw_recycled_capacity => U32_RESIZE_64 u32_resize_64, U32_RESIZE_256 u32_resize_256, U32_RESIZE_1024 u32_resize_1024;
        recycled_capacity => U32_REUSE_64 u32_reuse_64, U32_REUSE_256 u32_reuse_256, U32_REUSE_1024 u32_reuse_1024;
    }
    i64, "signal_storage/i64", [i64::MAX - 1, i64::MAX], {
        first_admission => I64_ADMIT_64 i64_admit_64, I64_ADMIT_256 i64_admit_256, I64_ADMIT_1024 i64_admit_1024;
        admitted_range => I64_RANGE_64 i64_range_64, I64_RANGE_256 i64_range_256, I64_RANGE_1024 i64_range_1024;
        raw_range => I64_RAW_64 i64_raw_64, I64_RAW_256 i64_raw_256, I64_RAW_1024 i64_raw_1024;
        active_trim => I64_TRIM_64 i64_trim_64, I64_TRIM_256 i64_trim_256, I64_TRIM_1024 i64_trim_1024;
        raw_compact_trim => I64_COMPACT_64 i64_compact_64, I64_COMPACT_256 i64_compact_256, I64_COMPACT_1024 i64_compact_1024;
        raw_recycled_capacity => I64_RESIZE_64 i64_resize_64, I64_RESIZE_256 i64_resize_256, I64_RESIZE_1024 i64_resize_1024;
        recycled_capacity => I64_REUSE_64 i64_reuse_64, I64_REUSE_256 i64_reuse_256, I64_REUSE_1024 i64_reuse_1024;
    }
    u64, "signal_storage/u64", [u64::MAX - 1, u64::MAX], {
        first_admission => U64_ADMIT_64 u64_admit_64, U64_ADMIT_256 u64_admit_256, U64_ADMIT_1024 u64_admit_1024;
        admitted_range => U64_RANGE_64 u64_range_64, U64_RANGE_256 u64_range_256, U64_RANGE_1024 u64_range_1024;
        raw_range => U64_RAW_64 u64_raw_64, U64_RAW_256 u64_raw_256, U64_RAW_1024 u64_raw_1024;
        active_trim => U64_TRIM_64 u64_trim_64, U64_TRIM_256 u64_trim_256, U64_TRIM_1024 u64_trim_1024;
        raw_compact_trim => U64_COMPACT_64 u64_compact_64, U64_COMPACT_256 u64_compact_256, U64_COMPACT_1024 u64_compact_1024;
        raw_recycled_capacity => U64_RESIZE_64 u64_resize_64, U64_RESIZE_256 u64_resize_256, U64_RESIZE_1024 u64_resize_1024;
        recycled_capacity => U64_REUSE_64 u64_reuse_64, U64_REUSE_256 u64_reuse_256, U64_REUSE_1024 u64_reuse_1024;
    }
}

#[metabench::benchmark(TYPED_64, "signal_sample_path/typed_path", "64", gungraun_setup = Setup::typed_64)]
fn typed_64(mut input: Box<SamplePath>) -> Box<SamplePath> {
    input.as_mut().typed_path();
    input
}

#[metabench::benchmark(TYPED_256, "signal_sample_path/typed_path", "256", gungraun_setup = Setup::typed_256)]
fn typed_256(mut input: Box<SamplePath>) -> Box<SamplePath> {
    input.as_mut().typed_path();
    input
}

#[metabench::benchmark(TYPED_1024, "signal_sample_path/typed_path", "1024", gungraun_setup = Setup::typed_1024)]
fn typed_1024(mut input: Box<SamplePath>) -> Box<SamplePath> {
    input.as_mut().typed_path();
    input
}

#[metabench::benchmark(CHECKED_64, "signal_sample_path/raw_checked_ctrl", "64", gungraun_setup = Setup::checked_64)]
fn checked_64(mut input: Box<SamplePath>) -> Box<SamplePath> {
    input.as_mut().raw_checked_ctrl();
    input
}

#[metabench::benchmark(CHECKED_256, "signal_sample_path/raw_checked_ctrl", "256", gungraun_setup = Setup::checked_256)]
fn checked_256(mut input: Box<SamplePath>) -> Box<SamplePath> {
    input.as_mut().raw_checked_ctrl();
    input
}

#[metabench::benchmark(CHECKED_1024, "signal_sample_path/raw_checked_ctrl", "1024", gungraun_setup = Setup::checked_1024)]
fn checked_1024(mut input: Box<SamplePath>) -> Box<SamplePath> {
    input.as_mut().raw_checked_ctrl();
    input
}

#[metabench::benchmark(SANITIZE_64, "signal_sample_path/raw_sanitize_ctrl", "64", gungraun_setup = Setup::sanitize_64)]
fn sanitize_64(mut input: Box<SamplePath>) -> Box<SamplePath> {
    input.as_mut().raw_sanitize_ctrl();
    input
}

#[metabench::benchmark(SANITIZE_256, "signal_sample_path/raw_sanitize_ctrl", "256", gungraun_setup = Setup::sanitize_256)]
fn sanitize_256(mut input: Box<SamplePath>) -> Box<SamplePath> {
    input.as_mut().raw_sanitize_ctrl();
    input
}

#[metabench::benchmark(SANITIZE_1024, "signal_sample_path/raw_sanitize_ctrl", "1024", gungraun_setup = Setup::sanitize_1024)]
fn sanitize_1024(mut input: Box<SamplePath>) -> Box<SamplePath> {
    input.as_mut().raw_sanitize_ctrl();
    input
}

#[metabench::benchmark(F32_ADMIT_64, "signal_storage/f32/first_admission", "64", gungraun_setup = Setup::f32_admit_64)]
fn f32_admit_64(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(F32_ADMIT_256, "signal_storage/f32/first_admission", "256", gungraun_setup = Setup::f32_admit_256)]
fn f32_admit_256(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(F32_ADMIT_1024, "signal_storage/f32/first_admission", "1024", gungraun_setup = Setup::f32_admit_1024)]
fn f32_admit_1024(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(F32_RANGE_64, "signal_storage/f32/admitted_range", "64", gungraun_setup = Setup::f32_range_64)]
fn f32_range_64(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(F32_RANGE_256, "signal_storage/f32/admitted_range", "256", gungraun_setup = Setup::f32_range_256)]
fn f32_range_256(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(F32_RANGE_1024, "signal_storage/f32/admitted_range", "1024", gungraun_setup = Setup::f32_range_1024)]
fn f32_range_1024(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(F32_RAW_64, "signal_storage/f32/raw_range", "64", gungraun_setup = Setup::f32_raw_64)]
fn f32_raw_64(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(F32_RAW_256, "signal_storage/f32/raw_range", "256", gungraun_setup = Setup::f32_raw_256)]
fn f32_raw_256(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(F32_RAW_1024, "signal_storage/f32/raw_range", "1024", gungraun_setup = Setup::f32_raw_1024)]
fn f32_raw_1024(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(F32_TRIM_64, "signal_storage/f32/active_trim", "64", gungraun_setup = Setup::f32_trim_64)]
fn f32_trim_64(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(F32_TRIM_256, "signal_storage/f32/active_trim", "256", gungraun_setup = Setup::f32_trim_256)]
fn f32_trim_256(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(F32_TRIM_1024, "signal_storage/f32/active_trim", "1024", gungraun_setup = Setup::f32_trim_1024)]
fn f32_trim_1024(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(F32_COMPACT_64, "signal_storage/f32/raw_compact_trim", "64", gungraun_setup = Setup::f32_compact_64)]
fn f32_compact_64(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(F32_COMPACT_256, "signal_storage/f32/raw_compact_trim", "256", gungraun_setup = Setup::f32_compact_256)]
fn f32_compact_256(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(F32_COMPACT_1024, "signal_storage/f32/raw_compact_trim", "1024", gungraun_setup = Setup::f32_compact_1024)]
fn f32_compact_1024(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(F32_RESIZE_64, "signal_storage/f32/raw_recycled_capacity", "64", gungraun_setup = Setup::f32_resize_64)]
fn f32_resize_64(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(F32_RESIZE_256, "signal_storage/f32/raw_recycled_capacity", "256", gungraun_setup = Setup::f32_resize_256)]
fn f32_resize_256(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(F32_RESIZE_1024, "signal_storage/f32/raw_recycled_capacity", "1024", gungraun_setup = Setup::f32_resize_1024)]
fn f32_resize_1024(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(F32_REUSE_64, "signal_storage/f32/recycled_capacity", "64", gungraun_setup = Setup::f32_reuse_64)]
fn f32_reuse_64(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(F32_REUSE_256, "signal_storage/f32/recycled_capacity", "256", gungraun_setup = Setup::f32_reuse_256)]
fn f32_reuse_256(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(F32_REUSE_1024, "signal_storage/f32/recycled_capacity", "1024", gungraun_setup = Setup::f32_reuse_1024)]
fn f32_reuse_1024(mut input: Box<Storage<f32>>) -> Box<Storage<f32>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(F64_ADMIT_64, "signal_storage/f64/first_admission", "64", gungraun_setup = Setup::f64_admit_64)]
fn f64_admit_64(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(F64_ADMIT_256, "signal_storage/f64/first_admission", "256", gungraun_setup = Setup::f64_admit_256)]
fn f64_admit_256(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(F64_ADMIT_1024, "signal_storage/f64/first_admission", "1024", gungraun_setup = Setup::f64_admit_1024)]
fn f64_admit_1024(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(F64_RANGE_64, "signal_storage/f64/admitted_range", "64", gungraun_setup = Setup::f64_range_64)]
fn f64_range_64(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(F64_RANGE_256, "signal_storage/f64/admitted_range", "256", gungraun_setup = Setup::f64_range_256)]
fn f64_range_256(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(F64_RANGE_1024, "signal_storage/f64/admitted_range", "1024", gungraun_setup = Setup::f64_range_1024)]
fn f64_range_1024(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(F64_RAW_64, "signal_storage/f64/raw_range", "64", gungraun_setup = Setup::f64_raw_64)]
fn f64_raw_64(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(F64_RAW_256, "signal_storage/f64/raw_range", "256", gungraun_setup = Setup::f64_raw_256)]
fn f64_raw_256(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(F64_RAW_1024, "signal_storage/f64/raw_range", "1024", gungraun_setup = Setup::f64_raw_1024)]
fn f64_raw_1024(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(F64_TRIM_64, "signal_storage/f64/active_trim", "64", gungraun_setup = Setup::f64_trim_64)]
fn f64_trim_64(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(F64_TRIM_256, "signal_storage/f64/active_trim", "256", gungraun_setup = Setup::f64_trim_256)]
fn f64_trim_256(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(F64_TRIM_1024, "signal_storage/f64/active_trim", "1024", gungraun_setup = Setup::f64_trim_1024)]
fn f64_trim_1024(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(F64_COMPACT_64, "signal_storage/f64/raw_compact_trim", "64", gungraun_setup = Setup::f64_compact_64)]
fn f64_compact_64(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(F64_COMPACT_256, "signal_storage/f64/raw_compact_trim", "256", gungraun_setup = Setup::f64_compact_256)]
fn f64_compact_256(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(F64_COMPACT_1024, "signal_storage/f64/raw_compact_trim", "1024", gungraun_setup = Setup::f64_compact_1024)]
fn f64_compact_1024(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(F64_RESIZE_64, "signal_storage/f64/raw_recycled_capacity", "64", gungraun_setup = Setup::f64_resize_64)]
fn f64_resize_64(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(F64_RESIZE_256, "signal_storage/f64/raw_recycled_capacity", "256", gungraun_setup = Setup::f64_resize_256)]
fn f64_resize_256(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(F64_RESIZE_1024, "signal_storage/f64/raw_recycled_capacity", "1024", gungraun_setup = Setup::f64_resize_1024)]
fn f64_resize_1024(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(F64_REUSE_64, "signal_storage/f64/recycled_capacity", "64", gungraun_setup = Setup::f64_reuse_64)]
fn f64_reuse_64(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(F64_REUSE_256, "signal_storage/f64/recycled_capacity", "256", gungraun_setup = Setup::f64_reuse_256)]
fn f64_reuse_256(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(F64_REUSE_1024, "signal_storage/f64/recycled_capacity", "1024", gungraun_setup = Setup::f64_reuse_1024)]
fn f64_reuse_1024(mut input: Box<Storage<f64>>) -> Box<Storage<f64>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I8_ADMIT_64, "signal_storage/i8/first_admission", "64", gungraun_setup = Setup::i8_admit_64)]
fn i8_admit_64(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I8_ADMIT_256, "signal_storage/i8/first_admission", "256", gungraun_setup = Setup::i8_admit_256)]
fn i8_admit_256(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I8_ADMIT_1024, "signal_storage/i8/first_admission", "1024", gungraun_setup = Setup::i8_admit_1024)]
fn i8_admit_1024(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I8_RANGE_64, "signal_storage/i8/admitted_range", "64", gungraun_setup = Setup::i8_range_64)]
fn i8_range_64(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I8_RANGE_256, "signal_storage/i8/admitted_range", "256", gungraun_setup = Setup::i8_range_256)]
fn i8_range_256(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I8_RANGE_1024, "signal_storage/i8/admitted_range", "1024", gungraun_setup = Setup::i8_range_1024)]
fn i8_range_1024(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I8_RAW_64, "signal_storage/i8/raw_range", "64", gungraun_setup = Setup::i8_raw_64)]
fn i8_raw_64(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I8_RAW_256, "signal_storage/i8/raw_range", "256", gungraun_setup = Setup::i8_raw_256)]
fn i8_raw_256(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I8_RAW_1024, "signal_storage/i8/raw_range", "1024", gungraun_setup = Setup::i8_raw_1024)]
fn i8_raw_1024(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I8_TRIM_64, "signal_storage/i8/active_trim", "64", gungraun_setup = Setup::i8_trim_64)]
fn i8_trim_64(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I8_TRIM_256, "signal_storage/i8/active_trim", "256", gungraun_setup = Setup::i8_trim_256)]
fn i8_trim_256(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I8_TRIM_1024, "signal_storage/i8/active_trim", "1024", gungraun_setup = Setup::i8_trim_1024)]
fn i8_trim_1024(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I8_COMPACT_64, "signal_storage/i8/raw_compact_trim", "64", gungraun_setup = Setup::i8_compact_64)]
fn i8_compact_64(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I8_COMPACT_256, "signal_storage/i8/raw_compact_trim", "256", gungraun_setup = Setup::i8_compact_256)]
fn i8_compact_256(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I8_COMPACT_1024, "signal_storage/i8/raw_compact_trim", "1024", gungraun_setup = Setup::i8_compact_1024)]
fn i8_compact_1024(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I8_RESIZE_64, "signal_storage/i8/raw_recycled_capacity", "64", gungraun_setup = Setup::i8_resize_64)]
fn i8_resize_64(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I8_RESIZE_256, "signal_storage/i8/raw_recycled_capacity", "256", gungraun_setup = Setup::i8_resize_256)]
fn i8_resize_256(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I8_RESIZE_1024, "signal_storage/i8/raw_recycled_capacity", "1024", gungraun_setup = Setup::i8_resize_1024)]
fn i8_resize_1024(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I8_REUSE_64, "signal_storage/i8/recycled_capacity", "64", gungraun_setup = Setup::i8_reuse_64)]
fn i8_reuse_64(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I8_REUSE_256, "signal_storage/i8/recycled_capacity", "256", gungraun_setup = Setup::i8_reuse_256)]
fn i8_reuse_256(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I8_REUSE_1024, "signal_storage/i8/recycled_capacity", "1024", gungraun_setup = Setup::i8_reuse_1024)]
fn i8_reuse_1024(mut input: Box<Storage<i8>>) -> Box<Storage<i8>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U8_ADMIT_64, "signal_storage/u8/first_admission", "64", gungraun_setup = Setup::u8_admit_64)]
fn u8_admit_64(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U8_ADMIT_256, "signal_storage/u8/first_admission", "256", gungraun_setup = Setup::u8_admit_256)]
fn u8_admit_256(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U8_ADMIT_1024, "signal_storage/u8/first_admission", "1024", gungraun_setup = Setup::u8_admit_1024)]
fn u8_admit_1024(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U8_RANGE_64, "signal_storage/u8/admitted_range", "64", gungraun_setup = Setup::u8_range_64)]
fn u8_range_64(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U8_RANGE_256, "signal_storage/u8/admitted_range", "256", gungraun_setup = Setup::u8_range_256)]
fn u8_range_256(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U8_RANGE_1024, "signal_storage/u8/admitted_range", "1024", gungraun_setup = Setup::u8_range_1024)]
fn u8_range_1024(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U8_RAW_64, "signal_storage/u8/raw_range", "64", gungraun_setup = Setup::u8_raw_64)]
fn u8_raw_64(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U8_RAW_256, "signal_storage/u8/raw_range", "256", gungraun_setup = Setup::u8_raw_256)]
fn u8_raw_256(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U8_RAW_1024, "signal_storage/u8/raw_range", "1024", gungraun_setup = Setup::u8_raw_1024)]
fn u8_raw_1024(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U8_TRIM_64, "signal_storage/u8/active_trim", "64", gungraun_setup = Setup::u8_trim_64)]
fn u8_trim_64(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U8_TRIM_256, "signal_storage/u8/active_trim", "256", gungraun_setup = Setup::u8_trim_256)]
fn u8_trim_256(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U8_TRIM_1024, "signal_storage/u8/active_trim", "1024", gungraun_setup = Setup::u8_trim_1024)]
fn u8_trim_1024(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U8_COMPACT_64, "signal_storage/u8/raw_compact_trim", "64", gungraun_setup = Setup::u8_compact_64)]
fn u8_compact_64(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U8_COMPACT_256, "signal_storage/u8/raw_compact_trim", "256", gungraun_setup = Setup::u8_compact_256)]
fn u8_compact_256(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U8_COMPACT_1024, "signal_storage/u8/raw_compact_trim", "1024", gungraun_setup = Setup::u8_compact_1024)]
fn u8_compact_1024(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U8_RESIZE_64, "signal_storage/u8/raw_recycled_capacity", "64", gungraun_setup = Setup::u8_resize_64)]
fn u8_resize_64(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U8_RESIZE_256, "signal_storage/u8/raw_recycled_capacity", "256", gungraun_setup = Setup::u8_resize_256)]
fn u8_resize_256(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U8_RESIZE_1024, "signal_storage/u8/raw_recycled_capacity", "1024", gungraun_setup = Setup::u8_resize_1024)]
fn u8_resize_1024(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U8_REUSE_64, "signal_storage/u8/recycled_capacity", "64", gungraun_setup = Setup::u8_reuse_64)]
fn u8_reuse_64(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U8_REUSE_256, "signal_storage/u8/recycled_capacity", "256", gungraun_setup = Setup::u8_reuse_256)]
fn u8_reuse_256(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U8_REUSE_1024, "signal_storage/u8/recycled_capacity", "1024", gungraun_setup = Setup::u8_reuse_1024)]
fn u8_reuse_1024(mut input: Box<Storage<u8>>) -> Box<Storage<u8>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I16_ADMIT_64, "signal_storage/i16/first_admission", "64", gungraun_setup = Setup::i16_admit_64)]
fn i16_admit_64(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I16_ADMIT_256, "signal_storage/i16/first_admission", "256", gungraun_setup = Setup::i16_admit_256)]
fn i16_admit_256(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I16_ADMIT_1024, "signal_storage/i16/first_admission", "1024", gungraun_setup = Setup::i16_admit_1024)]
fn i16_admit_1024(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I16_RANGE_64, "signal_storage/i16/admitted_range", "64", gungraun_setup = Setup::i16_range_64)]
fn i16_range_64(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I16_RANGE_256, "signal_storage/i16/admitted_range", "256", gungraun_setup = Setup::i16_range_256)]
fn i16_range_256(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I16_RANGE_1024, "signal_storage/i16/admitted_range", "1024", gungraun_setup = Setup::i16_range_1024)]
fn i16_range_1024(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I16_RAW_64, "signal_storage/i16/raw_range", "64", gungraun_setup = Setup::i16_raw_64)]
fn i16_raw_64(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I16_RAW_256, "signal_storage/i16/raw_range", "256", gungraun_setup = Setup::i16_raw_256)]
fn i16_raw_256(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I16_RAW_1024, "signal_storage/i16/raw_range", "1024", gungraun_setup = Setup::i16_raw_1024)]
fn i16_raw_1024(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I16_TRIM_64, "signal_storage/i16/active_trim", "64", gungraun_setup = Setup::i16_trim_64)]
fn i16_trim_64(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I16_TRIM_256, "signal_storage/i16/active_trim", "256", gungraun_setup = Setup::i16_trim_256)]
fn i16_trim_256(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I16_TRIM_1024, "signal_storage/i16/active_trim", "1024", gungraun_setup = Setup::i16_trim_1024)]
fn i16_trim_1024(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I16_COMPACT_64, "signal_storage/i16/raw_compact_trim", "64", gungraun_setup = Setup::i16_compact_64)]
fn i16_compact_64(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I16_COMPACT_256, "signal_storage/i16/raw_compact_trim", "256", gungraun_setup = Setup::i16_compact_256)]
fn i16_compact_256(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I16_COMPACT_1024, "signal_storage/i16/raw_compact_trim", "1024", gungraun_setup = Setup::i16_compact_1024)]
fn i16_compact_1024(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I16_RESIZE_64, "signal_storage/i16/raw_recycled_capacity", "64", gungraun_setup = Setup::i16_resize_64)]
fn i16_resize_64(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I16_RESIZE_256, "signal_storage/i16/raw_recycled_capacity", "256", gungraun_setup = Setup::i16_resize_256)]
fn i16_resize_256(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I16_RESIZE_1024, "signal_storage/i16/raw_recycled_capacity", "1024", gungraun_setup = Setup::i16_resize_1024)]
fn i16_resize_1024(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I16_REUSE_64, "signal_storage/i16/recycled_capacity", "64", gungraun_setup = Setup::i16_reuse_64)]
fn i16_reuse_64(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I16_REUSE_256, "signal_storage/i16/recycled_capacity", "256", gungraun_setup = Setup::i16_reuse_256)]
fn i16_reuse_256(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I16_REUSE_1024, "signal_storage/i16/recycled_capacity", "1024", gungraun_setup = Setup::i16_reuse_1024)]
fn i16_reuse_1024(mut input: Box<Storage<i16>>) -> Box<Storage<i16>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U16_ADMIT_64, "signal_storage/u16/first_admission", "64", gungraun_setup = Setup::u16_admit_64)]
fn u16_admit_64(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U16_ADMIT_256, "signal_storage/u16/first_admission", "256", gungraun_setup = Setup::u16_admit_256)]
fn u16_admit_256(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U16_ADMIT_1024, "signal_storage/u16/first_admission", "1024", gungraun_setup = Setup::u16_admit_1024)]
fn u16_admit_1024(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U16_RANGE_64, "signal_storage/u16/admitted_range", "64", gungraun_setup = Setup::u16_range_64)]
fn u16_range_64(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U16_RANGE_256, "signal_storage/u16/admitted_range", "256", gungraun_setup = Setup::u16_range_256)]
fn u16_range_256(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U16_RANGE_1024, "signal_storage/u16/admitted_range", "1024", gungraun_setup = Setup::u16_range_1024)]
fn u16_range_1024(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U16_RAW_64, "signal_storage/u16/raw_range", "64", gungraun_setup = Setup::u16_raw_64)]
fn u16_raw_64(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U16_RAW_256, "signal_storage/u16/raw_range", "256", gungraun_setup = Setup::u16_raw_256)]
fn u16_raw_256(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U16_RAW_1024, "signal_storage/u16/raw_range", "1024", gungraun_setup = Setup::u16_raw_1024)]
fn u16_raw_1024(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U16_TRIM_64, "signal_storage/u16/active_trim", "64", gungraun_setup = Setup::u16_trim_64)]
fn u16_trim_64(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U16_TRIM_256, "signal_storage/u16/active_trim", "256", gungraun_setup = Setup::u16_trim_256)]
fn u16_trim_256(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U16_TRIM_1024, "signal_storage/u16/active_trim", "1024", gungraun_setup = Setup::u16_trim_1024)]
fn u16_trim_1024(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U16_COMPACT_64, "signal_storage/u16/raw_compact_trim", "64", gungraun_setup = Setup::u16_compact_64)]
fn u16_compact_64(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U16_COMPACT_256, "signal_storage/u16/raw_compact_trim", "256", gungraun_setup = Setup::u16_compact_256)]
fn u16_compact_256(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U16_COMPACT_1024, "signal_storage/u16/raw_compact_trim", "1024", gungraun_setup = Setup::u16_compact_1024)]
fn u16_compact_1024(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U16_RESIZE_64, "signal_storage/u16/raw_recycled_capacity", "64", gungraun_setup = Setup::u16_resize_64)]
fn u16_resize_64(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U16_RESIZE_256, "signal_storage/u16/raw_recycled_capacity", "256", gungraun_setup = Setup::u16_resize_256)]
fn u16_resize_256(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U16_RESIZE_1024, "signal_storage/u16/raw_recycled_capacity", "1024", gungraun_setup = Setup::u16_resize_1024)]
fn u16_resize_1024(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U16_REUSE_64, "signal_storage/u16/recycled_capacity", "64", gungraun_setup = Setup::u16_reuse_64)]
fn u16_reuse_64(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U16_REUSE_256, "signal_storage/u16/recycled_capacity", "256", gungraun_setup = Setup::u16_reuse_256)]
fn u16_reuse_256(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U16_REUSE_1024, "signal_storage/u16/recycled_capacity", "1024", gungraun_setup = Setup::u16_reuse_1024)]
fn u16_reuse_1024(mut input: Box<Storage<u16>>) -> Box<Storage<u16>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I24_ADMIT_64, "signal_storage/i24/first_admission", "64", gungraun_setup = Setup::i24_admit_64)]
fn i24_admit_64(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I24_ADMIT_256, "signal_storage/i24/first_admission", "256", gungraun_setup = Setup::i24_admit_256)]
fn i24_admit_256(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I24_ADMIT_1024, "signal_storage/i24/first_admission", "1024", gungraun_setup = Setup::i24_admit_1024)]
fn i24_admit_1024(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I24_RANGE_64, "signal_storage/i24/admitted_range", "64", gungraun_setup = Setup::i24_range_64)]
fn i24_range_64(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I24_RANGE_256, "signal_storage/i24/admitted_range", "256", gungraun_setup = Setup::i24_range_256)]
fn i24_range_256(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I24_RANGE_1024, "signal_storage/i24/admitted_range", "1024", gungraun_setup = Setup::i24_range_1024)]
fn i24_range_1024(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I24_RAW_64, "signal_storage/i24/raw_range", "64", gungraun_setup = Setup::i24_raw_64)]
fn i24_raw_64(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I24_RAW_256, "signal_storage/i24/raw_range", "256", gungraun_setup = Setup::i24_raw_256)]
fn i24_raw_256(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I24_RAW_1024, "signal_storage/i24/raw_range", "1024", gungraun_setup = Setup::i24_raw_1024)]
fn i24_raw_1024(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I24_TRIM_64, "signal_storage/i24/active_trim", "64", gungraun_setup = Setup::i24_trim_64)]
fn i24_trim_64(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I24_TRIM_256, "signal_storage/i24/active_trim", "256", gungraun_setup = Setup::i24_trim_256)]
fn i24_trim_256(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I24_TRIM_1024, "signal_storage/i24/active_trim", "1024", gungraun_setup = Setup::i24_trim_1024)]
fn i24_trim_1024(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I24_COMPACT_64, "signal_storage/i24/raw_compact_trim", "64", gungraun_setup = Setup::i24_compact_64)]
fn i24_compact_64(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I24_COMPACT_256, "signal_storage/i24/raw_compact_trim", "256", gungraun_setup = Setup::i24_compact_256)]
fn i24_compact_256(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I24_COMPACT_1024, "signal_storage/i24/raw_compact_trim", "1024", gungraun_setup = Setup::i24_compact_1024)]
fn i24_compact_1024(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I24_RESIZE_64, "signal_storage/i24/raw_recycled_capacity", "64", gungraun_setup = Setup::i24_resize_64)]
fn i24_resize_64(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I24_RESIZE_256, "signal_storage/i24/raw_recycled_capacity", "256", gungraun_setup = Setup::i24_resize_256)]
fn i24_resize_256(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I24_RESIZE_1024, "signal_storage/i24/raw_recycled_capacity", "1024", gungraun_setup = Setup::i24_resize_1024)]
fn i24_resize_1024(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I24_REUSE_64, "signal_storage/i24/recycled_capacity", "64", gungraun_setup = Setup::i24_reuse_64)]
fn i24_reuse_64(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I24_REUSE_256, "signal_storage/i24/recycled_capacity", "256", gungraun_setup = Setup::i24_reuse_256)]
fn i24_reuse_256(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I24_REUSE_1024, "signal_storage/i24/recycled_capacity", "1024", gungraun_setup = Setup::i24_reuse_1024)]
fn i24_reuse_1024(mut input: Box<Storage<I24>>) -> Box<Storage<I24>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U24_ADMIT_64, "signal_storage/u24/first_admission", "64", gungraun_setup = Setup::u24_admit_64)]
fn u24_admit_64(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U24_ADMIT_256, "signal_storage/u24/first_admission", "256", gungraun_setup = Setup::u24_admit_256)]
fn u24_admit_256(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U24_ADMIT_1024, "signal_storage/u24/first_admission", "1024", gungraun_setup = Setup::u24_admit_1024)]
fn u24_admit_1024(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U24_RANGE_64, "signal_storage/u24/admitted_range", "64", gungraun_setup = Setup::u24_range_64)]
fn u24_range_64(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U24_RANGE_256, "signal_storage/u24/admitted_range", "256", gungraun_setup = Setup::u24_range_256)]
fn u24_range_256(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U24_RANGE_1024, "signal_storage/u24/admitted_range", "1024", gungraun_setup = Setup::u24_range_1024)]
fn u24_range_1024(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U24_RAW_64, "signal_storage/u24/raw_range", "64", gungraun_setup = Setup::u24_raw_64)]
fn u24_raw_64(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U24_RAW_256, "signal_storage/u24/raw_range", "256", gungraun_setup = Setup::u24_raw_256)]
fn u24_raw_256(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U24_RAW_1024, "signal_storage/u24/raw_range", "1024", gungraun_setup = Setup::u24_raw_1024)]
fn u24_raw_1024(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U24_TRIM_64, "signal_storage/u24/active_trim", "64", gungraun_setup = Setup::u24_trim_64)]
fn u24_trim_64(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U24_TRIM_256, "signal_storage/u24/active_trim", "256", gungraun_setup = Setup::u24_trim_256)]
fn u24_trim_256(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U24_TRIM_1024, "signal_storage/u24/active_trim", "1024", gungraun_setup = Setup::u24_trim_1024)]
fn u24_trim_1024(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U24_COMPACT_64, "signal_storage/u24/raw_compact_trim", "64", gungraun_setup = Setup::u24_compact_64)]
fn u24_compact_64(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U24_COMPACT_256, "signal_storage/u24/raw_compact_trim", "256", gungraun_setup = Setup::u24_compact_256)]
fn u24_compact_256(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U24_COMPACT_1024, "signal_storage/u24/raw_compact_trim", "1024", gungraun_setup = Setup::u24_compact_1024)]
fn u24_compact_1024(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U24_RESIZE_64, "signal_storage/u24/raw_recycled_capacity", "64", gungraun_setup = Setup::u24_resize_64)]
fn u24_resize_64(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U24_RESIZE_256, "signal_storage/u24/raw_recycled_capacity", "256", gungraun_setup = Setup::u24_resize_256)]
fn u24_resize_256(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U24_RESIZE_1024, "signal_storage/u24/raw_recycled_capacity", "1024", gungraun_setup = Setup::u24_resize_1024)]
fn u24_resize_1024(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U24_REUSE_64, "signal_storage/u24/recycled_capacity", "64", gungraun_setup = Setup::u24_reuse_64)]
fn u24_reuse_64(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U24_REUSE_256, "signal_storage/u24/recycled_capacity", "256", gungraun_setup = Setup::u24_reuse_256)]
fn u24_reuse_256(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U24_REUSE_1024, "signal_storage/u24/recycled_capacity", "1024", gungraun_setup = Setup::u24_reuse_1024)]
fn u24_reuse_1024(mut input: Box<Storage<U24>>) -> Box<Storage<U24>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I32_ADMIT_64, "signal_storage/i32/first_admission", "64", gungraun_setup = Setup::i32_admit_64)]
fn i32_admit_64(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I32_ADMIT_256, "signal_storage/i32/first_admission", "256", gungraun_setup = Setup::i32_admit_256)]
fn i32_admit_256(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I32_ADMIT_1024, "signal_storage/i32/first_admission", "1024", gungraun_setup = Setup::i32_admit_1024)]
fn i32_admit_1024(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I32_RANGE_64, "signal_storage/i32/admitted_range", "64", gungraun_setup = Setup::i32_range_64)]
fn i32_range_64(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I32_RANGE_256, "signal_storage/i32/admitted_range", "256", gungraun_setup = Setup::i32_range_256)]
fn i32_range_256(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I32_RANGE_1024, "signal_storage/i32/admitted_range", "1024", gungraun_setup = Setup::i32_range_1024)]
fn i32_range_1024(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I32_RAW_64, "signal_storage/i32/raw_range", "64", gungraun_setup = Setup::i32_raw_64)]
fn i32_raw_64(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I32_RAW_256, "signal_storage/i32/raw_range", "256", gungraun_setup = Setup::i32_raw_256)]
fn i32_raw_256(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I32_RAW_1024, "signal_storage/i32/raw_range", "1024", gungraun_setup = Setup::i32_raw_1024)]
fn i32_raw_1024(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I32_TRIM_64, "signal_storage/i32/active_trim", "64", gungraun_setup = Setup::i32_trim_64)]
fn i32_trim_64(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I32_TRIM_256, "signal_storage/i32/active_trim", "256", gungraun_setup = Setup::i32_trim_256)]
fn i32_trim_256(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I32_TRIM_1024, "signal_storage/i32/active_trim", "1024", gungraun_setup = Setup::i32_trim_1024)]
fn i32_trim_1024(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I32_COMPACT_64, "signal_storage/i32/raw_compact_trim", "64", gungraun_setup = Setup::i32_compact_64)]
fn i32_compact_64(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I32_COMPACT_256, "signal_storage/i32/raw_compact_trim", "256", gungraun_setup = Setup::i32_compact_256)]
fn i32_compact_256(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I32_COMPACT_1024, "signal_storage/i32/raw_compact_trim", "1024", gungraun_setup = Setup::i32_compact_1024)]
fn i32_compact_1024(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I32_RESIZE_64, "signal_storage/i32/raw_recycled_capacity", "64", gungraun_setup = Setup::i32_resize_64)]
fn i32_resize_64(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I32_RESIZE_256, "signal_storage/i32/raw_recycled_capacity", "256", gungraun_setup = Setup::i32_resize_256)]
fn i32_resize_256(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I32_RESIZE_1024, "signal_storage/i32/raw_recycled_capacity", "1024", gungraun_setup = Setup::i32_resize_1024)]
fn i32_resize_1024(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I32_REUSE_64, "signal_storage/i32/recycled_capacity", "64", gungraun_setup = Setup::i32_reuse_64)]
fn i32_reuse_64(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I32_REUSE_256, "signal_storage/i32/recycled_capacity", "256", gungraun_setup = Setup::i32_reuse_256)]
fn i32_reuse_256(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I32_REUSE_1024, "signal_storage/i32/recycled_capacity", "1024", gungraun_setup = Setup::i32_reuse_1024)]
fn i32_reuse_1024(mut input: Box<Storage<i32>>) -> Box<Storage<i32>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U32_ADMIT_64, "signal_storage/u32/first_admission", "64", gungraun_setup = Setup::u32_admit_64)]
fn u32_admit_64(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U32_ADMIT_256, "signal_storage/u32/first_admission", "256", gungraun_setup = Setup::u32_admit_256)]
fn u32_admit_256(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U32_ADMIT_1024, "signal_storage/u32/first_admission", "1024", gungraun_setup = Setup::u32_admit_1024)]
fn u32_admit_1024(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U32_RANGE_64, "signal_storage/u32/admitted_range", "64", gungraun_setup = Setup::u32_range_64)]
fn u32_range_64(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U32_RANGE_256, "signal_storage/u32/admitted_range", "256", gungraun_setup = Setup::u32_range_256)]
fn u32_range_256(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U32_RANGE_1024, "signal_storage/u32/admitted_range", "1024", gungraun_setup = Setup::u32_range_1024)]
fn u32_range_1024(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U32_RAW_64, "signal_storage/u32/raw_range", "64", gungraun_setup = Setup::u32_raw_64)]
fn u32_raw_64(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U32_RAW_256, "signal_storage/u32/raw_range", "256", gungraun_setup = Setup::u32_raw_256)]
fn u32_raw_256(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U32_RAW_1024, "signal_storage/u32/raw_range", "1024", gungraun_setup = Setup::u32_raw_1024)]
fn u32_raw_1024(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U32_TRIM_64, "signal_storage/u32/active_trim", "64", gungraun_setup = Setup::u32_trim_64)]
fn u32_trim_64(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U32_TRIM_256, "signal_storage/u32/active_trim", "256", gungraun_setup = Setup::u32_trim_256)]
fn u32_trim_256(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U32_TRIM_1024, "signal_storage/u32/active_trim", "1024", gungraun_setup = Setup::u32_trim_1024)]
fn u32_trim_1024(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U32_COMPACT_64, "signal_storage/u32/raw_compact_trim", "64", gungraun_setup = Setup::u32_compact_64)]
fn u32_compact_64(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U32_COMPACT_256, "signal_storage/u32/raw_compact_trim", "256", gungraun_setup = Setup::u32_compact_256)]
fn u32_compact_256(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U32_COMPACT_1024, "signal_storage/u32/raw_compact_trim", "1024", gungraun_setup = Setup::u32_compact_1024)]
fn u32_compact_1024(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U32_RESIZE_64, "signal_storage/u32/raw_recycled_capacity", "64", gungraun_setup = Setup::u32_resize_64)]
fn u32_resize_64(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U32_RESIZE_256, "signal_storage/u32/raw_recycled_capacity", "256", gungraun_setup = Setup::u32_resize_256)]
fn u32_resize_256(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U32_RESIZE_1024, "signal_storage/u32/raw_recycled_capacity", "1024", gungraun_setup = Setup::u32_resize_1024)]
fn u32_resize_1024(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U32_REUSE_64, "signal_storage/u32/recycled_capacity", "64", gungraun_setup = Setup::u32_reuse_64)]
fn u32_reuse_64(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U32_REUSE_256, "signal_storage/u32/recycled_capacity", "256", gungraun_setup = Setup::u32_reuse_256)]
fn u32_reuse_256(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U32_REUSE_1024, "signal_storage/u32/recycled_capacity", "1024", gungraun_setup = Setup::u32_reuse_1024)]
fn u32_reuse_1024(mut input: Box<Storage<u32>>) -> Box<Storage<u32>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I64_ADMIT_64, "signal_storage/i64/first_admission", "64", gungraun_setup = Setup::i64_admit_64)]
fn i64_admit_64(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I64_ADMIT_256, "signal_storage/i64/first_admission", "256", gungraun_setup = Setup::i64_admit_256)]
fn i64_admit_256(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I64_ADMIT_1024, "signal_storage/i64/first_admission", "1024", gungraun_setup = Setup::i64_admit_1024)]
fn i64_admit_1024(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(I64_RANGE_64, "signal_storage/i64/admitted_range", "64", gungraun_setup = Setup::i64_range_64)]
fn i64_range_64(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I64_RANGE_256, "signal_storage/i64/admitted_range", "256", gungraun_setup = Setup::i64_range_256)]
fn i64_range_256(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I64_RANGE_1024, "signal_storage/i64/admitted_range", "1024", gungraun_setup = Setup::i64_range_1024)]
fn i64_range_1024(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(I64_RAW_64, "signal_storage/i64/raw_range", "64", gungraun_setup = Setup::i64_raw_64)]
fn i64_raw_64(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I64_RAW_256, "signal_storage/i64/raw_range", "256", gungraun_setup = Setup::i64_raw_256)]
fn i64_raw_256(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I64_RAW_1024, "signal_storage/i64/raw_range", "1024", gungraun_setup = Setup::i64_raw_1024)]
fn i64_raw_1024(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(I64_TRIM_64, "signal_storage/i64/active_trim", "64", gungraun_setup = Setup::i64_trim_64)]
fn i64_trim_64(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I64_TRIM_256, "signal_storage/i64/active_trim", "256", gungraun_setup = Setup::i64_trim_256)]
fn i64_trim_256(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I64_TRIM_1024, "signal_storage/i64/active_trim", "1024", gungraun_setup = Setup::i64_trim_1024)]
fn i64_trim_1024(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(I64_COMPACT_64, "signal_storage/i64/raw_compact_trim", "64", gungraun_setup = Setup::i64_compact_64)]
fn i64_compact_64(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I64_COMPACT_256, "signal_storage/i64/raw_compact_trim", "256", gungraun_setup = Setup::i64_compact_256)]
fn i64_compact_256(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I64_COMPACT_1024, "signal_storage/i64/raw_compact_trim", "1024", gungraun_setup = Setup::i64_compact_1024)]
fn i64_compact_1024(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(I64_RESIZE_64, "signal_storage/i64/raw_recycled_capacity", "64", gungraun_setup = Setup::i64_resize_64)]
fn i64_resize_64(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I64_RESIZE_256, "signal_storage/i64/raw_recycled_capacity", "256", gungraun_setup = Setup::i64_resize_256)]
fn i64_resize_256(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I64_RESIZE_1024, "signal_storage/i64/raw_recycled_capacity", "1024", gungraun_setup = Setup::i64_resize_1024)]
fn i64_resize_1024(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(I64_REUSE_64, "signal_storage/i64/recycled_capacity", "64", gungraun_setup = Setup::i64_reuse_64)]
fn i64_reuse_64(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I64_REUSE_256, "signal_storage/i64/recycled_capacity", "256", gungraun_setup = Setup::i64_reuse_256)]
fn i64_reuse_256(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(I64_REUSE_1024, "signal_storage/i64/recycled_capacity", "1024", gungraun_setup = Setup::i64_reuse_1024)]
fn i64_reuse_1024(mut input: Box<Storage<i64>>) -> Box<Storage<i64>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U64_ADMIT_64, "signal_storage/u64/first_admission", "64", gungraun_setup = Setup::u64_admit_64)]
fn u64_admit_64(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U64_ADMIT_256, "signal_storage/u64/first_admission", "256", gungraun_setup = Setup::u64_admit_256)]
fn u64_admit_256(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U64_ADMIT_1024, "signal_storage/u64/first_admission", "1024", gungraun_setup = Setup::u64_admit_1024)]
fn u64_admit_1024(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().first_admission();
    input
}

#[metabench::benchmark(U64_RANGE_64, "signal_storage/u64/admitted_range", "64", gungraun_setup = Setup::u64_range_64)]
fn u64_range_64(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U64_RANGE_256, "signal_storage/u64/admitted_range", "256", gungraun_setup = Setup::u64_range_256)]
fn u64_range_256(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U64_RANGE_1024, "signal_storage/u64/admitted_range", "1024", gungraun_setup = Setup::u64_range_1024)]
fn u64_range_1024(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().admitted_range();
    input
}

#[metabench::benchmark(U64_RAW_64, "signal_storage/u64/raw_range", "64", gungraun_setup = Setup::u64_raw_64)]
fn u64_raw_64(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U64_RAW_256, "signal_storage/u64/raw_range", "256", gungraun_setup = Setup::u64_raw_256)]
fn u64_raw_256(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U64_RAW_1024, "signal_storage/u64/raw_range", "1024", gungraun_setup = Setup::u64_raw_1024)]
fn u64_raw_1024(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().raw_range();
    input
}

#[metabench::benchmark(U64_TRIM_64, "signal_storage/u64/active_trim", "64", gungraun_setup = Setup::u64_trim_64)]
fn u64_trim_64(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U64_TRIM_256, "signal_storage/u64/active_trim", "256", gungraun_setup = Setup::u64_trim_256)]
fn u64_trim_256(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U64_TRIM_1024, "signal_storage/u64/active_trim", "1024", gungraun_setup = Setup::u64_trim_1024)]
fn u64_trim_1024(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().active_trim();
    input
}

#[metabench::benchmark(U64_COMPACT_64, "signal_storage/u64/raw_compact_trim", "64", gungraun_setup = Setup::u64_compact_64)]
fn u64_compact_64(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U64_COMPACT_256, "signal_storage/u64/raw_compact_trim", "256", gungraun_setup = Setup::u64_compact_256)]
fn u64_compact_256(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U64_COMPACT_1024, "signal_storage/u64/raw_compact_trim", "1024", gungraun_setup = Setup::u64_compact_1024)]
fn u64_compact_1024(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().raw_compact_trim();
    input
}

#[metabench::benchmark(U64_RESIZE_64, "signal_storage/u64/raw_recycled_capacity", "64", gungraun_setup = Setup::u64_resize_64)]
fn u64_resize_64(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U64_RESIZE_256, "signal_storage/u64/raw_recycled_capacity", "256", gungraun_setup = Setup::u64_resize_256)]
fn u64_resize_256(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U64_RESIZE_1024, "signal_storage/u64/raw_recycled_capacity", "1024", gungraun_setup = Setup::u64_resize_1024)]
fn u64_resize_1024(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().raw_recycled_capacity();
    input
}

#[metabench::benchmark(U64_REUSE_64, "signal_storage/u64/recycled_capacity", "64", gungraun_setup = Setup::u64_reuse_64)]
fn u64_reuse_64(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U64_REUSE_256, "signal_storage/u64/recycled_capacity", "256", gungraun_setup = Setup::u64_reuse_256)]
fn u64_reuse_256(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().recycled_capacity();
    input
}

#[metabench::benchmark(U64_REUSE_1024, "signal_storage/u64/recycled_capacity", "1024", gungraun_setup = Setup::u64_reuse_1024)]
fn u64_reuse_1024(mut input: Box<Storage<u64>>) -> Box<Storage<u64>> {
    input.as_mut().recycled_capacity();
    input
}
