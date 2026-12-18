use std::{hint::black_box, num::NonZeroU32};

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use kithara_signal::{
    AudioSpec, ChannelLayout, Finite, FrameCount, InterleavedView, SampleSliceMut, sanitize_sample,
};

const FIXTURES: &[(usize, u64)] = &[
    (64, 0xe075_07c1_e365_683e),
    (256, 0xf648_9d61_1ea9_accf),
    (1024, 0xf4eb_2c0f_1d97_4435),
];

fn fixture_hash(data: &[f32]) -> u64 {
    data.iter()
        .flat_map(|x| x.to_bits().to_le_bytes())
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
            .map(|i| (f32::from(u8::try_from(i % 23).unwrap_or(0)) - 11.0) * 0.05)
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

criterion_group!(benches, bench_signal_sample_path);
criterion_main!(benches);
