#![forbid(unsafe_code)]
use kithara_sample::{RoundNearest, Sample, TpdfDither, pcm16_to_f32, quantize_pcm16};
use kithara_test_utils::kithara;

#[kithara::test]
fn raw_pcm16_laws_match_typed_without_dither() {
    for code in i16::MIN..=i16::MAX {
        let typed = Sample::<f32>::from(Sample::<i16>::new(code).expect("PCM16 dither contract"));
        assert_eq!(typed.get().to_bits(), pcm16_to_f32(code).to_bits());
        for input in [typed.get(), (f32::from(code) + 0.5) / 32768.0] {
            for input in [input.next_down(), input, input.next_up()] {
                let expected: Sample<i16> = Sample::<f32>::new(input)
                    .expect("PCM16 dither contract")
                    .try_convert(RoundNearest)
                    .expect("PCM16 dither contract");
                assert_eq!(quantize_pcm16(input), expected.get());
            }
        }
    }
    assert_eq!(quantize_pcm16(f32::NAN), 0);
    assert_eq!(quantize_pcm16(f32::INFINITY), i16::MAX);
    assert_eq!(quantize_pcm16(f32::NEG_INFINITY), i16::MIN);
}

#[kithara::test]
fn seed_zero_draws_place_adjacent_inputs_on_opposite_sides_of_pcm16_ties() {
    let mut lower = TpdfDither::new(0);
    let mut exact = TpdfDither::new(0);
    let mut upper = TpdfDither::new(0);
    for (numerator, expected) in [
        (808_950.0_f32, [0, 1, 1]),
        (7_456_603.0, [-1, -1, 0]),
        (-4_681_194.0, [-1, -1, 0]),
        (1_638_777.0, [-1, -1, 0]),
    ] {
        let input = numerator * 2.0_f32.powi(-39);
        assert_eq!(
            [
                lower.quantize(input.next_down()),
                exact.quantize(input),
                upper.quantize(input.next_up()),
            ],
            expected
        );
    }
    assert_eq!(exact.state(), 0xf1bb_cdcb_fa53_e0a8);
    assert_eq!(lower, exact);
    assert_eq!(upper, exact);
}

#[kithara::test]
fn saved_dither_state_resumes_at_every_block_boundary_after_wraparound() {
    let unit = 2.0_f32.powi(-39);
    let cases = [
        (8_701_575.0 * unit, 1),
        (f32::NAN, 0),
        (f32::INFINITY, i16::MAX),
        (-1.0, i16::MIN + 1),
        (f32::from_bits(1), 1),
        (-0.0, -1),
        (f32::MIN, i16::MIN),
        (-548_460.0 * unit, -1),
        (1.0, i16::MAX),
        (f32::NEG_INFINITY, i16::MIN),
        (0.25, 8192),
        (0.25 / 32768.0, 1),
        (-0.25 / 32768.0, -1),
        (f32::MAX, i16::MAX),
        (-0.5, -16_383),
        (0.5, 16_383),
    ];
    for split in 0..=cases.len() {
        let (prefix, suffix) = cases.split_at(split);
        let mut state = u64::MAX;
        for block in [prefix, suffix] {
            let mut dither = TpdfDither::new(state);
            for &(input, expected) in block {
                assert_eq!(
                    dither.quantize(input),
                    expected,
                    "split {split}, input {input}"
                );
            }
            state = dither.state();
        }
        assert_eq!(state, 0xc6ef_372f_e94f_829f);
    }
}

#[kithara::test]
fn dither_rails_exceptional_codes_and_draw_count() {
    let mut state = TpdfDither::new(0);
    let mut position = 0_u64;
    for (input, expected) in [
        (f32::NAN, 0),
        (f32::INFINITY, i16::MAX),
        (f32::NEG_INFINITY, i16::MIN),
        (2.0, i16::MAX),
        (-2.0, i16::MIN),
    ] {
        assert_eq!(state.quantize(input), expected);
        position = position.wrapping_add(0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(2));
        assert_eq!(state.state(), position);
    }
    for _ in 0..1024 {
        assert_eq!(state.quantize(1.0), i16::MAX);
        assert!((i16::MIN..=i16::MIN + 1).contains(&state.quantize(-1.0)));
    }
}

#[kithara::test]
fn dither_zero_pcm_and_seed_reproduction() {
    let mut first = TpdfDither::new(81);
    let mut second = first.clone();
    let mut nonzero = false;
    for _ in 0..4096 {
        let code = first.quantize(0.0);
        nonzero |= code != 0;
        assert_eq!(code, second.quantize(-0.0));
        assert!((-1..=1).contains(&code));
    }
    assert!(nonzero);
    assert_eq!(first, second);
}
