use std::ops::{Add, Div, Mul, Neg};

use fearless_simd::{Level, dispatch};
use kithara_sample::TpdfDither;
use kithara_test_utils::kithara;

use crate::backend::{conversion, route::table};

fn decode_original(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| f32::from(i16::from_le_bytes(*pair)).div(32768.0))
        .collect()
}

fn encode_original(sample: f32) -> i16 {
    let scaled = sample
        .mul(32768.0)
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX));
    num_traits::cast(scaled).unwrap_or(0)
}

fn portable_decode(bytes: &[u8], output: &mut [f32]) -> usize {
    dispatch!(Level::fallback(), simd => conversion::decode_kernel(simd, bytes, output))
}

fn portable_encode(input: &[f32], output: &mut [i16]) -> usize {
    dispatch!(Level::fallback(), simd => conversion::encode_kernel(simd, input, output))
}

#[kithara::test]
fn decode_exhausts_signed_pcm16_at_every_byte_offset() {
    let bytes: Vec<_> = (i16::MIN..=i16::MAX).flat_map(i16::to_le_bytes).collect();
    let expected = decode_original(&bytes);
    for offset in 0..64 {
        let mut storage = vec![0x5a; offset];
        storage.extend_from_slice(&bytes);
        storage.push(0x7f);
        for (name, decode) in table::pcm16le_to_f32::routes()
            .chain([("fallback", portable_decode as table::pcm16le_to_f32::Kernel)])
        {
            let mut output = vec![7.0; expected.len().saturating_add(3)];
            assert_eq!(
                decode(
                    storage.get(offset..).expect("fixture contains byte offset"),
                    &mut output,
                ),
                expected.len(),
                "{name}"
            );
            for (actual, expected) in output.iter().zip(&expected) {
                assert_eq!(
                    actual.to_bits(),
                    expected.to_bits(),
                    "{name}, offset {offset}"
                );
            }
            assert_eq!(
                output
                    .get(expected.len()..)
                    .expect("output contains suffix"),
                &[7.0; 3]
            );
        }
    }
}

#[kithara::test]
fn decode_every_code_with_a_truncated_destination_and_an_odd_wire_tail() {
    let codes: Vec<_> = (i16::MIN..=i16::MAX).collect();
    for (name, decode) in table::pcm16le_to_f32::routes()
        .chain([("fallback", portable_decode as table::pcm16le_to_f32::Kernel)])
    {
        for block in codes.chunks(17) {
            let mut wire = [0x5a; 38];
            let (_, bytes) = wire.split_first_mut().expect("alignment prefix");
            for (pair, code) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(block) {
                pair.copy_from_slice(&code.to_le_bytes());
            }
            let mut guarded = [7.0_f32; 19];
            let (prefix, rest) = guarded.split_first_mut().expect("guard");
            let (output, suffix) = rest.split_at_mut(block.len());
            assert_eq!(decode(bytes, output), block.len(), "{name}");
            for (sample, &code) in output.iter().zip(block) {
                let expected = f32::from(code).div(32_768.0);
                assert_eq!(sample.to_bits(), expected.to_bits(), "{name} {code}");
            }
            assert_eq!(prefix.to_bits(), 7.0_f32.to_bits());
            assert!(suffix.iter().all(|v| v.to_bits() == 7.0_f32.to_bits()));
        }
    }
}

#[kithara::test]
fn decode_short_shapes_keep_suffix_and_ignore_incomplete_pair() {
    let bytes: Vec<_> = (0_i16..65)
        .flat_map(|value| value.saturating_sub(32).to_le_bytes())
        .collect();
    for bytes_len in 0..=bytes.len() {
        let input = bytes
            .get(..bytes_len)
            .expect("fixture contains byte prefix");
        let expected = decode_original(input);
        for output_len in [0, 1, 3, 4, 7, 8, 15, 16, 17, 31, 32, 33, 64, 67] {
            for (name, decode) in table::pcm16le_to_f32::routes()
                .chain([("fallback", portable_decode as table::pcm16le_to_f32::Kernel)])
            {
                let mut output = vec![7.0; output_len];
                let count = expected.len().min(output_len);
                assert_eq!(decode(input, &mut output), count, "{name}");
                for (actual, expected) in output.iter().zip(&expected) {
                    assert_eq!(actual.to_bits(), expected.to_bits(), "{name}");
                }
                assert!(
                    output
                        .iter()
                        .skip(count)
                        .all(|sample| sample.to_bits() == 7.0_f32.to_bits())
                );
            }
        }
    }
}

fn encoding_cases() -> Vec<f32> {
    let mut values = vec![
        0.0,
        -0.0,
        f32::from_bits(1),
        f32::from_bits(1).neg(),
        f32::MIN_POSITIVE,
        f32::MIN_POSITIVE.neg(),
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        f32::from_bits(0xffc12345),
        f32::MAX,
        f32::MIN,
        1.0,
        -1.0,
    ];
    for edge in [-1.0_f32, 32767.0_f32.div(32768.0), 1.0] {
        values.extend([edge.next_down(), edge, edge.next_up()]);
    }
    for integer in i16::MIN..=i16::MAX {
        let exact = f32::from(integer).div(32768.0);
        let tie = f32::from(integer).add(0.5).div(32768.0);
        values.extend([exact, tie.next_down(), tie, tie.next_up()]);
    }
    values
}

