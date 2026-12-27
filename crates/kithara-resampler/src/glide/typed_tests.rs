use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{
    HasPool, OverallBudget, Pool, PoolConfig, PoolError::OverallBudgetExceeded, PoolRegion,
    PoolSlot, VecKey,
};
use kithara_dsp::{
    filter::{Coefficients, Hertz, Type},
    interp::Interpolation,
};
use kithara_sample::{I24, Sample, SampleRepr, U24};
use kithara_test_utils::kithara;

use super::{GlideBackend, GlideConfig, GlideResampler, GlideSample};
use crate::{
    RatioGlide, Resampler, ResamplerBackend, ResamplerBuildError, ResamplerConfig,
    ResamplerControl, ResamplerError, ResamplerMode, ResamplerOptions, ResamplerSettings,
    create_resampler,
};

macro_rules! typed_pools {
    ($($name:ident: $ty:ty = $base:expr),+ $(,)?) => {
        #[derive(Pool)]
        struct TypedPools {
            raw: PoolSlot<f32>,
            integer: PoolSlot<VecKey<i128, 8>>,
            positions: PoolSlot<VecKey<(usize, f64), 8>>,
            double: PoolSlot<VecKey<f64, 8>>,
            f32s: PoolSlot<VecKey<Sample<f32>, 8>>,
            f64s: PoolSlot<VecKey<Sample<f64>, 8>>,
            $($name: PoolSlot<VecKey<Sample<$ty>, 8>>,)+
        }
        fn pools(bytes: usize) -> PoolRegion<TypedPools> {
            let config = PoolConfig::builder().max_buffers(64).build();
            TypedPools::builder(OverallBudget(bytes))
                .raw(config).integer(config).double(config).positions(config)
                .f32s(config).f64s(config)$(.$name(config))+
                .build().expect("typed pool budget")
        }
        $(
            #[kithara::test(native)]
            fn $name() {
                let b = $base;
                native_control::<$ty>([b, b + 2, b + 4, b + 6, b + 8], b + 1);
            }
        )+
    };
}

typed_pools!(
    signed_8: i8 = 100_i8, unsigned_8: u8 = 200_u8,
    signed_16: i16 = 30_000_i16, unsigned_16: u16 = 60_000_u16,
    signed_24: I24 = 8_000_000_i32, unsigned_24: U24 = 16_000_000_u32,
    signed_32: i32 = i32::MAX - 16, unsigned_32: u32 = u32::MAX - 16,
    signed_64: i64 = i64::MAX - 16, unsigned_64: u64 = u64::MAX - 16,
);

#[kithara::allow_block]
fn processor<T: GlideSample>(ratio: f64, anti_alias: bool) -> GlideResampler<T>
where
    TypedPools: HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
{
    let config = settings(ratio, 1, 32, 4 * 1024 * 1024);
    configured(config, anti_alias, Interpolation::Linear)
}

fn configured<T: GlideSample>(s: Settings, filter: bool, mode: Interpolation) -> GlideResampler<T>
where
    TypedPools: HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
{
    let backend = GlideBackend::with_config(GlideConfig {
        anti_alias: filter,
        interpolation: mode,
    })
    .for_sample::<T>();
    let builder = ResamplerConfig::builder().backend(backend);
    create_resampler(&builder.settings(s).build()).expect("typed Glide preparation")
}

type Settings = ResamplerSettings<TypedPools>;

fn settings(ratio: f64, channels: usize, chunk: usize, bytes: usize) -> Settings {
    ResamplerSettings::builder()
        .channels(NonZeroUsize::new(channels).expect("channels"))
        .mode(ResamplerMode::VariableRatio {
            sample_rate: NonZeroU32::new(48_000).expect("rate"),
            initial_ratio: ratio,
            glide: None,
        })
        .options(ResamplerOptions::builder().chunk_size(chunk).build())
        .pools(pools(bytes))
        .build()
}

fn glide<T: GlideSample>(mut r: GlideResampler<T>, frames: u32, target: f64) -> GlideResampler<T> {
    let frames = NonZeroU32::new(frames).expect("ramp");
    let command = RatioGlide::new(frames, target);
    let control = r.control_mut().expect("control");
    control.glide_ratio(command).expect("glide");
    r
}

