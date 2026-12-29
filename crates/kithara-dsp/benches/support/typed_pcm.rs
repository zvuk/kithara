use kithara_dsp::{
    deinterleave_typed_into_at,
    pcm::{self, BinaryGain, PcmError, Route, Store, routes},
};
use kithara_sample::{Sample, SampleRepr, SampleSlice};
use kithara_signal::Interleaved;

const TYPED_SIZES: [usize; 3] = [128, 512, 513];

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

fn dyadic_f64(len: usize) -> Vec<f64> {
    dyadic_f32(len).into_iter().map(f64::from).collect()
}

fn bench_layout<T, F>(c: &mut Criterion, name: &str, poison: T::Raw, fill: F, wide: bool)
where
    T: SampleRepr,
    Sample<T>: PartialEq,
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
            let mut joined = vec![poison; size + SUFFIX];
            for (frame, pair) in joined[..size].as_chunks_mut::<2>().0.iter_mut().enumerate() {
                pair.copy_from_slice(&[planes[0][frame], planes[1][frame]]);
            }
            assert_eq!(&joined[..size], &input[start..]);
            assert!(joined[size..].iter().all(|code| *code == poison));
            throughput(&mut group, size);
            let id = case_id(channels.get(), off, "split", size, lane_width(wide));
            group.bench_function(id, move |b| {
                b.iter(|| split(std::hint::black_box(source()), &mut planes));
            });
        }
    }
    group.finish();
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

macro_rules! gain_probes {
    ($id:ident, $group:literal, $native:ident, $criterion:ident, $prepare:ident,
     $ty:ty, $gain:expr, $poison:expr, $convert:expr;
     $($case:ident => ($route:ident, $channels:literal, $offset:literal)),+ $(,)?) => {
        fn $prepare(shape: GainShape) -> HalfGain<$ty> {
            prepare_half_gain(shape, $gain, $poison, $convert)
        }

        #[metabench::benchmark($id, $group, "case", gungraun_setup = $prepare)]
        $(
            #[benches::$case(iter = gain_shapes::<$ty>($gain, Route::$route, $channels, $offset))]
        )+
        fn $native(mut work: HalfGain<$ty>) -> HalfGain<$ty> {
            std::hint::black_box(work.run());
            work
        }

        fn $criterion(c: &mut Criterion) {
            let mut group = c.benchmark_group($group);
            let mut cases = Vec::new();
            $(
                let shapes = gain_shapes::<$ty>($gain, Route::$route, $channels, $offset);
                for (index, shape) in shapes.into_iter().enumerate() {
                    let id = BenchmarkId::new("case", format!("{}_{index}", stringify!($case)));
                    cases.push((id, shape));
                }
            )+
            cases.sort_by_key(|(_, shape)| shape.size);
            for (id, shape) in cases {
                throughput(&mut group, shape.size);
                group.bench_function(id, |b| {
                    b.iter_batched(|| $prepare(shape), $native, BatchSize::SmallInput);
                });
            }
            group.finish();
        }
    };
}

macro_rules! gain_matrix {
    ($($args:tt)*) => {
        gain_probes! {
            $($args)*;
            case_scalar_1ch_off0 => (Scalar, 1, 0),
            case_scalar_1ch_off1 => (Scalar, 1, 1),
            case_scalar_2ch_off0 => (Scalar, 2, 0),
            case_scalar_2ch_off1 => (Scalar, 2, 1),
            case_simd_1ch_off0 => (Simd, 1, 0),
            case_simd_1ch_off1 => (Simd, 1, 1),
            case_simd_2ch_off0 => (Simd, 2, 0),
            case_simd_2ch_off1 => (Simd, 2, 1),
            case_default_1ch_off0 => (Default, 1, 0),
            case_default_1ch_off1 => (Default, 1, 1),
            case_default_2ch_off0 => (Default, 2, 0),
            case_default_2ch_off1 => (Default, 2, 1),
        }
    };
}

gain_matrix!(
    KERNEL_HALF_I16,
    "pcm_half_gain_i16",
    native_half_i16,
    bench_half_i16,
    prepare_half_i16,
    i16,
    BinaryGain::try_new(1, 1).expect("half"),
    POISON16,
    |x| x
);

gain_matrix!(
    KERNEL_HALF_F32,
    "pcm_half_gain_f32",
    native_half_f32,
    bench_half_f32,
    prepare_half_f32,
    f32,
    GAIN32,
    POISON32,
    |x| f32::from(x) / 32_768.0
);

gain_matrix!(
    KERNEL_HALF_F64,
    "pcm_half_gain_f64",
    native_half_f64,
    bench_half_f64,
    prepare_half_f64,
    f64,
    GAIN64,
    7.0,
    |x| f64::from(x) / 32_768.0
);

fn typed_pcm_comparisons(c: &mut Criterion) {
    bench_layout::<f32, _>(c, "typed_layout_f32", POISON32, dyadic_f32, false);
    bench_layout::<i16, _>(c, "typed_layout_i16", POISON16, even_i16, false);
    bench_layout::<f64, _>(c, "typed_layout_f64", 7.0, dyadic_f64, true);
    let half = BinaryGain::try_new(1, 1).expect("half");
    bench_half_i16(c);
    bench_half_f32(c);
    bench_half_f64(c);
    for size in TYPED_SIZES {
        let input = typed_codes::<i16>(&even_i16(size));
        gain_pair(c, "i16", &input, half, |x| {
            Sample::new(x.get() / 2).expect("even half")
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
