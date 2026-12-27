#![forbid(unsafe_code)]

use std::num::NonZeroU32;

use kithara_dsp::{StatefulSample, pcm::Store};
use kithara_effects::{
    DeckEffect, FxParamChange, FxSlot, MasterFx, MasterSlot, Switch, TypedSlot,
    graphic_eq::GraphicEqConfig, tone::ToneConfig,
};
use kithara_signal::{Sample, SampleDomain};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("a nonzero rate");
const FAST: NonZeroU32 = NonZeroU32::new(96_000).expect("a nonzero rate");
const FRAMES: usize = 64;
const FADE: usize = 240;
const BAND: usize = 6;

type EqSlot<T> = TypedSlot<T, GraphicEqConfig>;

fn render<W: Copy + Default>(effect: &mut dyn DeckEffect<W>, input: &[W]) -> Vec<W> {
    let mut left = vec![W::default(); input.len()];
    let mut right = left.clone();
    effect.process([input, input], [&mut left, &mut right]);
    left
}

fn set<W>(effect: &mut dyn DeckEffect<W>, index: usize, value: f64) {
    effect.set(FxParamChange { index, value });
}

fn exercise<T>(pos: T::Raw, neg: T::Raw)
where
    T: StatefulSample,
    T::History: Default + PartialEq + std::fmt::Debug,
    EqSlot<T>: FxSlot<TestPools, T::History>,
    TypedSlot<T, ToneConfig>: FxSlot<TestPools, T::History>,
    Switch<EqSlot<T>>: FxSlot<TestPools, T::History>,
    MasterSlot<TestPools, T::History>: FxSlot<TestPools, T::History>,
{
    let samples = [pos, neg].map(|raw| T::input(Sample::<T>::new(raw).unwrap()).unwrap());
    let input = samples.repeat(FRAMES / 2);
    let transition = samples.repeat(FADE / 2);
    let region = pools();
    let slot = || TypedSlot::<T, _>::new(GraphicEqConfig::default());
    let prepare = || slot().prepare(RATE, FAST, &region).unwrap();
    let mut switch = Switch::new(slot()).prepare(RATE, FAST, &region).unwrap();
    let enabled = switch.parameters().len() - 1;
    let mut master = MasterSlot::<TestPools, T::History>::new(MasterFx::Tone)
        .offer(MasterFx::Tone, TypedSlot::<T, _>::new(ToneConfig::default()))
        .prepare(RATE, FAST, &region)
        .unwrap();
    for (effect, gain, on, target) in [
        (&mut switch, 0, enabled, 12.0),
        (&mut master, 4, 1, 1.5),
    ] {
        let effect = effect.as_mut();
        assert_eq!(render(effect, &input), input);
        set(effect, gain, target);
        set(effect, on, 1.0);
        let fade = render(effect, &transition);
        assert_ne!(fade[FADE - 1], transition[FADE - 1]);
        set(effect, on, 0.0);
        let fade = render(effect, &transition);
        assert_eq!(fade[FADE - 1], transition[FADE - 1]);
        assert_eq!(render(effect, &input), input);
    }

    let mut first = prepare();
    let mut second = prepare();
    for effect in [&mut first, &mut second] {
        set(effect.as_mut(), 0, 12.0);
        effect.reset();
    }
    let mid = render(first.as_mut(), &input);
    let chained = render(second.as_mut(), &mid);
    let gain = T::coefficient(10.0_f64.powf(12.0 / 20.0)).unwrap();
    for ((&dry, &wet), &out) in input.iter().zip(&mid).zip(&chained) {
        let reference = T::weighted(&[dry], &[gain]).unwrap();
        assert_eq!(wet, reference);
        assert_eq!(out, T::weighted(&[reference], &[gain]).unwrap());
    }
    if T::DOMAIN != SampleDomain::Float || T::BIT_DEPTH != 64 {
        let packed: Sample<T> = T::output(mid[0], Store::Saturating).unwrap();
        let narrowed = T::input(packed).unwrap();
        assert_ne!(chained[0], T::weighted(&[narrowed], &[gain]).unwrap());
    }

    let mut kept = prepare();
    let mut edited = prepare();
    for effect in [&mut kept, &mut edited] {
        set(effect.as_mut(), BAND, 12.0);
        let _ = render(effect.as_mut(), &input);
    }
    set(edited.as_mut(), BAND, 13.0);
    set(edited.as_mut(), BAND, f64::NAN);
    set(edited.as_mut(), 99, 0.0);
    assert_eq!(render(kept.as_mut(), &input), render(edited.as_mut(), &input));
    kept.update_sample_rate(FAST);
    edited.update_sample_rate(FAST);
    let retuned = render(edited.as_mut(), &input);
    assert_eq!(retuned, render(kept.as_mut(), &input));
    assert_ne!(retuned, input);
    assert_ne!(retuned, vec![T::ZERO; FRAMES]);
}

macro_rules! typed_chain {
    ($($name:ident: $ty:ty, $pos:expr, $neg:expr);+ $(;)?) => {$(
        #[kithara::test]
        fn $name() {
            exercise::<$ty>($pos, $neg);
        }
    )+};
}

typed_chain! {
    typed_chain_f32: f32, 0.4, -0.4;
    typed_chain_f64: f64, 0.4, -0.4;
    typed_chain_i8: i8, 50, -50;
    typed_chain_u8: u8, 178, 78;
    typed_chain_i16: i16, 13_107, -13_107;
    typed_chain_u16: u16, 45_875, 19_661;
    typed_chain_i24: kithara_signal::I24, 3_355_443, -3_355_443;
    typed_chain_u24: kithara_signal::U24, 11_744_051, 5_033_165;
    typed_chain_i32: i32, 858_993_459, -858_993_459;
    typed_chain_u32: u32, 3_006_477_107, 1_288_490_189;
    typed_chain_i64: i64, 3_689_348_814_741_910_323, -3_689_348_814_741_910_323;
    typed_chain_u64: u64, 12_912_720_851_596_686_131, 5_534_023_222_112_865_485;
}

#[kithara::test]
fn switched_bypass_preserves_bits_and_adjacent_integer_codes() {
    let mut float = Switch::new(TypedSlot::<f64, _>::new(ToneConfig::default()))
        .prepare(RATE, FAST, &pools())
        .unwrap();
    let dry = [-0.0, 0.0, 1.0_f64.next_down()];
    let wet = render(float.as_mut(), &dry);
    assert_eq!(wet.iter().copied().map(f64::to_bits).collect::<Vec<_>>(), dry.map(f64::to_bits));
    let mut integer = Switch::new(TypedSlot::<i64, _>::new(ToneConfig::default()))
        .prepare(RATE, FAST, &pools())
        .unwrap();
    let dry = [i64::MAX - 1, i64::MAX]
        .map(|code| i64::input(Sample::<i64>::new(code).unwrap()).unwrap());
    assert_eq!(render(integer.as_mut(), &dry), dry);
}