fn process<T>(r: &mut impl Resampler<T>, src: &[T], dst: &mut [T]) -> (usize, usize) {
    let c = r.process_into_buffer(&[src], &mut [dst]).expect("process");
    (c.first(), c.second())
}

fn flush<T>(r: &mut impl Resampler<T>, src: &[T], dst: &mut [T]) -> (usize, usize) {
    let c = r.flush_into_buffer(&[src], &mut [dst]).expect("flush");
    (c.first(), c.second())
}

fn drain<T: Copy>(r: &mut impl Resampler<T>, input: &[T], cap: usize) -> (usize, Vec<T>) {
    let (mut result, mut consumed) = (Vec::new(), 0);
    for _ in 0..64 {
        let mut output = vec![input[0]; cap];
        let c = process(r, &input[consumed..], &mut output);
        consumed += c.0;
        result.extend_from_slice(&output[..c.1]);
        if c == (0, 0) {
            break;
        }
    }
    (consumed, result)
}

#[kithara::test(native)]
#[case::identical([4_096; 3])]
#[case::resize([3_072, 4_096, 3_072])]
fn typed_rebuild_keeps_exact_stereo_capacity(#[case] chunks: [usize; 3]) {
    let backend = GlideBackend::new().for_sample::<Sample<i32>>();
    let mut config = settings(1.0, 2, chunks[0], 1 << 20);
    for frames in chunks {
        config.options.chunk_size = frames;
        let stream = backend.build(&config).expect("stereo Glide");
        let bytes = (2 * (frames + 3) + 4) * size_of::<i128>()
            + (frames * 8 + 2) * (size_of::<(usize, f64)>() + 2 * size_of::<Sample<i32>>());
        let stats = config.pools.stats();
        assert_eq!(stats.allocated_bytes, bytes);
        assert!(stats.peak_allocated_bytes <= 1 << 20);
        drop(stream);
    }
}

#[kithara::test(native)]
fn position_and_output_planes_share_the_region_budget() {
    let backend = GlideBackend::new();
    let typed = backend.for_sample::<Sample<i64>>();
    for error in [
        backend.build(&settings(1.0, 2, 32, 2_700)).err(),
        typed.build(&settings(1.0, 2, 32, 6_000)).err(),
    ] {
        assert!(matches!(
            error,
            Some(ResamplerBuildError::Pool(OverallBudgetExceeded { .. }))
        ));
    }
}

fn native_control<T>(raw: [T::Raw; 5], midpoint: T::Raw)
where
    T: SampleRepr,
    Sample<T>: GlideSample,
    TypedPools: HasPool<<Sample<T> as GlideSample>::Pool>
        + HasPool<<Sample<T> as GlideSample>::Positions>
        + HasPool<<Sample<T> as GlideSample>::Output>,
    T::Raw: PartialEq,
{
    let input = raw.map(|raw| Sample::<T>::new(raw).expect("native fixture"));
    let mut resampler = processor::<Sample<T>>(1.0, false);
    let mut output = [input[0]; 10];
    assert_eq!(process(&mut resampler, &input, &mut output[..3]), (3, 3));
    assert_eq!(output.map(Sample::get)[..3], raw[..3]);
    resampler.reset();
    resampler
        .process_exact_span(&[&input[..]], &mut [&mut output[..]])
        .expect("span");
    let codes = [0, 1, 2, 9].map(|i| output[i].get());
    assert_eq!(codes, [raw[0], midpoint, raw[1], raw[4]]);
    let backend = GlideBackend::new().for_sample::<Sample<T>>();
    backend.validate_format::<T>().expect("native capability");
    assert!(!backend.supports_format::<u8>() || T::BIT_DEPTH == 8);
}

#[kithara::test(native)]
fn float_native_controls() {
    native_control::<f32>([-0.0, 0.5, 1.0, 1.5, 2.0], 0.25);
    let base = 1.0 + 2.0_f64.powi(-40);
    let values = [0.0, 0.5, 1.0, 1.5, 2.0].map(|x| base + x);
    native_control::<f64>(values, base + 0.25);
}

#[kithara::test(native)]
fn typed_unity_preserves_signed_zero_and_subnormal_bits() {
    let input = [-0.0, f64::from_bits(1), 1.0 + 2.0_f64.powi(-40)]
        .map(|x| Sample::<f64>::new(x).expect("finite"));
    let mut out = [Sample::<f64>::new(42.0).expect("sentinel"); 3];
    assert_eq!(process(&mut processor(1.0, true), &input, &mut out), (3, 3));
    let bits = |s: Sample<f64>| s.get().to_bits();
    assert_eq!(input.map(bits), out.map(bits));
}

