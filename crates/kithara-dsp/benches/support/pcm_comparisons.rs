use std::ops::{Div, Mul};

use fearless_simd::{Level, Simd, dispatch, prelude::*};
use kithara_sample::TpdfDither;

use crate::consts::{GAIN32, GAIN64, POISON16, POISON32, SUFFIX};

#[derive(Clone, Copy)]
enum Form {
    Scalar,
    Simd,
    Entry,
}

fn lane_width(f64_lanes: bool) -> usize {
    fn width<S: Simd>(_: S, f64_lanes: bool) -> usize {
        if f64_lanes {
            S::f64s::LEN
        } else {
            S::f32s::LEN
        }
    }
    dispatch!(Level::new(), simd => width(simd, f64_lanes))
}

fn probe_sizes(width: usize) -> Vec<usize> {
    let mut sizes = vec![0, 1, width.saturating_sub(1), width, width + 1, 63, 64];
    sizes.extend([128, 256, 511, 512, 1_024, 4_096]);
    for lanes in [lane_width(false), lane_width(true)] {
        sizes.extend([lanes.saturating_sub(1), lanes, lanes + 1]);
    }
    sizes.sort_unstable();
    sizes.dedup();
    sizes
}

fn forms(simd: bool, entry: bool) -> Vec<(&'static str, Form)> {
    let mut items = vec![("rust_scalar", Form::Scalar)];
    if simd {
        items.push(("bench_simd", Form::Simd));
    }
    if entry {
        items.push(("public_entry", Form::Entry));
    }
    items
}

fn map_i32<T, F: Fn(&T) -> i32>(input: &[T], output: &mut [f32], scale: f32, code: F) -> usize {
    let count = input.len().min(output.len());
    for (slot, sample) in output.iter_mut().zip(input) {
        *slot = code(sample).to_f32().expect("finite integer code") / scale;
    }
    count
}

fn ingress_simd<S: Simd, T, F: Fn(&T) -> i32>(
    simd: S,
    input: &[T],
    output: &mut [f32],
    scale: f32,
    code: F,
) -> usize {
    let count = input.len().min(output.len());
    let (Some(input), Some(output)) = (input.get(..count), output.get_mut(..count)) else {
        return 0;
    };
    let scale = S::f32s::splat(simd, scale);
    for (src, dst) in input
        .chunks(S::f32s::LEN)
        .zip(output.chunks_mut(S::f32s::LEN))
    {
        let values = S::i32s::from_fn(simd, |lane| src.get(lane).map_or(0, &code));
        let converted = values.to_float::<S::f32s>().div(scale);
        for (slot, lane) in dst.iter_mut().zip(converted.as_slice()) {
            *slot = *lane;
        }
    }
    count
}

fn packed_simd(bytes: &[u8], output: &mut [f32]) -> usize {
    let pairs = bytes.as_chunks::<2>().0;
    dispatch!(Level::new(), simd => ingress_simd(simd, pairs, output, 32_768.0, |pair| {
        i32::from(i16::from_le_bytes(*pair))
    }))
}

fn scale_scalar<T: Copy + Mul<Output = T>>(samples: &mut [T], gain: T) -> usize {
    for sample in &mut *samples {
        *sample = *sample * gain;
    }
    samples.len()
}

fn gain32_kernel<S: Simd>(simd: S, samples: &mut [f32]) -> usize {
    let splat = S::f32s::splat(simd, GAIN32);
    let mut chunks = samples.chunks_exact_mut(S::f32s::LEN);
    for chunk in &mut chunks {
        S::f32s::from_slice(simd, chunk)
            .mul(splat)
            .store_slice(chunk);
    }
    for sample in chunks.into_remainder() {
        *sample *= GAIN32;
    }
    samples.len()
}

fn gain64_kernel<S: Simd>(simd: S, samples: &mut [f64]) -> usize {
    let splat = S::f64s::splat(simd, GAIN64);
    let mut chunks = samples.chunks_exact_mut(S::f64s::LEN);
    for chunk in &mut chunks {
        S::f64s::from_slice(simd, chunk)
            .mul(splat)
            .store_slice(chunk);
    }
    for sample in chunks.into_remainder() {
        *sample *= GAIN64;
    }
    samples.len()
}

