const TYPED_SIZES: [usize; 3] = [128, 512, 513];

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

fn bench_layout<T, F>(c: &mut Criterion, name: &str, poison: T, fill: F, wide: bool)
where
    T: Copy + PartialEq + Send + 'static,
    F: Fn(usize) -> Vec<T>,
{
    let mut group = c.benchmark_group(name);
    let channels = consts::TWO;
    for frames in TYPED_SIZES {
        let size = frames * channels.get();
        for off in [0_usize, 1] {
            let (input, start) = prefixed(&fill(size), off, poison);
            let mut expect = vec![vec![poison; frames]; channels.get()];
            split_codes(&input[start..], channels.get(), &mut expect);
            let mut planes = vec![vec![poison; frames]; channels.get()];
            kithara_dsp::deinterleave_variable(
                &input[start..],
                channels,
                &mut planes,
                0..frames,
            );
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
                    kithara_dsp::deinterleave_variable(
                        std::hint::black_box(&owned),
                        channels,
                        std::hint::black_box(&mut work),
                        0..frames,
                    );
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
            let mut i16_work = i16_in.clone();
            let gain = kithara_dsp::pcm::BinaryGain::new(1, 1).expect("half");
            let checked = kithara_dsp::pcm::Store::Checked;
            kithara_dsp::pcm::scale_in_place(&mut i16_work, gain, checked).expect("i16 gain");
            assert_eq!(i16_work, i16_expect);
            let cap = i16_work.capacity();
            let f32_in = dyadic_f32(size);
            let mut f32_expect = f32_in.clone();
            scale_scalar(&mut f32_expect, GAIN32);
            let mut f32_float = f32_in.clone();
            apply_gain32(Form::Entry, &mut f32_float);
            let mut f32_typed = f32_in.clone();
            kithara_dsp::pcm::scale_in_place(&mut f32_typed, GAIN32, checked).expect("f32 gain");
            assert!(f32_float.iter().zip(&f32_expect).all(|(a, b)| a.to_bits() == b.to_bits()));
            assert!(f32_typed.iter().zip(&f32_expect).all(|(a, b)| a.to_bits() == b.to_bits()));
            let f64_in: Vec<f64> = f32_in.iter().copied().map(f64::from).collect();
            let mut f64_expect = f64_in.clone();
            scale_scalar(&mut f64_expect, GAIN64);
            let mut f64_work = f64_in.clone();
            kithara_dsp::pcm::scale_in_place(&mut f64_work, GAIN64, checked).expect("f64 gain");
            assert!(f64_work.iter().zip(&f64_expect).all(|(a, b)| a.to_bits() == b.to_bits()));
            assert_eq!(i16_work.capacity(), cap);
            throughput(&mut group, size);
            for (name, input) in [("i16_scalar", i16_in.clone()), ("i16_entry", i16_in)] {
                let entry = name == "i16_entry";
                group.bench_function(case_id(channels, 0, name, size, 1), move |b| {
                    b.iter_batched_ref(
                        || input.clone(),
                        |buf| {
                            if entry {
                                let gain = kithara_dsp::pcm::BinaryGain::new(1, 1).expect("half");
                                let checked = kithara_dsp::pcm::Store::Checked;
                                kithara_dsp::pcm::scale_in_place(buf, gain, checked)
                                    .expect("i16 gain");
                            } else {
                                scale_i16_half(buf);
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
                        || input.clone(),
                        |buf| {
                            if typed {
                                let checked = kithara_dsp::pcm::Store::Checked;
                                kithara_dsp::pcm::scale_in_place(buf, GAIN32, checked)
                                    .expect("f32 gain");
                            } else {
                                apply_gain32(Form::Entry, buf);
                            }
                        },
                        BatchSize::SmallInput,
                    );
                });
            }
            let owned = f64_in.clone();
            group.bench_function(case_id(channels, 0, "f64_entry", size, 1), move |b| {
                b.iter_batched_ref(
                    || owned.clone(),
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
    bench_layout(c, "typed_layout_f32", POISON32, dyadic_f32, false);
    bench_layout(c, "typed_layout_i16", POISON16, even_i16, false);
    bench_layout(
        c,
        "typed_layout_f64",
        7.0,
        |n| dyadic_f32(n).into_iter().map(f64::from).collect(),
        true,
    );
    bench_typed_gain(c);
}