#[kithara::test(native)]
fn unity_after_ramp_bypasses_filter_at_every_capacity() {
    let input = [0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0].map(|x| Sample::<f64>::new(x).expect("finite"));
    for (ratio, source) in [(0.5, &input[2..]), (1.5, &input[..])] {
        for capacity in [1, 2, 3, 8] {
            let mut stream = glide(processor(ratio, true), 3, 1.0);
            let (consumed, output) = drain(&mut stream, source, capacity);
            assert_eq!(consumed, source.len());
            assert_eq!(output[3..], input[4..]);
        }
    }
    let mut stream = glide(processor(1.5, true), 3, 1.0);
    let mut out = [input[0]; 3];
    assert_eq!(process(&mut stream, &input[..4], &mut out), (3, 3));
    assert_eq!(flush(&mut stream, &input[3..], &mut out), (4, 3));
    assert_eq!(out, input[4..]);
    for phase in [0.5, 1e-6] {
        let mut r = glide(processor(1.0 + phase / 2.0, false), 3, 1.0);
        let (_, output) = drain(&mut r, &input, 2);
        assert_eq!(output[3].get(), (3.0_f64 + phase).fract());
    }
}

#[kithara::test(native)]
fn unity_after_held_frames_preserves_the_impulse() {
    let input = [0., 0., 0., 0., 0., 1., 0., 0.].map(|x| Sample::<f64>::new(x).expect("finite"));
    for sizes in [&[6_usize][..], &[1, 5][..]] {
        let mut stream = glide(processor(1.0, true), 1, 0.8);
        let mut out = [input[0]; 6];
        let mut taken = 0;
        for &size in sizes {
            let (used, written) = process(&mut stream, &input[taken..], &mut out[..size]);
            assert_eq!(written, size);
            taken += used;
        }
        assert_eq!(taken, 5);
        stream.set_ratio(1.0).expect("ratio");
        assert_eq!(process(&mut stream, &input[taken..], &mut out[..3]), (3, 3));
        assert_eq!(out[..3], input[taken..]);
    }
}

#[kithara::test(native)]
fn unity_after_rounded_product_preserves_the_impulse() {
    for (ratio, warm, skip, len, chunk, streaming) in [
        (1.1, 50, 55, 65, 128, true),
        (1.15, 100, 114, 129, 256, false),
    ] {
        let zero = Sample::<f64>::new(0.0).expect("zero");
        let mut input = vec![zero; skip + len + usize::from(streaming)];
        input[skip + len - 1] = Sample::<f64>::new(1.0).expect("impulse");
        let render = |capacity| {
            let config = settings(ratio, 1, chunk, 4 * 1024 * 1024);
            let mut r = configured(config, true, Interpolation::Linear);
            let mut out = vec![zero; len];
            assert_eq!(process(&mut r, &input, &mut out[..warm]), (skip, warm));
            r.set_ratio(1.0).expect("ratio");
            for (i, dst) in out.chunks_mut(capacity).enumerate() {
                let src = &input[skip + i * capacity..];
                let step = if streaming { process } else { flush };
                assert_eq!(step(&mut r, src, dst), (dst.len(), dst.len()));
            }
            out
        };
        let expected = render(len);
        assert_eq!(render(64), expected);
        if streaming {
            assert_eq!(expected, input[skip..skip + len]);
        } else {
            assert_eq!(render(128), expected);
        }
    }
}