fn encode_dither(input: &[f32], output: &mut [i16], dither: &mut TpdfDither) -> usize {
    for (slot, &sample) in output.iter_mut().zip(input) {
        *slot = dither.quantize(sample);
    }
    input.len().min(output.len())
}

fn dyadic_i16(len: usize) -> Vec<i16> {
    (0..len)
        .map(|i| (i16::try_from(i % 65).unwrap_or(0) - 32) * 256)
        .collect()
}

fn dyadic_i32(len: usize) -> Vec<i32> {
    dyadic_i16(len)
        .into_iter()
        .map(|code| i32::from(code) << 16)
        .collect()
}

fn full_i32(len: usize) -> Vec<i32> {
    (0..len)
        .map(|i| {
            i32::try_from(i)
                .expect("bounded fixture")
                .wrapping_mul(1_103_515_245)
                .wrapping_add(12_345)
        })
        .collect()
}

fn dyadic_f32(len: usize) -> Vec<f32> {
    (0..len)
        .map(|i| (f32::from(u8::try_from(i % 17).unwrap_or(0)) - 8.0) / 16.0)
        .collect()
}

fn pack_le(samples: &[i16]) -> Vec<u8> {
    samples.iter().copied().flat_map(i16::to_le_bytes).collect()
}

fn prefixed<T: Copy>(data: &[T], offset: usize, fill: T) -> (Vec<T>, usize) {
    let width = 64 / size_of::<T>();
    let mut storage = vec![fill; data.len() + width + offset + SUFFIX];
    let padding = (64 - storage.as_ptr().addr() % 64) % 64 / size_of::<T>();
    let start = padding + offset;
    storage[start..start + data.len()].copy_from_slice(data);
    storage.truncate(start + data.len());
    assert_eq!(
        storage[start..].as_ptr().addr() % 64,
        offset * size_of::<T>()
    );
    (storage, start)
}

fn apply_i16(form: Form, input: &[i16], output: &mut [f32]) -> usize {
    if matches!(form, Form::Simd) {
        dispatch!(Level::new(), simd => {
            ingress_simd(simd, input, output, 32_768.0, |s| i32::from(*s))
        })
    } else {
        map_i32(input, output, 32_768.0, |s| i32::from(*s))
    }
}

fn apply_i32(form: Form, input: &[i32], output: &mut [f32]) -> usize {
    if matches!(form, Form::Simd) {
        dispatch!(Level::new(), simd => {
            ingress_simd(simd, input, output, 2_147_483_648.0, |s| *s)
        })
    } else {
        map_i32(input, output, 2_147_483_648.0, |s| *s)
    }
}

fn apply_packed(form: Form, bytes: &[u8], output: &mut [f32]) -> usize {
    match form {
        Form::Scalar => original_pcm16_decode(bytes, output),
        Form::Simd => packed_simd(bytes, output),
        Form::Entry => kithara_dsp::pcm16le_to_f32(bytes, output),
    }
}

fn apply_gain32(form: Form, samples: &mut [f32]) -> usize {
    match form {
        Form::Scalar => scale_scalar(samples, GAIN32),
        Form::Simd => dispatch!(Level::new(), simd => gain32_kernel(simd, samples)),
        Form::Entry => kithara_dsp::scale_in_place(samples, GAIN32),
    }
}

fn apply_gain64(form: Form, samples: &mut [f64]) -> usize {
    match form {
        Form::Simd => dispatch!(Level::new(), simd => gain64_kernel(simd, samples)),
        Form::Scalar | Form::Entry => scale_scalar(samples, GAIN64),
    }
}

fn throughput(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    n: usize,
) {
    if n > 0 {
        group.throughput(Throughput::Elements(u64::try_from(n).expect("samples")));
    }
}

fn case_id(ch: usize, off: usize, name: &str, size: usize, lanes: usize) -> BenchmarkId {
    BenchmarkId::new(
        "case",
        canonical_id(format!(
            "{ch}ch_off{off}_{name}_samples{size}_frames{}_w{lanes}_level{:?}",
            size / ch,
            Level::new()
        )),
    )
}

