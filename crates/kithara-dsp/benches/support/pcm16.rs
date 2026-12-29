#[derive(Clone, Copy)]
enum Pcm16Implementation {
    Native,
    Scalar,
    Route(&'static str),
}

struct Pcm16Prepared {
    bytes: Vec<u8>,
    floats: Vec<f32>,
    decoded: Vec<f32>,
    encoded: Vec<i16>,
    decode: kithara_dsp::routes::pcm16le_to_f32::Kernel,
    encode: kithara_dsp::routes::f32_to_pcm16::Kernel,
}

fn original_pcm16_decode(bytes: &[u8], output: &mut [f32]) -> usize {
    for (slot, pair) in output.iter_mut().zip(bytes.as_chunks::<2>().0) {
        *slot = f32::from(i16::from_le_bytes(*pair)) / 32768.0;
    }
    (bytes.len() / 2).min(output.len())
}

fn original_pcm16_encode(input: &[f32], output: &mut [i16]) -> usize {
    for (slot, sample) in output.iter_mut().zip(input) {
        *slot = num_traits::cast(
            (sample * 32768.0)
                .round()
                .clamp(f32::from(i16::MIN), f32::from(i16::MAX)),
        )
        .unwrap_or(0);
    }
    input.len().min(output.len())
}

fn prepare_pcm16(size: usize, implementation: Pcm16Implementation) -> Pcm16Prepared {
    let bytes: Vec<_> = (i16::MIN..=i16::MAX)
        .cycle()
        .take(size)
        .flat_map(i16::to_le_bytes)
        .collect();
    let floats: Vec<_> = (0..size)
        .map(|index| {
            let step = i16::try_from(index % 97).expect("bounded fixture");
            (f32::from(step) - 48.5) / 32.0
        })
        .collect();
    let (decode, encode): (
        kithara_dsp::routes::pcm16le_to_f32::Kernel,
        kithara_dsp::routes::f32_to_pcm16::Kernel,
    ) = match implementation {
        Pcm16Implementation::Native => (kithara_dsp::pcm16le_to_f32, kithara_dsp::f32_to_pcm16),
        Pcm16Implementation::Scalar => (original_pcm16_decode, original_pcm16_encode),
        Pcm16Implementation::Route(name) => (
            kithara_dsp::routes::pcm16le_to_f32::routes()
                .find(|(route, _)| *route == name)
                .expect("PCM16 decode route row")
                .1,
            kithara_dsp::routes::f32_to_pcm16::routes()
                .find(|(route, _)| *route == name)
                .expect("PCM16 encode route row")
                .1,
        ),
    };
    let mut decoded = vec![0.0; size];
    let mut encoded = vec![0; size];
    let mut expected_float = vec![0.0; size];
    let mut expected_int = vec![0; size];
    assert_eq!(decode(&bytes, &mut decoded), size);
    assert_eq!(encode(&floats, &mut encoded), size);
    original_pcm16_decode(&bytes, &mut expected_float);
    original_pcm16_encode(&floats, &mut expected_int);
    assert!(
        decoded
            .iter()
            .zip(&expected_float)
            .all(|(a, b)| a.to_bits() == b.to_bits())
    );
    assert_eq!(encoded, expected_int);
    Pcm16Prepared {
        bytes,
        floats,
        decoded,
        encoded,
        decode,
        encode,
    }
}

fn pcm16_conversion(c: &mut Criterion) {
    let mut group = c.benchmark_group("pcm16_conversion");
    group.sample_size(20);
    for size in [128, 512, 513, 4096] {
        group.throughput(Throughput::Elements(
            u64::try_from(size).expect("bounded size"),
        ));
        for (name, implementation) in [
            ("native", Pcm16Implementation::Native),
            ("scalar", Pcm16Implementation::Scalar),
            ("route_simd", Pcm16Implementation::Route("simd")),
            ("route_scalar", Pcm16Implementation::Route("scalar")),
            ("route_entry", Pcm16Implementation::Route("entry")),
        ] {
            let mut prepared = prepare_pcm16(size, implementation);
            group.bench_function(
                BenchmarkId::new("case", canonical_id(format!("decode/{name}_{size}"))),
                |b| {
                    b.iter(|| {
                        std::hint::black_box((prepared.decode)(
                            std::hint::black_box(&prepared.bytes),
                            std::hint::black_box(&mut prepared.decoded),
                        ))
                    })
                },
            );
            group.bench_function(
                BenchmarkId::new("case", canonical_id(format!("encode/{name}_{size}"))),
                |b| {
                    b.iter(|| {
                        std::hint::black_box((prepared.encode)(
                            std::hint::black_box(&prepared.floats),
                            std::hint::black_box(&mut prepared.encoded),
                        ))
                    })
                },
            );
        }
    }
    group.finish();
}

#[metabench::benchmark(KERNEL_PCM16_DECODE, "pcm16_conversion", "case", gungraun_setup = prepare_pcm16)]
#[bench::case_decode_native_128(args = (128_usize, Pcm16Implementation::Native))]
#[bench::case_decode_scalar_128(args = (128_usize, Pcm16Implementation::Scalar))]
#[bench::case_decode_native_512(args = (512_usize, Pcm16Implementation::Native))]
#[bench::case_decode_scalar_512(args = (512_usize, Pcm16Implementation::Scalar))]
#[bench::case_decode_native_513(args = (513_usize, Pcm16Implementation::Native))]
#[bench::case_decode_scalar_513(args = (513_usize, Pcm16Implementation::Scalar))]
#[bench::case_decode_native_4096(args = (4096_usize, Pcm16Implementation::Native))]
#[bench::case_decode_scalar_4096(args = (4096_usize, Pcm16Implementation::Scalar))]
#[bench::case_decode_route_simd_128(args = (128_usize, Pcm16Implementation::Route("simd")))]
#[bench::case_decode_route_scalar_128(args = (128_usize, Pcm16Implementation::Route("scalar")))]
#[bench::case_decode_route_entry_128(args = (128_usize, Pcm16Implementation::Route("entry")))]
#[bench::case_decode_route_simd_512(args = (512_usize, Pcm16Implementation::Route("simd")))]
#[bench::case_decode_route_scalar_512(args = (512_usize, Pcm16Implementation::Route("scalar")))]
#[bench::case_decode_route_entry_512(args = (512_usize, Pcm16Implementation::Route("entry")))]
#[bench::case_decode_route_simd_513(args = (513_usize, Pcm16Implementation::Route("simd")))]
#[bench::case_decode_route_scalar_513(args = (513_usize, Pcm16Implementation::Route("scalar")))]
#[bench::case_decode_route_entry_513(args = (513_usize, Pcm16Implementation::Route("entry")))]
#[bench::case_decode_route_simd_4096(args = (4096_usize, Pcm16Implementation::Route("simd")))]
#[bench::case_decode_route_scalar_4096(args = (4096_usize, Pcm16Implementation::Route("scalar")))]
#[bench::case_decode_route_entry_4096(args = (4096_usize, Pcm16Implementation::Route("entry")))]
fn native_pcm16_decode(mut prepared: Pcm16Prepared) -> Pcm16Prepared {
    std::hint::black_box((prepared.decode)(
        std::hint::black_box(&prepared.bytes),
        std::hint::black_box(&mut prepared.decoded),
    ));
    prepared
}

#[metabench::benchmark(KERNEL_PCM16_ENCODE, "pcm16_conversion", "case", gungraun_setup = prepare_pcm16)]
#[bench::case_encode_native_128(args = (128_usize, Pcm16Implementation::Native))]
#[bench::case_encode_scalar_128(args = (128_usize, Pcm16Implementation::Scalar))]
#[bench::case_encode_native_512(args = (512_usize, Pcm16Implementation::Native))]
#[bench::case_encode_scalar_512(args = (512_usize, Pcm16Implementation::Scalar))]
#[bench::case_encode_native_513(args = (513_usize, Pcm16Implementation::Native))]
#[bench::case_encode_scalar_513(args = (513_usize, Pcm16Implementation::Scalar))]
#[bench::case_encode_native_4096(args = (4096_usize, Pcm16Implementation::Native))]
#[bench::case_encode_scalar_4096(args = (4096_usize, Pcm16Implementation::Scalar))]
#[bench::case_encode_route_simd_128(args = (128_usize, Pcm16Implementation::Route("simd")))]
#[bench::case_encode_route_scalar_128(args = (128_usize, Pcm16Implementation::Route("scalar")))]
#[bench::case_encode_route_entry_128(args = (128_usize, Pcm16Implementation::Route("entry")))]
#[bench::case_encode_route_simd_512(args = (512_usize, Pcm16Implementation::Route("simd")))]
#[bench::case_encode_route_scalar_512(args = (512_usize, Pcm16Implementation::Route("scalar")))]
#[bench::case_encode_route_entry_512(args = (512_usize, Pcm16Implementation::Route("entry")))]
#[bench::case_encode_route_simd_513(args = (513_usize, Pcm16Implementation::Route("simd")))]
#[bench::case_encode_route_scalar_513(args = (513_usize, Pcm16Implementation::Route("scalar")))]
#[bench::case_encode_route_entry_513(args = (513_usize, Pcm16Implementation::Route("entry")))]
#[bench::case_encode_route_simd_4096(args = (4096_usize, Pcm16Implementation::Route("simd")))]
#[bench::case_encode_route_scalar_4096(args = (4096_usize, Pcm16Implementation::Route("scalar")))]
#[bench::case_encode_route_entry_4096(args = (4096_usize, Pcm16Implementation::Route("entry")))]
fn native_pcm16_encode(mut prepared: Pcm16Prepared) -> Pcm16Prepared {
    std::hint::black_box((prepared.encode)(
        std::hint::black_box(&prepared.floats),
        std::hint::black_box(&mut prepared.encoded),
    ));
    prepared
}

#[derive(Clone)]
struct Pcm16Quantization {
    input: Vec<f32>,
    output: Vec<i16>,
    state: Option<TpdfDither>,
}

impl Pcm16Quantization {
    fn run(&mut self) -> usize {
        let input = std::hint::black_box(self.input.as_slice());
        let output = std::hint::black_box(self.output.as_mut_slice());
        match &mut self.state {
            Some(state) => kithara_dsp::f32_to_pcm16_dithered(input, output, state),
            None => kithara_dsp::f32_to_pcm16(input, output),
        }
    }
}

fn prepare_pcm16_quantization(size: usize, dither: bool) -> Pcm16Quantization {
    let half = 0.5_f32 / 32_768.0;
    let input = [
        -1.0,
        -half.next_up(),
        -half,
        -half.next_down(),
        0.0,
        half.next_down(),
        half,
        half.next_up(),
        0.125,
        32_766.5 / 32_768.0,
        1.0,
    ]
    .into_iter()
    .cycle()
    .take(size)
    .collect();
    let prepared = Pcm16Quantization {
        input,
        output: vec![POISON16; size + SUFFIX],
        state: dither.then(|| TpdfDither::new(0)),
    };
    let mut probe = prepared.clone();
    let mut expected = prepared.output.clone();
    let mut oracle = prepared.state.clone();
    let count = match &mut oracle {
        Some(state) => encode_dither(&prepared.input, &mut expected, state),
        None => original_pcm16_encode(&prepared.input, &mut expected),
    };
    assert_eq!(count, size);
    assert_eq!(probe.run(), size);
    assert_eq!(probe.output, expected);
    assert_eq!(probe.state, oracle);
    prepared
}

fn pcm16_quantization(c: &mut Criterion) {
    let mut group = c.benchmark_group("pcm16_quantization");
    for size in [128, 512, 513, 4_096] {
        throughput(&mut group, size);
        for (name, dither) in [("off", false), ("tpdf", true)] {
            let prepared = prepare_pcm16_quantization(size, dither);
            let id = BenchmarkId::new("case", canonical_id(format!("{name}_{size}")));
            group.bench_function(id, |b| {
                b.iter_batched_ref(
                    || prepared.clone(),
                    |work| {
                        let count = work.run();
                        std::hint::black_box((count, &work.output, &work.state));
                    },
                    BatchSize::SmallInput,
                );
            });
        }
    }
    group.finish();
}

#[metabench::benchmark(KERNEL_PCM16_QUANTIZATION, "pcm16_quantization", "case", gungraun_setup = prepare_pcm16_quantization)]
#[bench::case_off_128(args = (128_usize, false))]
#[bench::case_tpdf_128(args = (128_usize, true))]
#[bench::case_off_512(args = (512_usize, false))]
#[bench::case_tpdf_512(args = (512_usize, true))]
#[bench::case_off_513(args = (513_usize, false))]
#[bench::case_tpdf_513(args = (513_usize, true))]
#[bench::case_off_4096(args = (4096_usize, false))]
#[bench::case_tpdf_4096(args = (4096_usize, true))]
fn native_pcm16_quantization(mut prepared: Pcm16Quantization) -> Pcm16Quantization {
    std::hint::black_box(prepared.run());
    prepared
}
