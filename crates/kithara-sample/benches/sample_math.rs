use std::{fmt::Debug, hint::black_box};

use criterion::{
    BenchmarkGroup, BenchmarkId, Criterion, criterion_group, criterion_main, measurement::WallTime,
};
use kithara_sample::{
    Bounded, Finite, FullScale, I24, RatioBound, RoundNearest, Sample, SampleRepr, SampleSlice,
    SampleSliceMut, pcm16_to_f32, quantize_pcm16, sanitize,
};

type Unit = Bounded<RatioBound<1>>;
type H8 = Bounded<RatioBound<8>>;
type Sl<'buf, T, P = <T as SampleRepr>::DefaultPolicy> = SampleSlice<'buf, T, P>;
type SlM<'buf, T, P = <T as SampleRepr>::DefaultPolicy> = SampleSliceMut<'buf, T, P>;

const LENS: &[usize] = &[0, 1, 64, 128, 256, 512, 513, 1024, 4096];

fn bid(name: &str, len: usize) -> BenchmarkId {
    BenchmarkId::new(name, len)
}

fn bench_float_ops(c: &mut Criterion) {
    const LLC_LEN: usize = 262_144;
    const LLC_SLOTS: usize = 64;

    let mut g = c.benchmark_group("sample_math_float");
    for &len in LENS {
        let (lhs, rhs) = (vec![0.12_f32; len], vec![-0.05_f32; len]);
        let (mut dst, mut raw_dst, mut late) = (lhs.clone(), lhs.clone(), lhs.clone());
        if let Some(last) = late.last_mut() {
            *last = f32::NAN;
        }
        g.bench_with_input(bid("f32_admit_finite", len), &len, |b, _| {
            b.iter(|| Sl::<f32>::try_from_raw(black_box(&lhs)).map(|v| v.first().copied()));
        });
        g.bench_with_input(bid("f32_admit_unit", len), &len, |b, _| {
            b.iter(|| Sl::<f32, Unit>::try_from_raw(black_box(&lhs)).map(|v| v.first().copied()));
        });
        g.bench_with_input(bid("f32_admit_late_fail", len), &len, |b, _| {
            b.iter(|| Sl::<f32>::try_from_raw(black_box(&late)).is_err());
        });
        g.bench_with_input(bid("f32_sanitize_h8", len), &len, |b, _| {
            b.iter(|| {
                let mut v = SlM::<f32, H8>::try_from_raw_mut(&mut dst).expect("d");
                v.sanitize_from(black_box(&lhs)).expect("l");
                black_box(v.as_raw().last().copied())
            });
        });
        g.bench_with_input(bid("f32_raw_sanitize_ctrl", len), &len, |b, _| {
            b.iter(|| {
                for (d, &s) in raw_dst.iter_mut().zip(black_box(&lhs).iter()) {
                    *d = sanitize::<f32>(s).clamp(-8.0, 8.0);
                }
                black_box(raw_dst.last().copied())
            });
        });
        g.bench_with_input(bid("f32_checked_fma", len), &len, |b, _| {
            let rhs_v = Sl::<f32>::try_from_raw(&rhs).expect("r");
            b.iter(|| {
                dst.copy_from_slice(&lhs);
                let mut v = SlM::<f32>::try_from_raw_mut(&mut dst).expect("d");
                v.checked_mul_add(0.5, rhs_v).expect("fma");
                black_box(v.as_raw().last().copied())
            });
        });
        g.bench_with_input(bid("f32_raw_fma_ctrl", len), &len, |b, _| {
            b.iter(|| {
                raw_dst.copy_from_slice(&lhs);
                let rhs_b = black_box(&rhs);
                assert!(
                    raw_dst
                        .iter()
                        .zip(rhs_b)
                        .all(|(&d, &r)| d.mul_add(0.5, r).is_finite())
                );
                for (d, &r) in raw_dst.iter_mut().zip(rhs_b) {
                    *d = d.mul_add(0.5, r);
                }
                black_box(raw_dst.last().copied())
            });
        });
    }
    let off = vec![0.25_f32; 520];
    g.bench_function("f32_offset_subslice_admit", |b| {
        b.iter(|| {
            Sl::<f32, Unit>::try_from_raw(black_box(&off[3..516])).map(|v| v.last().copied())
        });
    });
    let llc: Vec<Vec<f32>> = (0..LLC_SLOTS).map(|_| vec![0.12_f32; LLC_LEN]).collect();
    let mut slot = 0_usize;
    g.bench_function("f32_llc_rotating_admit", |b| {
        b.iter(|| {
            let cur = &llc[slot % LLC_SLOTS];
            slot = slot.wrapping_add(1);
            Sl::<f32>::try_from_raw(black_box(cur)).map(|v| v.last().copied())
        });
    });
    let a = Sample::<f64, Finite>::new(0.25).expect("a");
    let b_s = Sample::<f64, Finite>::new(-0.5).expect("b");
    g.bench_function("f64_scalar_checked_mul_add", |b| {
        b.iter(|| black_box(a).checked_mul_add(black_box(1.5), black_box(b_s)));
    });
    g.finish();
}

