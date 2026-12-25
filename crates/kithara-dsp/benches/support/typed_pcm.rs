const TYPED_SIZES: [usize; 3] = [128, 512, 513];

fn typed_codes<T: kithara_sample::SampleRepr>(codes: &[T::Raw]) -> Vec<kithara_sample::Sample<T>> {
    codes
        .iter()
        .map(|&code| kithara_sample::Sample::new(code).expect("valid benchmark code"))
        .collect()
}

fn split_codes<T: Copy>(input: &[T], channels: usize, planes: &mut [Vec<T>]) {
    for (channel, plane) in planes.iter_mut().enumerate().take(channels) {
        for (frame, slot) in plane.iter_mut().enumerate() {
            if let Some(&code) = input.get(frame * channels + channel) {
                *slot = code;
            }
        }
    }
}

fn join_codes<T: Copy>(planes: &[Vec<T>], channels: usize, output: &mut [T]) {
    for (frame, chunk) in output.chunks_exact_mut(channels).enumerate() {
        for (channel, slot) in chunk.iter_mut().enumerate() {
            if let Some(&code) = planes.get(channel).and_then(|plane| plane.get(frame)) {
                *slot = code;
            }
        }
    }
}

fn even_i16(len: usize) -> Vec<i16> {
    (0..len)
        .map(|i| (i16::try_from(i % 32).unwrap_or(0) - 16) * 2)
        .collect()
}

fn bench_layout<T, F>(c: &mut Criterion, name: &str, poison: T::Raw, fill: F, wide: bool)
where
    T: kithara_sample::SampleRepr,
    kithara_sample::Sample<T>: PartialEq,
    F: Fn(usize) -> Vec<T::Raw>,
{
    let mut group = c.benchmark_group(name);
    let channels = consts::TWO;
    let poison = kithara_sample::Sample::<T>::new(poison).expect("valid poison");
    let spec = AudioSpec::stereo(NonZeroU32::MIN);
    for frames in TYPED_SIZES {
        let size = frames * channels.get();
        for off in [0_usize, 1] {
            let (input, start) = prefixed(&typed_codes::<T>(&fill(size)), off, poison);
            let mut expect = vec![vec![poison; frames]; channels.get()];
            split_codes(&input[start..], channels.get(), &mut expect);
            let mut planes = vec![vec![poison; frames]; channels.get()];
            let source = kithara_signal::Interleaved::<T>::new(
                kithara_sample::SampleSlice::try_from_samples(&input[start..]).expect("samples"),
                spec,
                FrameCount::new(frames),
            )
            .expect("stereo shape");
            let mut slices: Vec<_> = planes.iter_mut().map(Vec::as_mut_slice).collect();
            kithara_dsp::deinterleave_typed_into_at(source, &mut slices, 0).expect("split");
            assert!(planes.iter().zip(&expect).all(|(a, b)| a == b));
            assert!(input[..start].iter().all(|code| *code == poison));
            let mut joined = vec![poison; size + SUFFIX];
            join_codes(&planes, channels.get(), &mut joined);
            assert_eq!(&joined[..size], &input[start..]);
            assert!(joined[size..].iter().all(|code| *code == poison));
            throughput(&mut group, size);
            let id = case_id(channels.get(), off, "split", size, lane_width(wide));
            let owned = input;
            let mut work = planes.clone();
            group.bench_function(id, move |b| {
                b.iter(|| {
                    let source = kithara_signal::Interleaved::<T>::new(
                        kithara_sample::SampleSlice::try_from_samples(&owned[start..])
                            .expect("samples"),
                        spec,
                        FrameCount::new(frames),
                    )
                    .expect("stereo shape");
                    let [left, right] = work.as_mut_slice() else {
                        unreachable!("stereo")
                    };
                    kithara_dsp::deinterleave_typed_into_at(
                        std::hint::black_box(source),
                        &mut [left.as_mut_slice(), right.as_mut_slice()],
                        0,
                    )
                    .expect("split");
                });
            });
        }
    }
    group.finish();
}

fn gain_pair<T, F>(
    c: &mut Criterion,
    name: &str,
    input: Vec<kithara_sample::Sample<T>>,
    gain: T::Gain,
    scalar: F,
) where
    T: kithara_dsp::pcm::Kernel,
    kithara_sample::Sample<T>: PartialEq,
    F: Fn(&mut [kithara_sample::Sample<T>]) + Copy,
{
    use kithara_dsp::pcm::{PcmError, Route, Store, routes};
    let mut group = c.benchmark_group(name);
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

fn bench_typed_gain(c: &mut Criterion) {
    for size in TYPED_SIZES {
        gain_pair(
            c,
            &format!("typed_gain_i16_{size}"),
            typed_codes::<i16>(&even_i16(size)),
            kithara_dsp::pcm::BinaryGain::try_new(1, 1).expect("half"),
            |samples| {
                for slot in samples {
                    *slot = kithara_sample::Sample::new(slot.get() / 2).expect("even half");
                }
            },
        );
        gain_pair(
            c,
            &format!("typed_gain_f32_{size}"),
            typed_codes::<f32>(&dyadic_f32(size)),
            GAIN32,
            |samples| {
                for slot in samples {
                    *slot = slot.checked_scale(GAIN32).expect("finite gain");
                }
            },
        );
        let codes: Vec<_> = dyadic_f32(size).into_iter().map(f64::from).collect();
        gain_pair(
            c,
            &format!("typed_gain_f64_{size}"),
            typed_codes::<f64>(&codes),
            GAIN64,
            |samples| {
                for slot in samples {
                    *slot = slot.checked_scale(GAIN64).expect("finite gain");
                }
            },
        );
    }
}

fn typed_pcm_comparisons(c: &mut Criterion) {
    bench_layout::<f32, _>(c, "typed_layout_f32", POISON32, dyadic_f32, false);
    bench_layout::<i16, _>(c, "typed_layout_i16", POISON16, even_i16, false);
    bench_layout::<f64, _>(
        c,
        "typed_layout_f64",
        7.0,
        |n| dyadic_f32(n).into_iter().map(f64::from).collect(),
        true,
    );
    bench_typed_gain(c);
}
