#![forbid(unsafe_code)]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara_dsp::{StatefulSample, pcm::Store};
use kithara_effects::{
    DeckEffect, EffectFormat, FxParamChange, FxSlot, MasterFx, MasterSlot, Switch, TypedSlot,
    chorus::ChorusConfig,
    delay::{DelayTime, Feedback, FeedbackDelayConfig, FeedbackHighPass},
    filter::FilterSettings,
    glue_compressor::{Amount, GlueCompressorConfig},
    graphic_eq::GraphicEqConfig,
    phaser::{Center, Depth, PhaserConfig, PhaserFeedback},
    reverb::ReverbConfig,
    sub_mono::SubMonoConfig,
    tone::ToneConfig,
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

fn render<W: EffectFormat>(effect: &mut dyn DeckEffect<W>, input: &[W::Plane]) -> Vec<W::Plane>
where
    W::Plane: Default,
{
    let mut left = vec![W::Plane::default(); input.len()];
    let mut right = left.clone();
    effect.process([input, input], [&mut left, &mut right]);
    left
}

fn set<W: EffectFormat>(effect: &mut dyn DeckEffect<W>, index: usize, value: f64) {
    effect.set(FxParamChange { index, value });
}

fn exercise<T>(pos: T::Raw, neg: T::Raw)
where
    T: StatefulSample,
    T::History: Default + PartialEq + std::fmt::Debug + Send + num_traits::ToPrimitive
        + num_traits::ToBytes + num_traits::FromBytes<Bytes: Default>,
    Switch<EqSlot<T>>: FxSlot<TestPools, Sample<T>>,
    MasterSlot<TestPools, Sample<T>>: FxSlot<TestPools, Sample<T>>,
{
    let samples = [pos, neg].map(|raw| T::input(Sample::<T>::new(raw).unwrap()).unwrap());
    check_partitions::<T>(samples[0]);
    let input = samples.repeat(FRAMES / 2);
    let transition = samples.repeat(FADE / 2);
    let region = pools();
    let slot = || TypedSlot::<T, _>::new(GraphicEqConfig::default());
    let prepare = || slot().prepare(RATE, FAST, &region).unwrap();
    let mut switch = Switch::new(slot()).prepare(RATE, FAST, &region).unwrap();
    let enabled = switch.parameters().len() - 1;
    let mut master = MasterSlot::<TestPools, Sample<T>>::new(MasterFx::Tone)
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

fn check_partitions<T: StatefulSample>(sample: T::History)
where
    T::History: PartialEq + std::fmt::Debug + Send + num_traits::ToPrimitive
        + num_traits::ToBytes + num_traits::FromBytes<Bytes: Default>,
{
    let glue = GlueCompressorConfig::builder().amount(Amount::MAX).build();
    let delay = FeedbackDelayConfig::builder()
        .capacity(NonZeroUsize::new(8).unwrap())
        .time(DelayTime::checked(3.0).unwrap())
        .feedback(Feedback::checked(0.25).unwrap())
        .high_pass(FeedbackHighPass::checked(1000.0).unwrap())
        .build()
        .unwrap();
    let slots: [(&dyn FxSlot<TestPools, Sample<T>>, Option<f64>); 7] = [
        (&TypedSlot::<T, _>::new(delay), None),
        (&TypedSlot::<T, _>::new(ChorusConfig::default()), None),
        (&TypedSlot::<T, _>::new(PhaserConfig::default()), None),
        (&TypedSlot::<T, _>::new(glue), None),
        (&TypedSlot::<T, _>::new(ReverbConfig::default()), None),
        (&TypedSlot::<T, _>::new(SubMonoConfig::default()), None),
        (&TypedSlot::<T, _>::new(FilterSettings::default()), Some(-0.5)),
    ];
    let region = pools();
    let input = vec![sample; 2048];
    let silent = vec![T::ZERO; input.len()];
    for (slot, knob) in slots {
        let mut effect = slot.prepare(RATE, RATE, &region).unwrap();
        if let Some(value) = knob {
            set(effect.as_mut(), 0, value);
            effect.reset();
        }
        let [mut left, mut right, mut a, mut b] = std::array::from_fn(|_| silent.clone());
        effect.process([&input, &silent], [&mut left, &mut right]);
        assert_ne!(left, silent);
        assert_ne!(left, input);
        effect.reset();
        for range in [0..1, 1..129, 129..2048] {
            effect.process(
                [&input[range.clone()], &silent[range.clone()]],
                [&mut a[range.clone()], &mut b[range]],
            );
        }
        assert_eq!([a, b], [left, right]);
    }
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

#[kithara::test]
fn integer_phaser_and_equalizer_retire_and_stay_silent() {
    let cfg = PhaserConfig::builder()
        .center(Center::MIN)
        .depth(Depth::MIN)
        .feedback(PhaserFeedback::MIN)
        .build();
    let mut phaser = TypedSlot::<i8, _>::new(cfg).prepare(RATE, RATE, &pools()).unwrap();
    let mut eq = TypedSlot::<i8, _>::new(GraphicEqConfig::default())
        .prepare(RATE, RATE, &pools())
        .unwrap();
    set(eq.as_mut(), BAND, 12.0);
    eq.reset();
    for effect in [&mut eq, &mut phaser] {
        let effect = effect.as_mut();
        let _ = render(effect, &[100 << 16]);
        assert!(!effect.tail_exhausted());
        let _ = render(effect, &[0]);
        for _ in 0..256 {
            if effect.tail_exhausted() {
                break;
            }
            let _ = render(effect, &[0; FRAMES]);
        }
        assert!(effect.tail_exhausted());
        assert_eq!(render(effect, &[0; FRAMES]), [0; FRAMES]);
        assert!(effect.tail_exhausted());
    }
}

#[kithara::test]
fn sub_mono_keeps_the_live_tail_at_a_lower_rate() {
    let mut sub = TypedSlot::<f64, _>::new(SubMonoConfig::default())
        .prepare(FAST, FAST, &pools())
        .unwrap();
    let _ = render(sub.as_mut(), &[1.0]);
    let _ = render(sub.as_mut(), &[0.0; 2000]);
    sub.update_sample_rate(NonZeroU32::new(8000).unwrap());
    assert!(!sub.tail_exhausted());
    assert!(render(sub.as_mut(), &[0.0; FRAMES]).iter().any(|&v| v != 0.0));
    let _ = render(sub.as_mut(), &[0.0; 4000]);
    assert!(sub.tail_exhausted());
}
