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
        .map(|&code| Sample::new(code).expect("valid benchmark code"))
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
        let [left, right] = planes else {
            unreachable!("stereo")
        };
        let mut slices = [left.as_mut_slice(), right.as_mut_slice()];
        deinterleave_typed_into_at(source, &mut slices, 0).expect("split");
    };
    for frames in TYPED_SIZES {
        let size = frames * channels.get();
        for off in [0_usize, 1] {
            let (input, start) = prefixed(&typed_codes::<T>(&fill(size)), off, poison);
            let source = || {
                let samples = SampleSlice::try_from_samples(&input[start..]).expect("samples");
                Interleaved::new(samples, spec, FrameCount::new(frames)).expect("stereo shape")
            };
            let mut planes = vec![vec![poison; frames]; channels.get()];
            split(source(), &mut planes);
            for (channel, plane) in planes.iter().enumerate() {
                let expected = input[start + channel..].iter().step_by(channels.get());
                assert!(plane.iter().eq(expected));
            }
            assert!(input[..start].iter().all(|code| *code == poison));
            let mut joined = vec![poison; size + SUFFIX];
            for (frame, pair) in joined[..size].chunks_exact_mut(2).enumerate() {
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

fn gain_pair<T: pcm::Kernel>(
    c: &mut Criterion,
    name: &str,
    input: Vec<Sample<T>>,
    gain: T::Gain,
    scale: impl Fn(Sample<T>) -> Sample<T>,
) where
    Sample<T>: PartialEq,
{
    let mut group = c.benchmark_group(format!("typed_gain_{name}_{}", input.len()));
    let scalar = |samples: &mut [Sample<T>]| {
        for sample in samples {
            *sample = scale(*sample);
        }
    };
    let mut expected = input.clone();
    scalar(&mut expected);
    throughput(&mut group, input.len());
    group.bench_function("independent_scalar", |b| {
        b.iter_batched_ref(|| input.clone(), |buf| scalar(buf), BatchSize::SmallInput);
    });
    for route in [Route::Scalar, Route::Simd, Route::Default] {
        let mut actual = input.clone();
        let result = routes::scale_in_place(&mut actual, gain, Store::Checked, route);
        if matches!(result, Err(PcmError::SimdUnavailable)) {
            assert_eq!(route, Route::Simd);
            continue;
        }
        let (_, meta) = result.expect("available gain route");
        assert_eq!(actual, expected);
        let id = format!("{:?}_{:?}_{}", route, meta.working, meta.target);
        group.bench_function(id, |b| {
            b.iter_batched_ref(
                || input.clone(),
                |buf| {
                    routes::scale_in_place(buf, gain, Store::Checked, route).expect("gain");
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn typed_pcm_comparisons(c: &mut Criterion) {
    bench_layout::<f32, _>(c, "typed_layout_f32", POISON32, dyadic_f32, false);
    bench_layout::<i16, _>(c, "typed_layout_i16", POISON16, even_i16, false);
    bench_layout::<f64, _>(c, "typed_layout_f64", 7.0, dyadic_f64, true);
    let half = BinaryGain::try_new(1, 1).expect("half");
    for size in TYPED_SIZES {
        gain_pair(c, "i16", typed_codes::<i16>(&even_i16(size)), half, |x| {
            Sample::new(x.get() / 2).expect("even half")
        });
        gain_pair(
            c,
            "f32",
            typed_codes::<f32>(&dyadic_f32(size)),
            GAIN32,
            |x| x.checked_scale(GAIN32).expect("finite gain"),
        );
        gain_pair(
            c,
            "f64",
            typed_codes::<f64>(&dyadic_f64(size)),
            GAIN64,
            |x| x.checked_scale(GAIN64).expect("finite gain"),
        );
    }
}
