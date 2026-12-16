use kithara_test_utils::kithara;

use super::*;

fn params() -> StreamParams {
    StreamParams {
        channels: 2,
        sample_rate: 48_000,
        timescale: 90_000,
        bit_rate: 128_000,
    }
}

fn original(sample: f32) -> i16 {
    num_traits::cast(
        (sample * 32768.0)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)),
    )
    .unwrap_or(0)
}

fn samples() -> Vec<f32> {
    let cases = [
        0.0,
        -0.0,
        0.5 / 32768.0,
        -0.5 / 32768.0,
        1.0,
        -1.0,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        f32::from_bits(1),
    ];
    cases.into_iter().cycle().take(4_198).collect()
}

#[kithara::test(native)]
fn pending_pcm_matches_original_across_short_pushes() {
    let mut stream = FdkStream::new(&params()).unwrap();
    stream.pending.fill(123);
    let input = samples();
    let mut admitted = 0;
    for count in [0, 1, 3, 7, 16, 31, 65, 127] {
        let end = admitted + count;
        assert!(stream.push(&input[admitted..end]).unwrap().is_empty());
        admitted = end;
        assert_eq!(stream.pending_len, admitted);
        let expected: Vec<_> = input[..admitted].iter().copied().map(original).collect();
        assert_eq!(&stream.pending[..admitted], expected);
        assert!(
            stream.pending[admitted..]
                .iter()
                .all(|sample| *sample == 123)
        );
    }
}

fn encode_chunks(input: &[f32], chunk_samples: usize) -> Vec<EncodedAccessUnit> {
    let mut stream = FdkStream::new(&params()).unwrap();
    assert!(stream.encoder_delay_frames().is_some());
    let mut units = Vec::new();
    for chunk in input.chunks(chunk_samples) {
        units.extend(stream.push(chunk).unwrap());
    }
    units.extend(Box::new(stream).finish().unwrap());
    units
}

#[kithara::test(native)]
fn exact_pcm_stream_is_independent_of_sample_chunk_boundaries() {
    let input = samples();
    let whole = encode_chunks(&input, input.len());
    assert!(!whole.is_empty());
    for count in [1, 3, 31, 333, 2048] {
        assert_eq!(encode_chunks(&input, count), whole, "chunk size {count}");
    }
    let quantized: Vec<_> = input
        .iter()
        .copied()
        .map(original)
        .map(|sample| f32::from(sample) / 32768.0)
        .collect();
    assert_eq!(encode_chunks(&quantized, input.len()), whole);
}
