#![forbid(unsafe_code)]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara_dsp::{StatefulSample, pcm::Store};
use kithara_effects::{
    DeckEffect, EffectFormat, FxParamChange, FxPrepareError, FxSlot, MasterFx, MasterSlot, Switch,
    TypedSlot,
    chorus::ChorusConfig,
    delay::{DelayTime, Feedback, FeedbackDelayConfig, FeedbackHighPass},
    filter::{Cutoff, FilterSettings, Q},
    glue_compressor::{Amount, GlueCompressorConfig},
    graphic_eq::GraphicEqConfig,
    phaser::{Center, Depth, PhaserConfig, PhaserFeedback},
    reverb::ReverbConfig,
    sub_mono::SubMonoConfig,
    tone::ToneConfig,
};
use kithara_signal::{Sample, SampleDomain};
use kithara_test_utils::{
    bufpool::{TestPools, pools, pools_with_budget},
    kithara,
};

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("a nonzero rate");
const FAST: NonZeroU32 = NonZeroU32::new(96_000).expect("a nonzero rate");
const FRAMES: usize = 64;
const FADE: usize = 240;
const BAND: usize = 6;

fn render<W: EffectFormat>(effect: &mut dyn DeckEffect<W>, input: &[W::Plane]) -> Vec<W::Plane>
where
    W::Plane: Default + PartialEq + std::fmt::Debug,
{
    let [mut left, mut right] = std::array::from_fn(|_| vec![W::Plane::default(); input.len()]);
    effect.process([input, input], [&mut left, &mut right]);
    assert_eq!(left, right);
    left
}

fn set<W: EffectFormat>(effect: &mut dyn DeckEffect<W>, index: usize, value: f64) {
    effect.set(FxParamChange { index, value });
}

fn exercise<T>(pos: T::Raw, neg: T::Raw)
where
    T: StatefulSample,
    T::History: Default
        + PartialEq
        + std::fmt::Debug
        + Send
        + num_traits::ToPrimitive
        + num_traits::ToBytes
        + num_traits::FromBytes<Bytes: Default>,
    Switch<TypedSlot<T, GraphicEqConfig>>: FxSlot<TestPools, Sample<T>>,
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
        .offer(
            MasterFx::Tone,
            TypedSlot::<T, _>::new(ToneConfig::default()),
        )
        .prepare(RATE, FAST, &region)
        .unwrap();
    let cases = [(&mut switch, 0, enabled, 12.0), (&mut master, 4, 1, 1.5)];
    for (effect, gain, on, target) in cases {
        let effect = effect.as_mut();
        assert_eq!(render(effect, &input), input);
        set(effect, gain, target);
        set(effect, on, 1.0);
        assert_ne!(render(effect, &transition)[FADE - 1], transition[FADE - 1]);
        set(effect, on, 0.0);
        assert_eq!(render(effect, &transition)[FADE - 1], transition[FADE - 1]);
        assert_eq!(render(effect, &input), input);
    }

    let [mut first, mut second] = [prepare(), prepare()];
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

    let [mut kept, mut edited] = [prepare(), prepare()];
    for effect in [&mut kept, &mut edited] {
        set(effect.as_mut(), BAND, 12.0);
        let _ = render(effect.as_mut(), &input);
    }
    set(edited.as_mut(), BAND, 13.0);
    set(edited.as_mut(), BAND, f64::NAN);
    set(edited.as_mut(), 99, 0.0);
    assert_eq!(
        render(kept.as_mut(), &input),
        render(edited.as_mut(), &input)
    );
    kept.update_sample_rate(FAST);
    edited.update_sample_rate(FAST);
    let retuned = render(edited.as_mut(), &input);
    assert_eq!(retuned, render(kept.as_mut(), &input));
    assert_ne!(retuned, input);
    assert_ne!(retuned, vec![T::ZERO; FRAMES]);
}

fn delay(time: f64, capacity: usize, feedback: f32, cutoff: f32) -> FeedbackDelayConfig {
    FeedbackDelayConfig::builder()
        .capacity(NonZeroUsize::new(capacity).unwrap())
        .time(DelayTime::checked(time).unwrap())
        .feedback(Feedback::checked(feedback).unwrap())
        .high_pass(FeedbackHighPass::checked(cutoff).unwrap())
        .build()
        .unwrap()
}