#[kithara::test(native)]
fn unity_boundary_is_independent_of_input_and_output_splits() {
    for (ratio, frames, end, chunk) in [(2.4, 9_u16, 16, 32), (8.0, 25, 116, 128)] {
        let n = usize::from(frames);
        let prior = end - 2;
        let mut input = vec![Sample::<f64>::new(0.0).expect("zero"); end + 2];
        input[end] = Sample::<f64>::new(1.0).expect("impulse");
        let mut out = vec![input[0]; n];
        let s = settings(ratio, 1, chunk, 4 * 1024 * 1024);
        let build = || configured(s.clone(), true, Interpolation::Linear);
        let start = || glide(build(), frames.into(), 1.0);
        let mut split = start();
        let dst = &mut out[..n - 1];
        assert_eq!(flush(&mut split, &input[..end], dst), (prior, n - 1));
        assert_eq!(flush(&mut split, &input[prior..end], dst), (2, 1));
        assert_eq!(flush(&mut start(), &input[..end], &mut out), (end, n));
        for len in [input.len(), end - 1] {
            let mut r = start();
            let a = process(&mut r, &input[..len], &mut out);
            if len < end {
                assert_eq!(a, (prior, n - 1));
                assert_eq!(flush(&mut r, &input[prior..], &mut out), (2, 1));
            } else {
                assert_eq!(a, (end, n));
            }
            assert_eq!(flush(&mut r, &input[end..], &mut out), (2, 2));
            assert_eq!(out[..2], input[end..]);
        }
    }
}

#[kithara::test(native)]
fn pending_impulse_keeps_the_ramp_cutoff_across_input_splits() {
    let input = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0].map(|x| Sample::<f64>::new(x).expect("finite"));
    let render = |end: usize| {
        let mut stream = glide(processor::<Sample<f64>>(1.5625, true), 3, 1.0);
        let mut out = [input[0]; 3];
        let a = process(&mut stream, &input[..end], &mut out);
        assert_eq!(a, (4.min(end - 1), 3));
        let ramp = out;
        assert_eq!(flush(&mut stream, &input[a.0..], &mut out), (7 - a.0, 3));
        (ramp, out)
    };
    assert_eq!(render(4), render(7));
}

#[kithara::test(native)]
fn absolute_coordinates_survive_output_splits() {
    let mut input = [Sample::<i64>::new(0).expect("zero"); 9];
    input[7] = Sample::<i64>::new(1 << 60).expect("impulse");
    let run = |cap| drain(&mut processor(1.4, false), &input, cap);
    let whole = run(6);
    assert_eq!(whole.1[5], input[7]);
    assert_eq!(run(3), whole);
}

#[kithara::test(native)]
fn typed_ramp_capacity_and_reset_preserve_phase() {
    let input: Vec<_> = (0_i64..31)
        .map(|x| Sample::<i64>::new((1_i64 << 60) + x * 16).expect("native"))
        .collect();
    let render = |cap| drain(&mut glide(processor(0.75, false), 9, 1.25), &input, cap);
    let whole = render(32);
    assert_eq!(render(1), whole);
    let (mut reference, mut position) = (Vec::new(), 0.0_f64);
    for frame in 0..64_u32 {
        if position >= 30.0 {
            break;
        }
        let delta = num_traits::ToPrimitive::to_i64(&(position * 16.0).round()).expect("ref");
        reference.push((1_i64 << 60) + delta);
        position += 0.75 + f64::from(frame.min(9)) * (0.5 / 9.0);
    }
    assert!(whole.1.into_iter().map(Sample::get).eq(reference));
    let [mut live, mut fresh] = std::array::from_fn(|_| processor::<Sample<i64>>(1.25, true));
    let mut scratch = vec![input[0]; 32];
    process(&mut live, &input, &mut scratch);
    live.reset();
    let mut expected = scratch.clone();
    let a = flush(&mut live, &input[..13], &mut scratch);
    let b = flush(&mut fresh, &input[..13], &mut expected);
    assert_eq!(a, b);
    assert_eq!(scratch[..a.1], expected[..b.1]);
    assert_drained(&mut live, &mut scratch);
}

fn assert_drained<T: GlideSample>(stream: &mut GlideResampler<T>, output: &mut [T]) {
    let mut planes = [output];
    for _ in 0..3 {
        assert_eq!(stream.drain_into_buffer(&mut planes).expect("drain"), 0);
    }
}

#[kithara::test(native)]
fn typed_final_frame_is_emitted_once_and_bad_capacity_preserves_state() {
    let sample = Sample::<u64>::new(u64::MAX - 3).expect("sample");
    let mut resampler = processor::<Sample<u64>>(0.5, false);
    let sentinel = Sample::<u64>::new(0).expect("sentinel");
    let mut output = [sentinel; 4];
    assert_eq!(flush(&mut resampler, &[sample], &mut []), (0, 0));
    let counts = flush(&mut resampler, &[sample], &mut output);
    assert_eq!(counts, (1, 2));
    assert!(output[..2].iter().all(|s| s.get() == sample.get()));
    assert_eq!(output[2..], [sentinel; 2]);
    assert_drained(&mut resampler, &mut output);
    let after_end = resampler.process_into_buffer(&[&[sample]], &mut [&mut output]);
    assert!(after_end.is_err());
    resampler.reset();
    assert_eq!(flush(&mut resampler, &[sample], &mut output), counts);
}

