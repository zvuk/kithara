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
        assert!((i16::MAX - 1..=i16::MAX).contains(&state.quantize(1.0)));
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