fn check_convert<F, G>(run: F, oracle: G, n: usize)
where
    F: Fn(&mut [f32]) -> usize,
    G: Fn(&mut [f32]) -> usize,
{
    let mut actual = vec![POISON32; n.saturating_add(SUFFIX)];
    let mut expect = vec![POISON32; n.saturating_add(SUFFIX)];
    let (count, want) = (run(&mut actual), oracle(&mut expect));
    assert_eq!(want, n);
    assert_eq!(count, want);
    assert!(
        actual[..want]
            .iter()
            .zip(&expect)
            .all(|(a, b)| a.to_bits() == b.to_bits())
    );
    assert!(
        actual[want..]
            .iter()
            .all(|s| s.to_bits() == POISON32.to_bits())
    );
}

fn bench_convert<F: Fn(&mut [f32]) -> usize>(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    ch: usize,
    off: usize,
    name: &str,
    size: usize,
    kernel: F,
) {
    let mut output = vec![POISON32; size.saturating_add(SUFFIX)];
    group.bench_function(case_id(ch, off, name, size, lane_width(false)), move |b| {
        b.iter(|| {
            let count = kernel(std::hint::black_box(&mut output));
            std::hint::black_box((&output, count));
        });
    });
}

fn bench_ingress(c: &mut Criterion, simd: bool, width: usize) {
    for (group_name, packed, full) in [
        ("pcm_i16_native", false, false),
        ("pcm_i16_packed", true, false),
        ("pcm_i32_dyadic", false, false),
        ("pcm_i32_full", false, true),
    ] {
        let i32_group = group_name.starts_with("pcm_i32");
        let mut group = c.benchmark_group(group_name);
        for frames in probe_sizes(width) {
            for ch in [1_usize, 2] {
                let size = frames * ch;
                for off in [0_usize, 1] {
                    throughput(&mut group, size);
                    if packed {
                        let raw = pack_le(&dyadic_i16(size));
                        let (input, start) = prefixed(&raw, off, 0x5a);
                        for (name, form) in forms(simd, true) {
                            check_convert(
                                |o| apply_packed(form, &input[start..], o),
                                |o| original_pcm16_decode(&input[start..], o),
                                size,
                            );
                            let (owned, start) = prefixed(&raw, off, 0);
                            bench_convert(&mut group, ch, off, name, size, move |o| {
                                apply_packed(form, &owned[start..], o)
                            });
                        }
                    } else if i32_group {
                        let raw = if full {
                            full_i32(size)
                        } else {
                            dyadic_i32(size)
                        };
                        let (input, start) = prefixed(&raw, off, 0);
                        for (name, form) in forms(simd, false) {
                            check_convert(
                                |o| apply_i32(form, &input[start..], o),
                                |o| map_i32(&input[start..], o, 2_147_483_648.0, |s| *s),
                                size,
                            );
                            let (owned, start) = prefixed(&raw, off, 0);
                            bench_convert(&mut group, ch, off, name, size, move |o| {
                                apply_i32(form, &owned[start..], o)
                            });
                        }
                    } else {
                        let raw = dyadic_i16(size);
                        let (input, start) = prefixed(&raw, off, 0);
                        for (name, form) in forms(simd, false) {
                            check_convert(
                                |o| apply_i16(form, &input[start..], o),
                                |o| map_i32(&input[start..], o, 32_768.0, |s| i32::from(*s)),
                                size,
                            );
                            let (owned, start) = prefixed(&raw, off, 0);
                            bench_convert(&mut group, ch, off, name, size, move |o| {
                                apply_i16(form, &owned[start..], o)
                            });
                        }
                    }
                }
            }
        }
        group.finish();
    }
}

