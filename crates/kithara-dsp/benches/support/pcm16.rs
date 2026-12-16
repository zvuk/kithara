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