#[kithara::test(native)]
fn partitioned_flush_consumes_the_last_frame_without_extra_output() {
    let sample = Sample::<i64>::new(123).expect("sample");
    let check = |frames: u16, total: u16, capacities: &[usize]| {
        let ratio = f64::from(frames) / f64::from(total);
        let (frames, total) = (usize::from(frames), usize::from(total));
        let input = vec![sample; frames];
        let s = settings(ratio, 1, frames.max(32), 4 * 1024 * 1024);
        for &capacity in capacities {
            let mut resampler = configured(s.clone(), false, Interpolation::Linear);
            let mut consumed = 0;
            for start in (0..total).step_by(capacity) {
                let mut output = vec![Sample::<i64>::new(0).expect("sentinel"); capacity];
                let c = flush(&mut resampler, &input[consumed..], &mut output);
                let end = (start + capacity).min(total);
                consumed += c.0;
                assert_eq!((consumed, c.1), (end * frames / total, end - start));
                assert!(output[..end - start].iter().all(|&v| v == sample));
            }
        }
    };
    for (frames, total) in [(1, 6), (1, 7), (3, 21), (3, 7)] {
        let capacities: Vec<_> = (1..=usize::from(total) + 1).collect();
        check(frames, total, &capacities);
    }
    check(63, 90, &[1, 30, 90, 91]);
    let mut sub = processor::<Sample<i64>>(0.25_f64.next_down(), false);
    let mut out = [sample; 5];
    assert_eq!(flush(&mut sub, &[sample], &mut out), (1, 4));
    let mut ramp_sub = glide(processor::<Sample<i64>>(1.0_f64.next_down(), false), 2, 1.0);
    assert_eq!(flush(&mut ramp_sub, &[sample], &mut out[..2]), (1, 1));
    for (ratio, steps, min_consumed) in [
        (1.0_f64.next_down(), 3, 2),
        (44_100.0 / 48_000.0, 180, 180),
        (54_400.0 / 48_000.0, 40, 40),
    ] {
        let config = settings(ratio, 1, 1, 4 * 1024 * 1024);
        let mut stream = configured(config, false, Interpolation::Linear);
        let mut consumed = 0;
        for _ in 0..steps {
            let c = process(&mut stream, &[sample; 2], &mut out[..2]);
            assert_ne!(c, (0, 0));
            consumed += c.0;
        }
        assert!(consumed >= min_consumed);
    }
}

#[kithara::allow_block]
fn release<T>(value: T) {
    drop(value);
}

#[kithara::test(native)]
async fn typed_filter_retuning_uses_only_prepared_storage() {
    type Pcm = Sample<i64>;

    #[kithara::no_block(budget_ms = 1_000)]
    async fn process(r: &mut GlideResampler<Pcm>, input: &[Pcm], output: &mut [Pcm]) {
        r.process_exact_span(&[input], &mut [output])
            .expect("prepared filter and interpolation storage");
    }
    let mut resampler = processor(1.0, true);
    let input = [Pcm::new((1_i64 << 60) + 1).expect("native fixture"); 16];
    let mut output = input;
    for frames in [8, 4, 16, 8] {
        process(&mut resampler, &input, &mut output[..frames]).await;
    }
    release(resampler);
}