fn bench_gain32(c: &mut Criterion, simd: bool, width: usize, group_name: &str, frame_scale: usize) {
    let mut group = c.benchmark_group(group_name);
    for frames in probe_sizes(width) {
        for ch in [1_usize, 2] {
            let size = frames * ch * frame_scale;
            for off in [0_usize, 1] {
                let input = dyadic_f32(size);
                let mut expect = input.clone();
                scale_scalar(&mut expect, GAIN32);
                for (name, form) in forms(simd, true) {
                    let mut probe = input.clone();
                    assert_eq!(apply_gain32(form, &mut probe), size);
                    assert!(
                        probe
                            .iter()
                            .zip(&expect)
                            .all(|(a, b)| a.to_bits() == b.to_bits())
                    );
                    throughput(&mut group, size);
                    let prepare = || {
                        let (mut work, start) = prefixed(&input, off, POISON32);
                        work.extend(std::iter::repeat_n(POISON32, SUFFIX));
                        (work, start)
                    };
                    let (mut checked, start) = prepare();
                    assert_eq!(apply_gain32(form, &mut checked[start..start + size]), size);
                    assert!(
                        checked[start..start + size]
                            .iter()
                            .zip(&expect)
                            .all(|(actual, expected)| actual.to_bits() == expected.to_bits())
                    );
                    assert!(
                        checked[..start]
                            .iter()
                            .all(|s| s.to_bits() == POISON32.to_bits())
                    );
                    assert!(
                        checked[start + size..]
                            .iter()
                            .all(|s| s.to_bits() == POISON32.to_bits())
                    );
                    group.bench_function(case_id(ch, off, name, size, lane_width(false)), |b| {
                        b.iter_batched_ref(
                            prepare,
                            |(work, start)| {
                                std::hint::black_box(apply_gain32(
                                    form,
                                    &mut work[*start..*start + size],
                                ))
                            },
                            BatchSize::SmallInput,
                        );
                    });
                }
            }
        }
    }
    group.finish();
}

fn bench_gain64(c: &mut Criterion, simd: bool, width: usize, group_name: &str) {
    let mut group = c.benchmark_group(group_name);
    for frames in probe_sizes(width) {
        for ch in [1_usize, 2] {
            let size = frames * ch;
            for off in [0_usize, 1] {
                let raw: Vec<f64> = dyadic_f32(size).into_iter().map(f64::from).collect();
                let input = raw;
                let mut expect = input.clone();
                scale_scalar(&mut expect, GAIN64);
                for (name, form) in forms(simd, false) {
                    let mut probe = input.clone();
                    assert_eq!(apply_gain64(form, &mut probe), size);
                    assert!(
                        probe
                            .iter()
                            .zip(&expect)
                            .all(|(a, b)| a.to_bits() == b.to_bits())
                    );
                    throughput(&mut group, size);
                    let prepare = || {
                        let (mut work, start) = prefixed(&input, off, 7.0);
                        work.extend(std::iter::repeat_n(7.0, SUFFIX));
                        (work, start)
                    };
                    let (mut checked, start) = prepare();
                    assert_eq!(apply_gain64(form, &mut checked[start..start + size]), size);
                    assert!(
                        checked[start..start + size]
                            .iter()
                            .zip(&expect)
                            .all(|(actual, expected)| actual.to_bits() == expected.to_bits())
                    );
                    assert!(
                        checked[..start]
                            .iter()
                            .all(|s| s.to_bits() == 7.0_f64.to_bits())
                    );
                    assert!(
                        checked[start + size..]
                            .iter()
                            .all(|s| s.to_bits() == 7.0_f64.to_bits())
                    );
                    group.bench_function(case_id(ch, off, name, size, lane_width(true)), |b| {
                        b.iter_batched_ref(
                            prepare,
                            |(work, start)| {
                                std::hint::black_box(apply_gain64(
                                    form,
                                    &mut work[*start..*start + size],
                                ))
                            },
                            BatchSize::SmallInput,
                        );
                    });
                }
            }
        }
    }
    group.finish();
}

