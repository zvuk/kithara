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

fn scale_i16_half(samples: &mut [i16]) {
    for sample in samples {
        *sample = i16::try_from(i32::from(*sample) / 2).expect("even dyadic half");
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
            ).expect("stereo shape");
            let mut slices: Vec<_> = planes.iter_mut().map(Vec::as_mut_slice).collect();
            kithara_dsp::deinterleave_typed_into_at(source, &mut slices, 0).expect("split");
            assert!(planes.iter().zip(&expect).all(|(a, b)| a == b));
            assert!(input[..start].iter().all(|code| *code == poison));
            let mut joined = vec![poison; size + SUFFIX];
            join_codes(&planes, channels.get(), &mut joined);
            assert_eq!(&joined[..size], &input[start..]);
            assert!(joined[size..].iter().all(|code| *code == poison));
            let caps: Vec<_> = planes.iter().map(Vec::capacity).collect();
            throughput(&mut group, size);
            let id = case_id(channels.get(), off, "split", size, lane_width(wide));
            let owned = input[start..].to_vec();
            let mut work = planes.clone();
            group.bench_function(id, move |b| {
                b.iter(|| {
                    let source = kithara_signal::Interleaved::<T>::new(
                        kithara_sample::SampleSlice::try_from_samples(&owned).expect("samples"),
                        spec,
                        FrameCount::new(frames),
                    ).expect("stereo shape");
                    let [left, right] = work.as_mut_slice() else { unreachable!("stereo") };
                    kithara_dsp::deinterleave_typed_into_at(
                        std::hint::black_box(source),
                        &mut [left.as_mut_slice(), right.as_mut_slice()],
                        0,
                    ).expect("split");
                });
            });
            assert!(planes.iter().zip(&caps).all(|(p, cap)| p.capacity() == *cap));
        }
    }
    group.finish();
}

fn bench_typed_gain(c: &mut Criterion) {
    let mut group = c.benchmark_group("typed_gain");
    for frames in TYPED_SIZES {
        for channels in [1_usize, 2] {
            let size = frames * channels;
            let i16_in = even_i16(size);
            let mut i16_expect = i16_in.clone();
            scale_i16_half(&mut i16_expect);
            let mut i16_work = typed_codes::<i16>(&i16_in);
            let gain = kithara_dsp::pcm::BinaryGain::new(1, 1).expect("half");
            let checked = kithara_dsp::pcm::Store::Checked;
            kithara_dsp::pcm::scale_in_place(&mut i16_work, gain, checked).expect("i16 gain");
            assert!(i16_work.iter().map(|sample| sample.get()).eq(i16_expect));
            let cap = i16_work.capacity();
            let f32_in = dyadic_f32(size);
            let mut f32_expect = f32_in.clone();
            scale_scalar(&mut f32_expect, GAIN32);
            let mut f32_float = f32_in.clone();
            apply_gain32(Form::Entry, &mut f32_float);
            let mut f32_typed = typed_codes::<f32>(&f32_in);
            kithara_dsp::pcm::scale_in_place(&mut f32_typed, GAIN32, checked).expect("f32 gain");
            assert!(f32_float.iter().zip(&f32_expect).all(|(a, b)| a.to_bits() == b.to_bits()));
            assert!(f32_typed.iter().zip(&f32_expect).all(|(a, b)| a.get().to_bits() == b.to_bits()));
            let f64_in: Vec<f64> = f32_in.iter().copied().map(f64::from).collect();
            let mut f64_expect = f64_in.clone();
            scale_scalar(&mut f64_expect, GAIN64);
            let mut f64_work = typed_codes::<f64>(&f64_in);
            kithara_dsp::pcm::scale_in_place(&mut f64_work, GAIN64, checked).expect("f64 gain");
            assert!(f64_work.iter().zip(&f64_expect).all(|(a, b)| a.get().to_bits() == b.to_bits()));
            assert_eq!(i16_work.capacity(), cap);
            throughput(&mut group, size);
            for (name, input) in [("i16_scalar", i16_in.clone()), ("i16_entry", i16_in)] {
                let entry = name == "i16_entry";
                group.bench_function(case_id(channels, 0, name, size, 1), move |b| {
                    b.iter_batched_ref(
                        || (input.clone(), typed_codes::<i16>(&input)),
                        |(raw, typed)| {
                            if entry {
                                let gain = kithara_dsp::pcm::BinaryGain::new(1, 1).expect("half");
                                let checked = kithara_dsp::pcm::Store::Checked;
                                kithara_dsp::pcm::scale_in_place(typed, gain, checked)
                                    .expect("i16 gain");
                            } else {
                                scale_i16_half(raw);
                            }
                        },
                        BatchSize::SmallInput,
                    );
                });
            }
            for (name, typed) in [("f32_float_entry", false), ("f32_typed_entry", true)] {
                let input = f32_in.clone();
                group.bench_function(case_id(channels, 0, name, size, 1), move |b| {
                    b.iter_batched_ref(
                        || (input.clone(), typed_codes::<f32>(&input)),
                        |(raw, samples)| {
                            if typed {
                                let checked = kithara_dsp::pcm::Store::Checked;
                                kithara_dsp::pcm::scale_in_place(samples, GAIN32, checked)
                                    .expect("f32 gain");
                            } else {
                                apply_gain32(Form::Entry, raw);
                            }
                        },
                        BatchSize::SmallInput,
                    );
                });
            }
            let owned = f64_in.clone();
            group.bench_function(case_id(channels, 0, "f64_entry", size, 1), move |b| {
                b.iter_batched_ref(
                    || typed_codes::<f64>(&owned),
                    |buf| {
                        let checked = kithara_dsp::pcm::Store::Checked;
                        kithara_dsp::pcm::scale_in_place(buf, GAIN64, checked).expect("f64 gain");
                    },
                    BatchSize::SmallInput,
                );
            });
        }
    }
    group.finish();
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