#[kithara::test(native)]
async fn typed_rejection_preserves_all_planes_and_stream_state() {
    #[kithara::allow_block]
    fn build(anti_alias: bool) -> GlideResampler<Sample<f64>> {
        let s = settings(0.75, 2, 32, 4 * 1024 * 1024);
        glide(configured(s, anti_alias, Interpolation::Hermite), 9, 1.25)
    }

    #[kithara::no_block(budget_ms = 1_000)]
    async fn check(processors: &mut [GlideResampler<Sample<f64>>; 2], exact: bool) {
        let [live, fresh] = processors;
        let good = [Sample::<f64>::new(0.25).expect("sample"); 16];
        let bad = std::array::from_fn::<_, 16, _>(|frame| {
            Sample::<f64>::new(if frame % 2 == 0 { f64::MAX } else { -f64::MAX }).expect("finite")
        });
        let sentinel = Sample::<f64>::new(42.0).expect("sentinel");
        let mut output = [[sentinel; 10]; 2];
        for ratio in [f64::NAN, 0.0, 9.0] {
            let result = live.control_mut().expect("control").set_ratio(ratio);
            assert!(matches!(result, Err(ResamplerError::InvalidRatio(_))));
        }
        let mut planes = output.each_mut().map(<[_; 10]>::as_mut_slice);
        let failure = if exact {
            live.process_exact_span(&[&good[..], &bad[..]], &mut planes)
        } else {
            live.process_into_buffer(&[&good, &bad], &mut planes)
                .map(|_| ())
        };
        assert!(failure.is_err(), "extreme input must fail");
        assert_eq!(output, [[sentinel; 10]; 2]);
        let retry = |r: &mut GlideResampler<Sample<f64>>| {
            let mut result = output;
            let mut planes = result.each_mut().map(<[_; 10]>::as_mut_slice);
            let counts = r
                .process_into_buffer(&[&good, &good], &mut planes)
                .expect("retry");
            (counts, result.map(|plane| plane.map(|s| s.get().to_bits())))
        };
        assert_eq!(retry(live), retry(fresh));
    }
    for (filter, exact) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut processors = [build(filter), build(filter)];
        check(&mut processors, exact).await;
        release(processors);
    }
}

#[kithara::test(native)]
fn anti_alias_glide_partitions_match_independent_recurrence() {
    let wave = [0.75, -0.5, -0.5].map(|x| Sample::<f64>::new(x).expect("sample"));
    let input = std::array::from_fn::<_, 31, _>(|i| wave[i % 3]);
    let design = |ratio: f64| {
        let rate = Hertz::from_hz(48_000.0).expect("rate");
        let cutoff = Hertz::from_hz(0.9 * 48_000.0 / (2.0 * ratio.max(1.0))).expect("cutoff");
        Coefficients::from_params(Type::LowPass, rate, cutoff, std::f64::consts::FRAC_1_SQRT_2)
            .expect("design")
    };
    let run = |mut h: [f64; 4], c: Coefficients<f64>, slice: &[Sample<f64>]| {
        let gains = [c.b0, c.b1, c.b2, -c.a1, -c.a2];
        let mut out = Vec::with_capacity(slice.len());
        for sample in slice {
            let x = sample.get();
            let taps = [x, h[0], h[1], h[2], h[3]];
            let terms = taps.into_iter().zip(gains);
            let y = terms.fold(0.0, |sum, (v, g)| v.mul_add(g, sum));
            h = [x, h[0], y, h[2]];
            out.push(y);
        }
        (h, out)
    };
    for (from, to) in [(0.75_f64, 1.5_f64), (1.5, 0.75)] {
        let split = if from > to { 10 } else { input.len() };
        let (h, mut ramp_f) = run([input[0].get(); 4], design(from.max(to)), &input[..split]);
        let mut post_f = ramp_f.clone();
        ramp_f.extend(run(h, design(from.max(to)), &input[split..]).1);
        post_f.extend(run(h, design(to), &input[split..]).1);
        let step = (to - from) / 9.0;
        let (mut reference, mut pos) = (Vec::new(), 0.0_f64);
        for frame in 0..64_u32 {
            if pos >= 30.0 {
                break;
            }
            let plane = if frame < 9 { &ramp_f } else { &post_f };
            let b = num_traits::ToPrimitive::to_usize(&pos.floor()).expect("coordinate");
            reference.push((plane[b + 1] - plane[b]).mul_add(pos.fract(), plane[b]));
            let rate = from + f64::from(frame) * step;
            pos += if frame < 9 { rate } else { to };
        }
        for capacity in [1, 3, 32] {
            let mut resampler = glide(processor::<Sample<f64>>(from, true), 9, to);
            let (_, actual) = drain(&mut resampler, &input, capacity);
            assert_eq!(actual.len(), reference.len());
            for (a, b) in actual.iter().zip(&reference) {
                let value = a.get();
                assert!((value - b).abs() < 1e-12, "cap {capacity}: {value} vs {b}");
            }
        }
    }
    let mut unity = processor::<Sample<f64>>(2.0, true);
    let mut out = [Sample::<f64>::new(0.0).expect("zero"); 8];
    process(&mut unity, &input[..8], &mut out[..3]);
    unity.set_ratio(1.0).expect("ratio");
    assert_eq!(process(&mut unity, &input[..8], &mut out), (8, 8));
    assert_eq!(out, input[..8]);
}