fn check_partitions<T: StatefulSample>(sample: T::History)
where
    T::History: PartialEq
        + std::fmt::Debug
        + Send
        + num_traits::ToPrimitive
        + num_traits::ToBytes
        + num_traits::FromBytes<Bytes: Default>,
{
    let glue = GlueCompressorConfig::builder().amount(Amount::MAX).build();
    let slots: [(&dyn FxSlot<TestPools, Sample<T>>, Option<f64>); 7] = [
        (&TypedSlot::<T, _>::new(delay(3.0, 8, 0.25, 1000.0)), None),
        (&TypedSlot::<T, _>::new(ChorusConfig::default()), None),
        (&TypedSlot::<T, _>::new(PhaserConfig::default()), None),
        (&TypedSlot::<T, _>::new(glue), None),
        (&TypedSlot::<T, _>::new(ReverbConfig::default()), None),
        (&TypedSlot::<T, _>::new(SubMonoConfig::default()), None),
        (
            &TypedSlot::<T, _>::new(FilterSettings::default()),
            Some(-0.5),
        ),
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

#[kithara::test]
#[case::f32(|| exercise::<f32>(0.4, -0.4))]
#[case::f64(|| exercise::<f64>(0.4, -0.4))]
#[case::i8(|| exercise::<i8>(50, -50))]
#[case::u8(|| exercise::<u8>(178, 78))]
#[case::i16(|| exercise::<i16>(13_107, -13_107))]
#[case::u16(|| exercise::<u16>(45_875, 19_661))]
#[case::i24(|| exercise::<kithara_signal::I24>(3_355_443, -3_355_443))]
#[case::u24(|| exercise::<kithara_signal::U24>(11_744_051, 5_033_165))]
#[case::i32(|| exercise::<i32>(858_993_459, -858_993_459))]
#[case::u32(|| exercise::<u32>(3_006_477_107, 1_288_490_189))]
#[case::i64(|| exercise::<i64>(3_689_348_814_741_910_323, -3_689_348_814_741_910_323))]
#[case::u64(|| exercise::<u64>(12_912_720_851_596_686_131, 5_534_023_222_112_865_485))]
fn typed_chain(#[case] run: fn()) {
    run();
}

#[kithara::test]
fn overflow_silences_only_the_failed_frame() {
    let slot = TypedSlot::<f64, _>::new(GraphicEqConfig::default());
    let mut fx = slot.prepare(RATE, RATE, &pools()).unwrap();
    set(fx.as_mut(), 0, 12.0);
    fx.reset();
    let dry = [0.25, f64::MAX, 0.25];
    let whole = render(fx.as_mut(), &dry);
    fx.reset();
    assert_eq!(whole, dry.map(|x| render(fx.as_mut(), &[x])[0]));
    assert!(whole[0] > 0.25 && whole[1] == 0.0 && whole[2] == whole[0]);
}

#[kithara::test]
fn integer_low_pass_keeps_stored_energy_and_retires_fixed_points() {
    let prepare = |settings: FilterSettings, rate| {
        let mut fx = TypedSlot::<i8, _>::new(settings)
            .prepare(rate, rate, &pools())
            .unwrap();
        set(fx.as_mut(), 0, -1.0);
        fx.reset();
        fx
    };
    let mut low = prepare(FilterSettings::default(), FAST);
    let _ = render(low.as_mut(), &[127 << 16; 5]);
    assert!(
        render(low.as_mut(), &[0; 1024])
            .iter()
            .any(|&x| x > 1 << 15)
    );
    let cutoff = 48_000.0 * 0.1_f64.atan() / std::f64::consts::PI;
    let settings = FilterSettings::builder()
        .low_extreme(Cutoff::checked(cutoff).unwrap())
        .q(Q::MIN)
        .build()
        .unwrap();
    let mut damped = prepare(settings, RATE);
    let _ = render(damped.as_mut(), &[2010, -10]);
    let _ = render(damped.as_mut(), &[0; FRAMES]);
    assert!(damped.tail_exhausted());
    set(damped.as_mut(), 0, 0.5);
    damped.reset();
    set(damped.as_mut(), 0, 0.5_f64.next_up());
    assert_eq!(render(damped.as_mut(), &[0]), [0]);
    assert!(damped.tail_exhausted());
}

#[kithara::test]
fn integer_delay_retires_a_sub_floor_cycle() {
    let rate = NonZeroU32::new(8000).unwrap();
    let slot = TypedSlot::<i8, _>::new(delay(2.0, 2, 0.95, 2000.0));
    let mut fx = slot.prepare(rate, rate, &pools()).unwrap();
    assert_eq!(render(fx.as_mut(), &[7, -7, 6, -2])[2], 7);
    let _ = render(fx.as_mut(), &[0; FRAMES]);
    assert!(fx.tail_exhausted());
    assert_eq!(render(fx.as_mut(), &[0; FRAMES]), [0; FRAMES]);
}

#[kithara::test]
fn integer_delay_drains_after_feedback_changes_and_during_cutoff_automation() {
    let slot = TypedSlot::<i8, _>::new(delay(1.0, 1, 1.0 / 1024.0, 20.0));
    let mut fx = slot.prepare(RATE, RATE, &pools()).unwrap();
    assert_eq!(render(fx.as_mut(), &[65536, 0]), [0, 65536]);
    set(fx.as_mut(), 1, 0.25);
    assert_eq!(render(fx.as_mut(), &[0; 8192])[0], 64);
    assert!(fx.tail_exhausted());
    set(fx.as_mut(), 1, 0.5);
    assert_eq!(render(fx.as_mut(), &[1]), [0]);
    for cutoff in [20.0, 21.0].into_iter().cycle().take(8192 / FRAMES) {
        set(fx.as_mut(), 2, cutoff);
        let _ = render(fx.as_mut(), &[0; FRAMES]);
    }
    assert!(fx.tail_exhausted());
    set(fx.as_mut(), 2, 20.0);
    assert_eq!(render(fx.as_mut(), &[4608, -2317]), [0, 4608]);
    for _ in 0..8192 / FRAMES {
        set(fx.as_mut(), 2, 4000.0);
        set(fx.as_mut(), 2, 20.0);
        let _ = render(fx.as_mut(), &[0; FRAMES]);
    }
    assert!(fx.tail_exhausted());
}

#[kithara::test]
fn bypass_and_pure_delay_preserve_extreme_values_and_signed_zero_at_nyquist() {
    let rate = NonZeroU32::new(8000).unwrap();
    let slot = TypedSlot::<f64, _>::new(delay(1.0, 1, 0.0, 4000.0));
    let mut bypass = Switch::new(slot).prepare(rate, rate, &pools()).unwrap();
    let mut echo = slot.prepare(rate, rate, &pools()).unwrap();
    let dry = [f64::MAX, 0.0, -0.0, 1.0_f64.next_up(), 0.0];
    let bits = |wet: &[f64]| wet.iter().copied().map(f64::to_bits).collect::<Vec<_>>();
    assert_eq!(bits(&render(bypass.as_mut(), &dry)), bits(&dry));
    assert_eq!(bits(&render(echo.as_mut(), &dry)[1..]), bits(&dry[..4]));
}

#[kithara::test]
fn bypass_and_retuned_delay_preserve_adjacent_integer_codes() {
    let slot = TypedSlot::<i64, _>::new(delay(2.0, 8, 0.0, 100.0));
    let mut integer = Switch::new(slot).prepare(RATE, FAST, &pools()).unwrap();
    let dry =
        [i64::MAX - 1, i64::MAX].map(|code| i64::input(Sample::<i64>::new(code).unwrap()).unwrap());
    assert_eq!(render(integer.as_mut(), &dry), dry);
    let mut echo = slot.prepare(RATE, FAST, &pools()).unwrap();
    assert_eq!(render(echo.as_mut(), &dry), [0; 2]);
    assert!(!echo.tail_exhausted());
    set(echo.as_mut(), 0, 9.0);
    echo.update_sample_rate(FAST);
    assert_eq!(render(echo.as_mut(), &[0; 2]), dry);
}

#[kithara::test]
fn delay_copies_the_destination_at_the_end_of_a_tap_fade() {
    let slot = TypedSlot::<f64, _>::new(delay(1.0, 2, 0.0, 100.0));
    let mut fx = slot.prepare(RATE, RATE, &pools()).unwrap();
    set(fx.as_mut(), 0, 2.0);
    let _ = render(fx.as_mut(), &[0.0; 957]);
    assert_eq!(render(fx.as_mut(), &[1.0, f64::MAX, 0.0])[2], 1.0);
}

#[kithara::test]
fn working_delay_crossfades_a_live_tail_and_retires_on_bypass() {
    let slot = TypedSlot::<f64, _>::new(delay(4.0, 8, 0.5, 100.0));
    let mut fx = Switch::new(slot).prepare(RATE, RATE, &pools()).unwrap();
    set(fx.as_mut(), 3, 1.0);
    fx.reset();
    fx.process([&[1.0], &[0.0]], [&mut [0.0], &mut [0.0]]);
    set(fx.as_mut(), 3, 0.0);
    let [mut left, mut right] = [[0.0; FADE - 1]; 2];
    fx.process([&[0.0; FADE - 1]; 2], [&mut left, &mut right]);
    assert!((left[3] - (1.0 - 4.0 / 240.0)).abs() < 1e-14);
    assert!(left[7] > 0.4 && left[7] < 0.5);
    assert_eq!(right, [0.0; FADE - 1]);
    assert!(!fx.tail_exhausted());
    assert_eq!(render(fx.as_mut(), &[0.0]), [0.0]);
    assert!(fx.tail_exhausted());
}

#[kithara::test]
fn fractional_echoes_recombine_with_dry_without_pcm_stores() {
    let slot = TypedSlot::<i64, _>::new(delay(1.0, 4, 0.0, 100.0));
    let prepare = |time| {
        let mut fx = slot.prepare(RATE, RATE, &pools()).unwrap();
        set(fx.as_mut(), 0, time);
        fx.reset();
        fx
    };
    let sample = i64::input(Sample::<i64>::new(1).unwrap()).unwrap();
    let dry = [sample, 0, 0, 0, 0, 0];
    let mid = render(prepare(1.5).as_mut(), &dry);
    let wet = render(prepare(1.5).as_mut(), &mid);
    let mut send = prepare(3.0);
    let mut parallel = render(send.as_mut(), &dry[..1]);
    assert!(!send.tail_exhausted());
    parallel.extend(render(send.as_mut(), &dry[1..]));
    assert_eq!(wet, [0, 0, sample / 4, sample / 2, sample / 4, 0]);
    assert_eq!(parallel, [0, 0, 0, sample, 0, 0]);
    let gains = [1.0, 0.5, 0.5].map(|g| i64::coefficient(g).unwrap());
    let result: [i64; 6] = std::array::from_fn(|i| {
        let mixed = i64::weighted(&[dry[i], wet[i], parallel[i]], &gains).unwrap();
        let packed: Sample<i64> = i64::output(mixed, Store::Checked).unwrap();
        packed.get()
    });
    assert_eq!(result, [1, 0, 0, 1, 0, 0]);
}

#[kithara::test]
fn working_delay_obeys_session_budget_and_complementary_choice_weights() {
    let slot = TypedSlot::<i64, _>::new(delay(512.0, 512, 0.0, 100.0));
    let refused = slot.prepare(RATE, RATE, &pools_with_budget(64));
    assert!(matches!(refused, Err(FxPrepareError::Pool(_))));
    let mut master = MasterSlot::new(MasterFx::Tone)
        .offer(MasterFx::Tone, slot)
        .offer(MasterFx::Sub, slot)
        .prepare(RATE, RATE, &pools())
        .unwrap();
    set(master.as_mut(), 1, 1.0);
    master.reset();
    set(master.as_mut(), 0, 2.0);
    assert_eq!(render(master.as_mut(), &[1_i128 << 78; FADE]), [0; FADE]);
}

#[kithara::test]
fn integer_phaser_and_equalizer_retire_and_stay_silent() {
    let cfg = PhaserConfig::builder()
        .center(Center::MIN)
        .depth(Depth::MIN)
        .feedback(PhaserFeedback::MIN)
        .build();
    let mut phaser = TypedSlot::<i8, _>::new(cfg)
        .prepare(RATE, RATE, &pools())
        .unwrap();
    let eq_slot = TypedSlot::<i8, _>::new(GraphicEqConfig::default());
    let mut eq = eq_slot.prepare(RATE, FAST, &pools()).unwrap();
    set(eq.as_mut(), BAND, 12.0);
    eq.reset();
    for effect in [&mut eq, &mut phaser] {
        let effect = effect.as_mut();
        let _ = render(effect, &[100 << 16]);
        assert!(!effect.tail_exhausted());
        let _ = render(effect, &[0]);
        let _ = render(effect, &[0; 256 * FRAMES]);
        assert!(effect.tail_exhausted());
        assert_eq!(render(effect, &[0; FRAMES]), [0; FRAMES]);
        assert!(effect.tail_exhausted());
    }
    eq.update_sample_rate(NonZeroU32::new(64_000).unwrap());
    set(eq.as_mut(), BAND, 0.0);
    set(eq.as_mut(), 10, 12.0);
    eq.reset();
    let _ = render(eq.as_mut(), &[24_000, 0]);
    eq.update_sample_rate(NonZeroU32::new(32_001).unwrap());
    let _ = render(eq.as_mut(), &[0; FRAMES]);
    assert!(eq.tail_exhausted());
}

#[kithara::test]
fn sub_mono_keeps_the_live_tail_at_a_lower_rate() {
    let slot = TypedSlot::<f64, _>::new(SubMonoConfig::default());
    let mut sub = slot.prepare(FAST, FAST, &pools()).unwrap();
    let _ = render(sub.as_mut(), &[1.0]);
    let _ = render(sub.as_mut(), &[0.0; 2000]);
    sub.update_sample_rate(NonZeroU32::new(8000).unwrap());
    assert!(!sub.tail_exhausted());
    assert!(
        render(sub.as_mut(), &[0.0; FRAMES])
            .iter()
            .any(|&v| v != 0.0)
    );
    let _ = render(sub.as_mut(), &[0.0; 4000]);
    assert!(sub.tail_exhausted());
}