fn bench_int_ops(c: &mut Criterion) {
    let mut g = c.benchmark_group("sample_math_int");
    for &len in LENS {
        let (raw_i16, rhs_i16) = (vec![1024_i16; len], vec![512_i16; len]);
        let (mut dst_i16, mut raw_u8) = (raw_i16.clone(), vec![128_u8; len]);
        let raw_i24 = vec![-2048_i32; len];
        g.bench_with_input(bid("i16_o1_admit", len), &len, |b, _| {
            b.iter(|| Sl::<i16>::try_from_raw(black_box(&raw_i16)).map(|v| v.last().copied()));
        });
        g.bench_with_input(bid("i24_scan_admit", len), &len, |b, _| {
            b.iter(|| Sl::<I24>::try_from_raw(black_box(&raw_i24)).map(|v| v.last().copied()));
        });
        g.bench_with_input(bid("u8_fill_silence", len), &len, |b, _| {
            b.iter(|| {
                let mut v = SlM::<u8>::try_from_raw_mut(&mut raw_u8).expect("u8");
                v.fill_silence().expect("silence");
                black_box(v.as_raw().last().copied())
            });
        });
        g.bench_with_input(bid("i16_sat_add", len), &len, |b, _| {
            let rhs_v = Sl::<i16>::try_from_raw(&rhs_i16).expect("r");
            b.iter(|| {
                dst_i16.copy_from_slice(&raw_i16);
                let mut v = SlM::<i16>::try_from_raw_mut(&mut dst_i16).expect("d");
                v.saturating_add(rhs_v).expect("add");
                black_box(v.as_raw().last().copied())
            });
        });
        g.bench_with_input(bid("i16_raw_sat_add_ctrl", len), &len, |b, _| {
            b.iter(|| {
                dst_i16.copy_from_slice(&raw_i16);
                for (d, &r) in dst_i16.iter_mut().zip(black_box(&rhs_i16).iter()) {
                    *d = d.saturating_add(r);
                }
                black_box(dst_i16.last().copied())
            });
        });
    }
    let s8 = Sample::<i8, FullScale>::new(42).expect("i8");
    let s24 = I24::try_new(-0x12_3456).expect("i24");
    g.bench_function("i8_scalar_checked_neg", |b| {
        b.iter(|| black_box(s8).checked_neg());
    });
    g.bench_function("i24_wire_le_be_roundtrip", |b| {
        b.iter(|| {
            let le = I24::from_le_bytes(black_box(s24).to_le_bytes());
            black_box(I24::from_be_bytes(le.to_be_bytes()))
        });
    });
    g.finish();
}

criterion_group!(benches, bench_float_ops, bench_int_ops, bench_conversions);
criterion_main!(benches);

fn bench_scalar<S, D, F, C>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    name: &str,
    input: &[S],
    output: &mut [D],
    convert: F,
    check: C,
) where
    S: Copy,
    D: Copy + Debug + PartialEq,
    F: Fn(S) -> D,
    C: FnOnce(&[D]),
{
    let run = |source: &[S], target: &mut [D]| {
        for (slot, &sample) in target.iter_mut().zip(source) {
            *slot = convert(sample);
        }
    };
    let len = input.len();
    let poison = output[len];
    output.fill(poison);
    run(input, output);
    check(&output[..len]);
    assert_eq!(output[len], poison);
    group.bench_function(bid(name, len), |b| {
        b.iter(|| {
            run(black_box(input), output);
            black_box(&*output);
        });
    });
}

fn bench_conversions(c: &mut Criterion) {
    let mut group = c.benchmark_group("sample_conversions");
    let half = 0.5_f32 / 32768.0;
    let ties = [
        (half, 1),
        (-half, -1),
        (half.next_down(), 0),
        (-half.next_down(), 0),
        (half.next_up(), 1),
        (-half.next_up(), -1),
    ];
    let levels = [
        (-1.25, i16::MIN),
        (-0.5, -16_384),
        (0.25, 8192),
        (0.5, 16_384),
        (1.25, i16::MAX),
    ];
    for &len in LENS.iter().chain(&[2, 63, 511]) {
        let raw: Vec<_> = (i16::MIN..=i16::MAX).cycle().take(len).collect();
        let typed = Sl::<i16>::try_from_raw(&raw).expect("valid codes");
        let mut output = vec![f32::MAX; len + 1];
        let check = |samples: &[f32]| {
            for (&sample, &code) in samples.iter().zip(&raw) {
                assert_eq!(sample.to_bits(), (f32::from(code) / 32768.0).to_bits());
            }
        };
        bench_scalar(
            &mut group,
            "i16_f32_typed_exact",
            &typed,
            &mut output,
            |sample| Sample::<f32>::from(sample).get(),
            check,
        );
        bench_scalar(
            &mut group,
            "i16_f32_raw_exact",
            &raw,
            &mut output,
            pcm16_to_f32,
            check,
        );
        bench_nearest(&mut group, len, &levels, "");
        bench_nearest(&mut group, len, &ties, "_ties");
    }
    group.finish();
}

fn bench_nearest(
    group: &mut BenchmarkGroup<'_, WallTime>,
    len: usize,
    cases: &[(f32, i16)],
    suffix: &str,
) {
    let (raw, expected): (Vec<_>, Vec<_>) = cases.iter().copied().cycle().take(len).unzip();
    let typed = Sl::<f32>::try_from_raw(&raw).expect("finite inputs");
    let mut codes = vec![i16::MIN + 1; len + 1];
    let check = |samples: &[i16]| assert_eq!(samples, expected.as_slice());
    bench_scalar(
        group,
        &format!("f32_i16_typed_nearest{suffix}"),
        &typed,
        &mut codes,
        |source| {
            let code: Sample<i16> = source.try_convert(RoundNearest).expect("full scale");
            code.get()
        },
        check,
    );
    bench_scalar(
        group,
        &format!("f32_i16_raw_nearest{suffix}"),
        &raw,
        &mut codes,
        quantize_pcm16,
        check,
    );
}