#[kithara::test(native)]
#[case::short(4, -0.5)]
#[case::precision(1_026, -1.0)]
fn fractional_hold_preserves_f32_flush_partitions(#[case] frames: usize, #[case] tail: f32) {
    let delta = 1.0 / 16_384.0;
    let mut input = vec![0.0_f32; frames + 1];
    input[..3].copy_from_slice(&[0.0, 0.25, 0.5]);
    input[frames - 1..].copy_from_slice(&[tail, 1.0]);
    let render = |cap| {
        let s = settings(2.0 + delta, 1, input.len().max(32), 1 << 20);
        let mut r = configured(s, false, Interpolation::Linear);
        let mut out = vec![0.0; frames];
        assert_eq!(process(&mut r, &input, &mut out[..1]), (2, 1));
        r.set_ratio(1.0 - delta).expect("ratio");
        let (first, rest) = out.split_at_mut(cap);
        let mut taken = 2;
        for dst in [first, rest].into_iter().filter(|dst| !dst.is_empty()) {
            let (used, written) = flush(&mut r, &input[taken..], dst);
            assert_eq!(written, dst.len());
            taken += used;
        }
        assert_eq!(taken, input.len());
        out.into_iter().map(f32::to_bits).collect::<Vec<_>>()
    };
    let whole = render(frames);
    for cap in [1, 2, frames - 1] {
        assert_eq!(render(cap), whole, "split {cap}");
    }
}

#[kithara::test(native)]
fn pending_only_unity_block_preserves_filter_history() {
    let input = [0., 0., 1., 0.].map(|x| Sample::<f64>::new(x).expect("finite"));
    let render = |end: usize| {
        let mut r = glide(processor(3.0, true), 1, 1.0);
        let mut out = [input[0]];
        assert_eq!(process(&mut r, &input[..end], &mut out), (end - 1, 1));
        if end == 2 {
            assert_eq!(process(&mut r, &input[1..3], &mut out), (2, 0));
        }
        r.set_ratio(2.0).expect("ratio");
        assert_eq!(flush(&mut r, &input[3..], &mut out), (1, 1));
        out
    };
    assert_eq!(render(4), render(2));
}

#[kithara::test(native)]
fn intermediate_ramp_retains_unity_phase() {
    let cases = [(175, 714, 714, true, 1.0), (150, 677, 678, false, 0.625)];
    for (frames, end, impulse, filter, first) in cases {
        let s = settings(7.125, 1, 1024, 1 << 20);
        let mut r = glide(configured(s, filter, Interpolation::Linear), 200, 0.125);
        let mut input = [Sample::<f64>::new(0.0).expect("zero"); 716];
        input[impulse] = Sample::<f64>::new(1.0).expect("impulse");
        let mut out = [input[0]; 175];
        assert_eq!(process(&mut r, &input, &mut out[..frames]), (end, frames));
        r.set_ratio(1.0).expect("ratio");
        let left = input.len() - end;
        assert_eq!(flush(&mut r, &input[end..], &mut out), (left, left));
        assert_eq!([out[0].get(), out[1].get()], [first, 1.0 - first]);
    }
}

#[kithara::test(native)]
fn consecutive_glides_reach_unity_on_the_impulse() {
    let mut input = [Sample::<f64>::new(0.0).expect("zero"); 8];
    input[6] = Sample::<f64>::new(1.0).expect("impulse");
    let mut out = [input[0]; 3];
    for (mid, n, target, k) in [(2.8, 3, 1.0, 1), (1.275, 6, 2.775, 2)] {
        let mut r = glide(processor(3.2, true), 1, mid);
        assert_eq!(process(&mut r, &input, &mut out[..1]), (3, 1));
        r = glide(r, n, target);
        assert_eq!(process(&mut r, &input[3..], &mut out[..k]), (3, k));
        r.set_ratio(1.0).expect("ratio");
        assert_eq!(flush(&mut r, &input[6..], &mut out), (2, 2));
        assert_eq!(out[..2], input[6..]);
    }
}