fn run_pipeline(
    kind: &str,
    bytes: &[u8],
    floats: &mut [f32],
    encoded: &mut [i16],
    dither: &mut TpdfDither,
) -> usize {
    match kind {
        "native_gain" => kithara_dsp::scale_in_place(floats, GAIN32),
        other => {
            let count = kithara_dsp::pcm16le_to_f32(bytes, floats);
            kithara_dsp::scale_in_place(&mut floats[..count], GAIN32);
            if other == "packed_off" {
                kithara_dsp::f32_to_pcm16(&floats[..count], encoded)
            } else {
                kithara_dsp::f32_to_pcm16_dithered(&floats[..count], encoded, dither)
            }
        }
    }
}

fn check_pipeline(
    kind: &str,
    native: &[f32],
    floats: &[f32],
    encoded: &[i16],
    count: usize,
    size: usize,
    state: u64,
) {
    assert_eq!(count, size);
    if kind == "native_gain" {
        let mut expect = native.to_vec();
        scale_scalar(&mut expect, GAIN32);
        assert!(
            floats
                .iter()
                .zip(&expect)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
        assert_eq!(state, 0);
        assert!(encoded.iter().all(|sample| *sample == POISON16));
        assert!(floats[size..].iter().all(|sample| *sample == POISON32));
        return;
    }
    let mut decoded = native.to_vec();
    scale_scalar(&mut decoded, GAIN32);
    let mut expect = vec![0; size];
    let mut oracle = TpdfDither::new(0);
    if kind == "packed_off" {
        original_pcm16_encode(&decoded, &mut expect);
        assert_eq!(state, 0);
    } else {
        encode_dither(&decoded, &mut expect, &mut oracle);
        assert_eq!(state, oracle.state());
    }
    assert!(
        floats
            .iter()
            .zip(&decoded)
            .all(|(actual, expected)| actual.to_bits() == expected.to_bits())
    );
    assert!(floats[size..].iter().all(|sample| *sample == POISON32));
    assert_eq!(&encoded[..size], expect.as_slice());
    assert!(encoded[size..].iter().all(|s| *s == POISON16));
}

fn bench_pipeline(c: &mut Criterion, width: usize) {
    let mut dither = TpdfDither::new(0);
    let mut first = [0_i16; 8];
    encode_dither(&[0.25 / 32_768.0; 8], &mut first, &mut dither);
    assert_eq!(first, [1, -1, 0, 0, 0, 0, 0, 0]);
    let mut group = c.benchmark_group("pcm_pipeline");
    for frames in probe_sizes(width) {
        for ch in [1_usize, 2] {
            let size = frames * ch;
            for off in [0_usize, 1] {
                let pcm = dyadic_i16(size);
                let bytes = pack_le(&pcm);
                let (packed, start) = prefixed(&bytes, off, 0x5a);
                let wire = &packed[start..];
                let mut native = vec![0.0; size];
                map_i32(&pcm, &mut native, 32_768.0, |s| i32::from(*s));
                for kind in ["native_gain", "packed_off", "packed_on"] {
                    if kind == "native_gain" && off > 0 {
                        continue;
                    }
                    let (mut floats, float_start) = prefixed(&native, 0, POISON32);
                    floats.extend(std::iter::repeat_n(POISON32, SUFFIX));
                    let mut encoded = vec![POISON16; size.saturating_add(SUFFIX)];
                    let mut state = TpdfDither::new(0);
                    let count = run_pipeline(
                        kind,
                        wire,
                        &mut floats[float_start..float_start + size],
                        &mut encoded[..size],
                        &mut state,
                    );
                    check_pipeline(
                        kind,
                        &native,
                        &floats[float_start..],
                        &encoded,
                        count,
                        size,
                        state.state(),
                    );
                    assert!(
                        floats[..float_start]
                            .iter()
                            .all(|sample| *sample == POISON32)
                    );
                    throughput(&mut group, size);
                    let native_owned = native.clone();
                    let (wire_owned, wire_start) = prefixed(&bytes, off, 0x5a);
                    group.bench_function(case_id(ch, off, kind, size, lane_width(false)), |b| {
                        b.iter_batched_ref(
                            || {
                                let bufs = vec![POISON16; size + SUFFIX];
                                let (mut floats, start) = prefixed(&native_owned, 0, POISON32);
                                floats.extend(std::iter::repeat_n(POISON32, SUFFIX));
                                (floats, start, bufs, TpdfDither::new(0))
                            },
                            |(floats, start, encoded, dither)| {
                                let count = run_pipeline(
                                    kind,
                                    &wire_owned[wire_start..],
                                    &mut floats[*start..*start + size],
                                    &mut encoded[..size],
                                    dither,
                                );
                                std::hint::black_box((count, floats, encoded, dither.state()));
                            },
                            BatchSize::SmallInput,
                        );
                    });
                }
            }
        }
    }
    group.finish();
}

struct RotatingIngress<T> {
    inputs: Vec<Vec<T>>,
    output: Vec<f32>,
    slot: usize,
    form: Form,
}

impl<T: Copy + Into<i32>> RotatingIngress<T> {
    const LEN: usize = 262_144;

    fn prepare<F, G>(form: Form, fill: F, scale: f32, convert: G) -> Self
    where
        F: Fn(usize) -> Vec<T>,
        G: Fn(Form, &[T], &mut [f32]) -> usize,
    {
        const BYTES: usize = 64 * 1_024 * 1_024;

        if matches!(form, Form::Simd) {
            assert!(!Level::new().is_fallback());
        }
        let slots = BYTES / (Self::LEN * size_of::<T>());
        let inputs: Vec<_> = (0..slots).map(|_| fill(Self::LEN)).collect();
        check_convert(
            |output| convert(form, &inputs[0], output),
            |output| map_i32(&inputs[0], output, scale, |sample| (*sample).into()),
            Self::LEN,
        );
        Self {
            inputs,
            output: vec![POISON32; Self::LEN + SUFFIX],
            slot: 0,
            form,
        }
    }

    fn run<G: Fn(Form, &[T], &mut [f32]) -> usize>(&mut self, convert: G) {
        let input = &self.inputs[self.slot];
        self.slot = (self.slot + 1) % self.inputs.len();
        let count = convert(
            self.form,
            std::hint::black_box(input),
            std::hint::black_box(&mut self.output),
        );
        std::hint::black_box((count, &self.output));
    }
}

fn bench_llc_case<T: Copy + Into<i32>>(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    prepare: fn(Form) -> RotatingIngress<T>,
    convert: fn(Form, &[T], &mut [f32]) -> usize,
    scalar: &str,
    simd: &str,
) {
    throughput(group, RotatingIngress::<T>::LEN);
    let mut work = prepare(Form::Scalar);
    group.bench_function(BenchmarkId::new("case", scalar), |b| {
        b.iter(|| work.run(convert));
    });
    if cfg!(any(
        target_feature = "neon",
        target_feature = "sse2",
        target_feature = "simd128"
    )) {
        let mut work = prepare(Form::Simd);
        group.bench_function(BenchmarkId::new("case", simd), |b| {
            b.iter(|| work.run(convert));
        });
    }
}

fn prepare_llc_i32(form: Form) -> RotatingIngress<i32> {
    RotatingIngress::prepare(form, full_i32, 2_147_483_648.0, apply_i32)
}

#[cfg(any(
    target_feature = "neon",
    target_feature = "sse2",
    target_feature = "simd128"
))]
#[metabench::benchmark(KERNEL_LLC_I32, "pcm_llc", "case", gungraun_setup = prepare_llc_i32)]
#[bench::case_i32_rust_scalar_64mib(Form::Scalar)]
#[bench::case_i32_bench_simd_64mib(Form::Simd)]
fn native_llc_i32(mut work: RotatingIngress<i32>) -> RotatingIngress<i32> {
    work.run(apply_i32);
    work
}

