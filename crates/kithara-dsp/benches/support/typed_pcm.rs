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

fn gain_pair<T: pcm::Kernel, F: Fn(Sample<T>) -> Sample<T>>(
    c: &mut Criterion,
    name: &str,
    input: Vec<Sample<T>>,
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
        let id = format!("{route:?}_{:?}_{}", meta.working, meta.target);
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

fn i16_lane_width() -> usize {
    fn width<S: Simd>(_: S) -> usize {
        S::i16s::LEN
    }
    dispatch!(Level::new(), simd => width(simd))
}

fn matched_gain<T, F>(
    c: &mut Criterion,
    name: &str,
    lanes: usize,
    gain: T::Gain,
    poison: T::Raw,
    convert: F,
) where
    T: pcm::Kernel,
    Sample<T>: PartialEq,
    F: Fn(i16) -> T::Raw,
{
    let mut group = c.benchmark_group(format!("pcm_half_gain_{name}"));
    let poison = Sample::<T>::new(poison).expect("valid poison");
    let sample = |code| Sample::<T>::new(convert(code)).expect("dyadic input");
    for frames in probe_sizes(i16_lane_width()) {
        for channels in [1, 2] {
            let size = frames * channels;
            let codes = dyadic_i16(size);
            let input: Vec<_> = codes.iter().copied().map(sample).collect();
            let expected: Vec<_> = codes.iter().map(|&code| sample(code / 2)).collect();
            throughput(&mut group, size);
            for off in [0, 1] {
                let prepare = || {
                    let (mut data, start) = prefixed(&input, off, poison);
                    data.extend(std::iter::repeat_n(poison, SUFFIX));
                    (data, start)
                };
                for route in [Route::Scalar, Route::Simd, Route::Default] {
                    let run = |buf: &mut [Sample<T>]| {
                        routes::scale_in_place(buf, gain, Store::Checked, route)
                    };
                    let (mut probe, start) = prepare();
                    let end = start + size;
                    let result = run(&mut probe[start..end]);
                    if matches!(result, Err(PcmError::SimdUnavailable)) {
                        assert_eq!(route, Route::Simd);
                        continue;
                    }
                    let (count, meta) = result.expect("available gain route");
                    assert_eq!(count, size);
                    assert_eq!(&probe[start..end], expected.as_slice());
                    assert!(
                        probe[..start]
                            .iter()
                            .chain(&probe[end..])
                            .all(|&v| v == poison)
                    );
                    let label = format!(
                        "{route:?}_{:?}_{:?}_{}",
                        meta.form, meta.working, meta.target
                    );
                    let id = case_id(channels, off, &label, size, lanes);
                    group.bench_function(id, |b| {
                        b.iter_batched_ref(
                            prepare,
                            |(buf, start)| {
                                let data = &mut buf[*start..*start + size];
                                let result = run(data).expect("gain");
                                std::hint::black_box((result, data));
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

fn typed_pcm_comparisons(c: &mut Criterion) {
    bench_layout::<f32, _>(c, "typed_layout_f32", POISON32, dyadic_f32, false);
    bench_layout::<i16, _>(c, "typed_layout_i16", POISON16, even_i16, false);
    bench_layout::<f64, _>(c, "typed_layout_f64", 7.0, dyadic_f64, true);
    let half = BinaryGain::try_new(1, 1).expect("half");
    matched_gain::<i16, _>(c, "i16", i16_lane_width(), half, POISON16, |x| x);
    matched_gain::<f32, _>(c, "f32", lane_width(false), GAIN32, POISON32, |x| {
        f32::from(x) / 32_768.0
    });
    matched_gain::<f64, _>(c, "f64", lane_width(true), GAIN64, 7.0, |x| {
        f64::from(x) / 32_768.0
    });
    for size in TYPED_SIZES {
        gain_pair(c, "i16", typed_codes::<i16>(&even_i16(size)), half, |x| {
            Sample::new(x.get() / 2).expect("even half")
        });
        let input = typed_codes::<f32>(&dyadic_f32(size));
        gain_pair(c, "f32", input, GAIN32, |x| {
            x.checked_scale(GAIN32).expect("finite gain")
        });
        let input = typed_codes::<f64>(&dyadic_f64(size));
        gain_pair(c, "f64", input, GAIN64, |x| {
            x.checked_scale(GAIN64).expect("finite gain")
        });
    }
}