#[kithara::test]
fn encode_matches_original_rounding_and_saturation_on_all_routes() {
    let input = encoding_cases();
    let expected: Vec<_> = input.iter().copied().map(encode_original).collect();
    for (name, encode) in table::f32_to_pcm16::routes()
        .chain([("fallback", portable_encode as table::f32_to_pcm16::Kernel)])
    {
        let mut output = vec![123; input.len().saturating_add(5)];
        assert_eq!(encode(&input, &mut output), input.len(), "{name}");
        assert_eq!(
            output
                .get(..input.len())
                .expect("output contains input prefix"),
            expected,
            "{name}"
        );
        assert_eq!(
            output.get(input.len()..).expect("output contains suffix"),
            &[123; 5]
        );
    }
    let mut ties = [0; 2];
    crate::f32_to_pcm16(&[0.5_f32.div(32768.0), (-0.5_f32).div(32768.0)], &mut ties);
    assert_eq!(ties, [1, -1]);
}

#[kithara::test]
fn encode_half_steps_and_rails_at_each_block_remainder() {
    let half = 0.5_f32.div(32_768.0);
    let upper = 32_766.5_f32.div(32_768.0);
    let lower = (-32_767.5_f32).div(32_768.0);
    let cases = [
        (half.next_down(), 0),
        (half, 1),
        (half.next_up(), 1),
        (half.next_down().neg(), 0),
        (half.neg(), -1),
        (half.next_up().neg(), -1),
        (upper.next_down(), 32_766),
        (upper, i16::MAX),
        (lower.next_up(), -32_767),
        (lower, i16::MIN),
        (1.0, i16::MAX),
        (-1.0, i16::MIN),
        (f32::MAX, i16::MAX),
        (f32::MIN, i16::MIN),
        (f32::NAN, 0),
        (f32::INFINITY, i16::MAX),
        (f32::NEG_INFINITY, i16::MIN),
    ];
    for (name, encode) in table::f32_to_pcm16::routes()
        .chain([("fallback", portable_encode as table::f32_to_pcm16::Kernel)])
    {
        for (input, expected) in cases {
            let samples = [input; 65];
            for len in 1..=samples.len() {
                let mut guarded = [123; 67];
                let (prefix, rest) = guarded.split_first_mut().expect("guard");
                let (output, suffix) = rest.split_at_mut(len);
                assert_eq!(encode(&samples, output), len, "{name}");
                assert!(
                    output.iter().all(|&code| code == expected),
                    "{name} {input} {len}"
                );
                assert_eq!(*prefix, 123);
                assert!(suffix.iter().all(|&code| code == 123));
            }
        }
    }
}

#[kithara::test]
fn encode_short_shapes_keep_suffix() {
    let values = encoding_cases();
    for input_len in 0..=65 {
        let input = values
            .get(..input_len)
            .expect("fixture contains input prefix");
        for output_len in [0, 1, 3, 4, 7, 8, 15, 16, 17, 31, 32, 33, 64, 67] {
            for (name, encode) in table::f32_to_pcm16::routes()
                .chain([("fallback", portable_encode as table::f32_to_pcm16::Kernel)])
            {
                let mut output = vec![123; output_len];
                let count = input_len.min(output_len);
                assert_eq!(encode(input, &mut output), count, "{name}");
                for (actual, sample) in output.iter().zip(input) {
                    assert_eq!(*actual, encode_original(*sample), "{name}");
                }
                assert!(output.iter().skip(count).all(|sample| *sample == 123));
            }
        }
    }
}

#[kithara::test]
fn dither_partitions_short_outputs_and_exceptional_draws() {
    let input: Vec<_> = [
        0.25 / 32768.0,
        0.0,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        -0.5,
    ]
    .into_iter()
    .cycle()
    .take(513)
    .collect();
    let mut reference = TpdfDither::new(0);
    let expected: Vec<_> = input.iter().map(|&x| reference.quantize(x)).collect();
    for split in 0..=input.len() {
        let mut state = TpdfDither::new(0);
        let output_len = input.len().checked_add(3).expect("fixture length fits");
        let mut output = vec![123; output_len];
        assert_eq!(crate::f32_to_pcm16_dithered(&input, &mut [], &mut state), 0);
        assert_eq!(state.state(), 0);
        assert_eq!(
            crate::f32_to_pcm16_dithered(&[], &mut output, &mut state),
            0
        );
        assert_eq!(
            crate::f32_to_pcm16_dithered(
                &input,
                output.get_mut(..split).expect("output contains split"),
                &mut state,
            ),
            split
        );
        let draws = u64::try_from(split)
            .expect("fixture length fits")
            .wrapping_mul(2);
        assert_eq!(state.state(), 0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(draws));
        assert!(output.iter().skip(split).all(|&code| code == 123));
        let remaining = input.get(split..).expect("split is within input");
        assert_eq!(
            crate::f32_to_pcm16_dithered(
                remaining,
                output.get_mut(split..).expect("output contains split"),
                &mut state,
            ),
            remaining.len()
        );
        assert_eq!(
            output.get(..input.len()).expect("output contains input"),
            expected
        );
        assert_eq!(
            output.get(input.len()..).expect("output contains suffix"),
            &[123; 3]
        );
        assert_eq!(state, reference);
        assert_eq!(state.quantize(0.25), reference.clone().quantize(0.25));
    }
}