#[cfg(not(any(
    target_feature = "neon",
    target_feature = "sse2",
    target_feature = "simd128"
)))]
#[metabench::benchmark(KERNEL_LLC_I32, "pcm_llc", "case", gungraun_setup = prepare_llc_i32)]
#[bench::case_i32_rust_scalar_64mib(Form::Scalar)]
fn native_llc_i32(mut work: RotatingIngress<i32>) -> RotatingIngress<i32> {
    work.run(apply_i32);
    work
}

fn prepare_llc_dyadic_i16(form: Form) -> RotatingIngress<i16> {
    RotatingIngress::prepare(form, dyadic_i16, 32_768.0, apply_i16)
}

#[cfg(any(
    target_feature = "neon",
    target_feature = "sse2",
    target_feature = "simd128"
))]
#[metabench::benchmark(KERNEL_LLC_DYADIC_I16, "pcm_llc", "case", gungraun_setup = prepare_llc_dyadic_i16)]
#[bench::case_i16_dyadic_rust_scalar_64mib(Form::Scalar)]
#[bench::case_i16_dyadic_bench_simd_64mib(Form::Simd)]
fn native_llc_dyadic_i16(mut work: RotatingIngress<i16>) -> RotatingIngress<i16> {
    work.run(apply_i16);
    work
}

