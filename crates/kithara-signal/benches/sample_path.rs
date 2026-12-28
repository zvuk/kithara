use std::{hint::black_box, num::NonZeroU32};

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use kithara_bufpool::{HasPool, OverallBudget, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_sample::RawLayoutRepr;
use kithara_signal::{
    AudioChunkInfo, AudioSpec, ChannelLayout, Chunk, Finite, FrameCount, I24, Interleaved,
    InterleavedView, Planar, Sample, SampleRepr, SampleSliceMut, U24, sanitize_sample,
};

const FIXTURES: &[(usize, u64)] = &[
    (64, 0xe075_07c1_e365_683e),
    (256, 0xf648_9d61_1ea9_accf),
    (1024, 0xf4eb_2c0f_1d97_4435),
];

fn fixture_hash(data: &[f32]) -> u64 {
    data.iter()
        .copied()
        .flat_map(f32::to_le_bytes)
        .fold(0xcbf2_9ce4_8422_2325_u64, |a, b| {
            (a ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
}

fn bench_signal_sample_path(c: &mut Criterion) {
    let mut g = c.benchmark_group("signal_sample_path");
    let spec = AudioSpec::new(
        ChannelLayout::unspecified(2),
        NonZeroU32::new(48_000).expect("r"),
    );
    for &(frames, expected) in FIXTURES {
        let raw: Vec<f32> = (0..frames * 2)
            .map(|i| (f32::from(u8::try_from(i % 23).expect("remainder below 23")) - 11.0) * 0.05)
            .collect();
        assert_eq!(fixture_hash(&raw), expected);
        let range = 1..frames;
        let mut scratch = vec![0.0_f32; (frames - 1) * 2];
        let typed_id = BenchmarkId::new("typed_path", frames);
        g.bench_with_input(typed_id, &frames, |b, &f| {
            b.iter(|| {
                let v = InterleavedView::new(black_box(&raw), spec, FrameCount::new(f)).expect("v");
                let sub = v.range(range.clone()).expect("r");
                let typed = sub.try_as_samples().expect("f");
                let mut dst =
                    SampleSliceMut::<f32, Finite>::try_from_raw_mut(&mut scratch).expect("d");
                dst.copy_from(typed).expect("len");
                dst.checked_scale(0.5).expect("scale");
                black_box(dst.as_raw().iter().copied().sum::<f32>())
            });
        });
        g.bench_with_input(
            BenchmarkId::new("raw_checked_ctrl", frames),
            &frames,
            |b, &f| {
                b.iter(|| {
                    let v =
                        InterleavedView::new(black_box(&raw), spec, FrameCount::new(f)).expect("v");
                    let s = v.range(range.clone()).expect("r").samples();
                    assert!(s.iter().all(|x| x.is_finite() && (x * 0.5).is_finite()));
                    for (d, &x) in scratch.iter_mut().zip(s.iter()) {
                        *d = x * 0.5;
                    }
                    black_box(scratch.iter().copied().sum::<f32>())
                });
            },
        );
        g.bench_with_input(
            BenchmarkId::new("raw_sanitize_ctrl", frames),
            &frames,
            |b, &f| {
                b.iter(|| {
                    let v =
                        InterleavedView::new(black_box(&raw), spec, FrameCount::new(f)).expect("v");
                    let s = v.range(range.clone()).expect("r").samples();
                    for (d, &x) in scratch.iter_mut().zip(s.iter()) {
                        *d = sanitize_sample(x) * 0.5;
                    }
                    black_box(scratch.iter().copied().sum::<f32>())
                });
            },
        );
        assert_eq!(fixture_hash(&raw), expected);
    }
    g.finish();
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

fn storage_path<T: RawLayoutRepr>(c: &mut Criterion, name: &str, values: [T::Raw; 2])
where
    Sample<T>: Send,
    T::Raw: PartialEq,
{
    let pools = PoolRegion::__build(OverallBudget(1 << 20), |context| {
        Ok(PcmPools::<T> {
            samples: context.slot(PoolConfig::builder().max_buffers(8).build())?,
        })
    })
    .expect("benchmark region");
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("nonzero rate"));
    let mut group = c.benchmark_group(format!("signal_storage/{name}"));
    for &(frames, _) in FIXTURES {
        let count = FrameCount::new(frames);
        let raw: Vec<_> = (0..frames * 2).map(|i| values[i % 2]).collect();
        let admitted = Interleaved::<T>::try_from_raw(&raw, spec, count).expect("admitted fixture");
        assert_eq!(admitted.samples().as_raw(), raw);
        let carrier_bytes = |samples: usize| {
            Throughput::Bytes(
                u64::try_from(samples * size_of::<Sample<T>>()).expect("carrier bytes"),
            )
        };
        group.throughput(carrier_bytes(raw.len()));
        group.bench_function(BenchmarkId::new("first_admission", frames), |b| {
            b.iter(|| {
                black_box(
                    Interleaved::<T>::try_from_raw(black_box(&raw), spec, count).expect("admit"),
                )
            });
        });
        let retained = &raw[2..];
        assert_eq!(
            admitted.range(1..frames).expect("range").samples().as_raw(),
            retained
        );
        group.throughput(carrier_bytes(retained.len()));
        group.bench_function(BenchmarkId::new("admitted_range", frames), |b| {
            b.iter(|| black_box(black_box(admitted).range(1..frames).expect("range")));
        });
        group.bench_function(BenchmarkId::new("raw_range", frames), |b| {
            b.iter(|| black_box(&black_box(&raw)[2..frames * 2]));
        });
        let meta = AudioChunkInfo {
            spec,
            frames: u32::try_from(frames).expect("fixture frames"),
            end_timestamp: spec
                .duration_for(u64::try_from(frames).expect("fixture frames"))
                .expect("duration"),
            ..AudioChunkInfo::default()
        };
        let make_chunk = |input: &[Sample<T>]| {
            let mut samples = pools.get::<VecKey<Sample<T>, 8>>();
            samples.try_reserve(input.len()).expect("capacity");
            samples.try_extend(input.iter().copied()).expect("samples");
            Chunk::<T>::new(meta, samples).expect("chunk")
        };
        let compact_trim = |mut samples: Vec<T::Raw>| {
            samples.copy_within(2.., 0);
            samples.truncate(samples.len() - 2);
            samples
        };
        {
            let mut control = raw.clone();
            control.swap(0, 1);
            let view = Interleaved::<T>::try_from_raw(&control, spec, count).expect("control");
            let mut chunk = make_chunk(&view.samples());
            chunk.trim_start(FrameCount::new(1)).expect("trim");
            let compact = compact_trim(control);
            assert_eq!(compact, retained);
            assert_eq!(chunk.samples().expect("trimmed").as_raw(), compact);
        }
        group.bench_function(BenchmarkId::new("active_trim", frames), |b| {
            b.iter_batched(
                || make_chunk(&admitted.samples()),
                |mut chunk| {
                    chunk.trim_start(FrameCount::new(1)).expect("trim");
                    black_box(chunk)
                },
                BatchSize::PerIteration,
            );
        });
        group.bench_function(BenchmarkId::new("raw_compact_trim", frames), |b| {
            b.iter_batched(
                || raw.clone(),
                |samples| black_box(compact_trim(samples)),
                BatchSize::PerIteration,
            );
        });
        let equilibrium = T::to_raw(T::EQUILIBRIUM);
        let mut recycled = raw.clone();
        let capacity = recycled.capacity();
        group.throughput(carrier_bytes(raw.len()));
        group.bench_function(BenchmarkId::new("raw_recycled_capacity", frames), |b| {
            b.iter(|| {
                recycled.clear();
                recycled.resize(raw.len(), equilibrium);
                black_box(recycled.as_slice());
            });
            assert!(recycled.iter().all(|&sample| sample == equilibrium));
        });
        assert_eq!(recycled.capacity(), capacity);
        let mut planar = Planar::<T>::new(&pools, spec, count).expect("planes");
        let charged = pools.stats().allocated_bytes;
        group.bench_function(BenchmarkId::new("recycled_capacity", frames), |b| {
            b.iter(|| {
                planar.clear();
                planar.extend_frames(count).expect("recycled frames");
                black_box(planar.as_samples());
            });
        });
        assert_eq!(pools.stats().allocated_bytes, charged);
        assert!(
            planar
                .view()
                .channels()
                .flatten()
                .all(|sample| sample.get() == equilibrium)
        );
    }
    group.finish();
}

fn bench_storage(c: &mut Criterion) {
    storage_path::<f32>(c, "f32", [-0.0, f32::from_bits(1)]);
    storage_path::<f64>(c, "f64", [1.0, f64::from_bits(1.0_f64.to_bits() + 1)]);
    storage_path::<i8>(c, "i8", [-127, 126]);
    storage_path::<u8>(c, "u8", [1, 254]);
    storage_path::<i16>(c, "i16", [-32_767, 32_766]);
    storage_path::<u16>(c, "u16", [1, 65_534]);
    storage_path::<I24>(c, "i24", [-8_388_607, 8_388_606]);
    storage_path::<U24>(c, "u24", [1, 16_777_214]);
    storage_path::<i32>(c, "i32", [i32::MIN + 1, i32::MAX - 1]);
    storage_path::<u32>(c, "u32", [1, u32::MAX - 1]);
    storage_path::<i64>(c, "i64", [i64::MAX - 1, i64::MAX]);
    storage_path::<u64>(c, "u64", [u64::MAX - 1, u64::MAX]);
}

criterion_group!(benches, bench_signal_sample_path, bench_storage);
criterion_main!(benches);