#[cfg(not(any(
    target_feature = "neon",
    target_feature = "sse2",
    target_feature = "simd128"
)))]
#[metabench::benchmark(KERNEL_LLC_DYADIC_I16, "pcm_llc", "case", gungraun_setup = prepare_llc_dyadic_i16)]
#[bench::case_i16_dyadic_rust_scalar_64mib(Form::Scalar)]
fn native_llc_dyadic_i16(mut work: RotatingIngress<i16>) -> RotatingIngress<i16> {
    work.run(apply_i16);
    work
}

fn prepare_llc_dyadic_i32(form: Form) -> RotatingIngress<i32> {
    RotatingIngress::prepare(form, dyadic_i32, 2_147_483_648.0, apply_i32)
}

#[cfg(any(
    target_feature = "neon",
    target_feature = "sse2",
    target_feature = "simd128"
))]
#[metabench::benchmark(KERNEL_LLC_DYADIC_I32, "pcm_llc", "case", gungraun_setup = prepare_llc_dyadic_i32)]
#[bench::case_i32_dyadic_rust_scalar_64mib(Form::Scalar)]
#[bench::case_i32_dyadic_bench_simd_64mib(Form::Simd)]
fn native_llc_dyadic_i32(mut work: RotatingIngress<i32>) -> RotatingIngress<i32> {
    work.run(apply_i32);
    work
}

#[cfg(not(any(
    target_feature = "neon",
    target_feature = "sse2",
    target_feature = "simd128"
)))]
#[metabench::benchmark(KERNEL_LLC_DYADIC_I32, "pcm_llc", "case", gungraun_setup = prepare_llc_dyadic_i32)]
#[bench::case_i32_dyadic_rust_scalar_64mib(Form::Scalar)]
fn native_llc_dyadic_i32(mut work: RotatingIngress<i32>) -> RotatingIngress<i32> {
    work.run(apply_i32);
    work
}

fn bench_llc(c: &mut Criterion) {
    let mut group = c.benchmark_group("pcm_llc");
    bench_llc_case(
        &mut group,
        prepare_llc_i32,
        apply_i32,
        "case_i32_rust_scalar_64mib",
        "case_i32_bench_simd_64mib",
    );
    bench_llc_case(
        &mut group,
        prepare_llc_dyadic_i16,
        apply_i16,
        "case_i16_dyadic_rust_scalar_64mib",
        "case_i16_dyadic_bench_simd_64mib",
    );
    bench_llc_case(
        &mut group,
        prepare_llc_dyadic_i32,
        apply_i32,
        "case_i32_dyadic_rust_scalar_64mib",
        "case_i32_dyadic_bench_simd_64mib",
    );
    group.finish();
}

fn pcm_comparisons(c: &mut Criterion) {
    let simd = !Level::new().is_fallback();
    bench_ingress(c, simd, lane_width(false));
    bench_gain32(c, simd, lane_width(false), "gain_f32", 1);
    bench_gain32(c, simd, lane_width(false), "gain_f32_equal_bytes", 2);
    bench_gain64(c, simd, lane_width(true), "gain_f64");
    bench_gain64(c, simd, lane_width(true), "gain_f64_equal_bytes");
    bench_pipeline(c, lane_width(false));
    bench_llc(c);
}
