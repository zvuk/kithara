#![forbid(unsafe_code)]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara_dsp::{StatefulSample, pcm::Store, spectrum::FftLen};
use kithara_effects::{
    Ceiling, DeckEffect, EffectFormat, FxParamChange, FxPrepareError, FxSlot, GainDb,
    LimiterConfig, LimiterControls, LookaheadMs, LowestGain, MasterFx, MasterSlot, Switch,
    TypedLimiter, TypedSlot,
    chorus::ChorusConfig,
    delay::{DelayTime, Feedback, FeedbackDelayConfig, FeedbackHighPass},
    eq::{EqConfig, TypedIsolatorEq, TypedStereoEq, generate_log_spaced_bands},
    filter::{Cutoff, FilterSettings, Q},
    glue_compressor::{Amount, GlueCompressorConfig},
    graphic_eq::GraphicEqConfig,
    phaser::{Center, Depth, PhaserConfig, PhaserFeedback},
    reverb::ReverbConfig,
    saturator::{Drive, SaturatorConfig},
    spectral::{Longest, SpectralDelayConfig},
    sub_mono::SubMonoConfig,
    tone::ToneConfig,
};
use kithara_signal::{FullScale, Sample, SampleDomain};
use kithara_test_utils::{
    bufpool::{TestPools, pools, pools_with_budget},
    kithara,
};

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("a nonzero rate");
const FAST: NonZeroU32 = NonZeroU32::new(96_000).expect("a nonzero rate");
const FRAMES: usize = 64;
const FADE: usize = 240;
const BAND: usize = 6;

type SlotCase<'slot, T> = (&'slot dyn FxSlot<TestPools, Sample<T>>, Option<f64>);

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

fn typed<T, C>(config: C) -> TypedSlot<T, C> {
    TypedSlot::new(config)
}

fn prep<T: StatefulSample, C>(c: C, r: NonZeroU32, m: NonZeroU32) -> Box<dyn DeckEffect<Sample<T>>>
where
    TypedSlot<T, C>: FxSlot<TestPools, Sample<T>>,
{
    typed(c).prepare(r, m, &pools()).expect("prep")
}

fn bits(wet: &[f64]) -> Vec<u64> {
    wet.iter().copied().map(f64::to_bits).collect()
}

fn i64_in(code: i64) -> i128 {
    i64::input(Sample::<i64>::new(code).expect("sample")).expect("input")
}

fn lim_cfg(c: f32, ms: f32) -> LimiterConfig {
    let (c, ms) = (
        Ceiling::try_from(c).expect("ceiling"),
        LookaheadMs::try_from(ms).expect("lookahead"),
    );
    LimiterConfig::builder().ceiling(c).lookahead_ms(ms).build()
}

fn delay(time: f64, capacity: usize, feedback: f32, cutoff: f32) -> FeedbackDelayConfig {
    FeedbackDelayConfig::builder()
        .capacity(NonZeroUsize::new(capacity).expect("capacity"))
        .time(DelayTime::checked(time).expect("time"))
        .feedback(Feedback::checked(feedback).expect("feedback"))
        .high_pass(FeedbackHighPass::checked(cutoff).expect("cutoff"))
        .build()
        .expect("delay")
}

fn exercise<T>(pos: T::Raw, neg: T::Raw)
where
    T: StatefulSample,
    T::History: Default
        + PartialEq
        + std::fmt::Debug
        + Send
        + num_traits::ToPrimitive
        + num_traits::FromPrimitive
        + num_traits::ToBytes
        + num_traits::FromBytes<Bytes: Default>,
    Switch<TypedSlot<T, GraphicEqConfig>>: FxSlot<TestPools, Sample<T>>,
    MasterSlot<TestPools, Sample<T>>: FxSlot<TestPools, Sample<T>>,
{
    let samples = [pos, neg].map(|raw| {
        let s = Sample::<T>::new(raw).expect("sample");
        T::input(s).expect("input")
    });
    let region = pools();
    let sat_max = SaturatorConfig::builder().drive(Drive::MAX).build();
    let glue = GlueCompressorConfig::builder().amount(Amount::MAX).build();
    let longest = Longest::checked(0.01).expect("longest");
    let spec = SpectralDelayConfig::builder()
        .fft_len(FftLen::new(64).expect("fft_len"))
        .max_delay(longest)
        .longest(longest)
        .build()
        .expect("spectral");
    let slots: [SlotCase<'_, T>; 10] = [
        (&typed::<T, _>(delay(3.0, 8, 0.25, 1000.0)), None),
        (&typed::<T, _>(ChorusConfig::default()), None),
        (&typed::<T, _>(PhaserConfig::default()), None),
        (&typed::<T, _>(glue), None),
        (&typed::<T, _>(ReverbConfig::default()), None),
        (&typed::<T, _>(SubMonoConfig::default()), None),
        (&typed::<T, _>(FilterSettings::default()), Some(-0.5)),
        (&typed::<T, _>(sat_max), None),
        (&typed::<T, _>(spec), None),
        (&typed::<T, _>(lim_cfg(0.25, 0.5)), None),
    ];
    let (p_in, silent) = (vec![samples[0]; 2048], vec![T::ZERO; 2048]);
    for (slot, knob) in slots {
        let mut fx = slot.prepare(RATE, RATE, &region).expect("prep");
        if let Some(value) = knob {
            set(fx.as_mut(), 0, value);
            fx.reset();
        }
        let [mut l, mut r, mut a, mut b] = std::array::from_fn(|_| silent.clone());
        fx.process([&p_in, &silent], [&mut l, &mut r]);
        assert!(l != silent && l != p_in);
        fx.reset();
        for range in [0..1, 1..129, 129..2048] {
            fx.process(
                [&p_in[range.clone()], &silent[range.clone()]],
                [&mut a[range.clone()], &mut b[range]],
            );
        }
        assert_eq!([a, b], [l, r]);
    }
    let [input, transition] = [FRAMES / 2, FADE / 2].map(|n| samples.repeat(n));
    let slot = || typed::<T, _>(GraphicEqConfig::default());
    let prepare = || prep::<T, _>(GraphicEqConfig::default(), RATE, FAST);
    let mut switch = Switch::new(slot())
        .prepare(RATE, FAST, &region)
        .expect("prep");
    let enabled = switch.parameters().len() - 1;
    let mut master = MasterSlot::<TestPools, Sample<T>>::new(MasterFx::Tone)
        .offer(MasterFx::Tone, typed(ToneConfig::default()))
        .offer(MasterFx::Sub, typed(SubMonoConfig::default()))
        .offer(MasterFx::Glue, typed(GlueCompressorConfig::default()))
        .offer(MasterFx::Drive, typed(SaturatorConfig::default()))
        .prepare(RATE, FAST, &region)
        .expect("prep");
    for (effect, gain, on, target) in [(&mut switch, 0, enabled, 12.0), (&mut master, 4, 1, 1.5)] {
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
    let gain = T::coefficient(10.0_f64.powf(12.0 / 20.0)).expect("gain");
    for ((&dry, &wet), &out) in input.iter().zip(&mid).zip(&chained) {
        let reference = T::weighted(&[dry], &[gain]).expect("weighted");
        assert_eq!(wet, reference);
        assert_eq!(out, T::weighted(&[reference], &[gain]).expect("weighted"));
    }
    if T::DOMAIN != SampleDomain::Float || T::BIT_DEPTH != 64 {
        let packed: Sample<T> = T::output(mid[0], Store::Saturating).expect("output");
        let narrowed = T::input(packed).expect("input");
        let ref_out = T::weighted(&[narrowed], &[gain]).expect("weighted");
        assert_ne!(chained[0], ref_out);
    }
    let mut sat = prep::<T, _>(sat_max, RATE, FAST);
    let mut lim = prep::<T, _>(lim_cfg(0.25, 0.0), RATE, FAST);
    let shaped = render(sat.as_mut(), &chained);
    let limited = render(lim.as_mut(), &shaped);
    assert!(shaped != chained && limited != shaped);
    let [mut k, mut e] = [prepare(), prepare()];
    for effect in [&mut k, &mut e] {
        set(effect.as_mut(), BAND, 12.0);
        let _ = render(effect.as_mut(), &input);
    }
    for (idx, val) in [(BAND, 13.0), (BAND, f64::NAN), (99, 0.0)] {
        set(e.as_mut(), idx, val);
    }
    assert_eq!(render(k.as_mut(), &input), render(e.as_mut(), &input));
    k.update_sample_rate(FAST);
    e.update_sample_rate(FAST);
    let retuned = render(e.as_mut(), &input);
    assert_eq!(retuned, render(k.as_mut(), &input));
    assert!(retuned != input && retuned != vec![T::ZERO; FRAMES]);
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
fn filter_and_delay_tails() {
    let mut fx = prep::<f64, _>(GraphicEqConfig::default(), RATE, RATE);
    set(fx.as_mut(), 0, 12.0);
    fx.reset();
    let dry = [0.25, f64::MAX, 0.25];
    let whole = render(fx.as_mut(), &dry);
    fx.reset();
    assert_eq!(whole, dry.map(|x| render(fx.as_mut(), &[x])[0]));
    assert!(whole[0] > 0.25 && whole[1] == 0.0 && whole[2] == whole[0]);
    let prepare = |settings: FilterSettings, rate| {
        let mut fx = prep::<i8, _>(settings, rate, rate);
        set(fx.as_mut(), 0, -1.0);
        fx.reset();
        fx
    };
    let mut low = prepare(FilterSettings::default(), FAST);
    let _ = render(low.as_mut(), &[127 << 16; 5]);
    let out = render(low.as_mut(), &[0; 1024]);
    assert!(out.iter().any(|&x| x > 1 << 15));
    let cutoff = 48_000.0 * 0.1_f64.atan() / std::f64::consts::PI;
    let settings = FilterSettings::builder()
        .low_extreme(Cutoff::checked(cutoff).expect("cutoff"))
        .q(Q::MIN)
        .build()
        .expect("filter");
    let mut damped = prepare(settings, RATE);
    let _ = render(damped.as_mut(), &[2010, -10]);
    let _ = render(damped.as_mut(), &[0; FRAMES]);
    assert!(damped.tail_exhausted());
    set(damped.as_mut(), 0, 0.5);
    damped.reset();
    set(damped.as_mut(), 0, 0.5_f64.next_up());
    assert!(render(damped.as_mut(), &[0]) == [0] && damped.tail_exhausted());
    let rate = NonZeroU32::new(8000).expect("rate");
    let mut cycle = prep::<i8, _>(delay(2.0, 2, 0.95, 2000.0), rate, rate);
    assert_eq!(render(cycle.as_mut(), &[7, -7, 6, -2])[2], 7);
    let _ = render(cycle.as_mut(), &[0; FRAMES]);
    assert!(cycle.tail_exhausted() && render(cycle.as_mut(), &[0; FRAMES]) == [0; FRAMES]);
    let mut fx = prep::<i8, _>(delay(1.0, 1, 1.0 / 1024.0, 20.0), RATE, RATE);
    assert_eq!(render(fx.as_mut(), &[65536, 0]), [0, 65536]);
    set(fx.as_mut(), 1, 0.25);
    assert!(render(fx.as_mut(), &[0; 8192])[0] == 64 && fx.tail_exhausted());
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
    let slot = typed::<f64, _>(delay(1.0, 1, 0.0, 4000.0));
    let mut bypass = Switch::new(slot)
        .prepare(rate, rate, &pools())
        .expect("prep");
    let mut echo = slot.prepare(rate, rate, &pools()).expect("prep");
    let dry = [f64::MAX, 0.0, -0.0, 1.0_f64.next_up(), 0.0];
    assert_eq!(bits(&render(bypass.as_mut(), &dry)), bits(&dry));
    assert_eq!(bits(&render(echo.as_mut(), &dry)[1..]), bits(&dry[..4]));
    let _ = render(echo.as_mut(), &[-0.0; FRAMES]);
    assert!(echo.tail_exhausted());
}

#[kithara::test]
fn delay_fades_retunes_and_fractional_echoes() {
    let slot = typed::<i64, _>(delay(2.0, 8, 0.0, 100.0));
    let mut integer = Switch::new(slot)
        .prepare(RATE, FAST, &pools())
        .expect("prep");
    let dry = [i64_in(i64::MAX - 1), i64_in(i64::MAX)];
    assert_eq!(render(integer.as_mut(), &dry), dry);
    let mut echo = slot.prepare(RATE, FAST, &pools()).expect("prep");
    assert!(render(echo.as_mut(), &dry) == [0; 2] && !echo.tail_exhausted());
    set(echo.as_mut(), 0, 9.0);
    echo.update_sample_rate(FAST);
    assert_eq!(render(echo.as_mut(), &[0; 2]), dry);
    let mut fx = prep::<f64, _>(delay(1.0, 2, 0.0, 100.0), RATE, RATE);
    set(fx.as_mut(), 0, 2.0);
    let _ = render(fx.as_mut(), &[0.0; 957]);
    assert_eq!(render(fx.as_mut(), &[1.0, f64::MAX, 0.0])[2], 1.0);
    let mut rt = prep::<f64, _>(delay(1.0, 2, 0.0, 100.0), RATE, FAST);
    set(rt.as_mut(), 0, 2.0);
    let _ = render(rt.as_mut(), &[0.0; 478]);
    let _ = render(rt.as_mut(), &[1.0, 0.0]);
    rt.update_sample_rate(FAST);
    assert!((render(rt.as_mut(), &[0.0])[0] - 0.5).abs() < 0.01);
    let sw_slot = typed::<f64, _>(delay(4.0, 8, 0.5, 100.0));
    let mut sw = Switch::new(sw_slot)
        .prepare(RATE, RATE, &pools())
        .expect("prep");
    set(sw.as_mut(), 3, 1.0);
    sw.reset();
    sw.process([&[1.0], &[0.0]], [&mut [0.0], &mut [0.0]]);
    set(sw.as_mut(), 3, 0.0);
    let [mut left, mut right] = [[0.0; FADE - 1]; 2];
    sw.process([&[0.0; FADE - 1]; 2], [&mut left, &mut right]);
    assert!((left[3] - (1.0 - 4.0 / 240.0)).abs() < 1e-14);
    assert!(left[7] > 0.4 && left[7] < 0.5 && right == [0.0; FADE - 1] && !sw.tail_exhausted());
    assert!(render(sw.as_mut(), &[0.0]) == [0.0] && sw.tail_exhausted());
    let prepare = |time| {
        let mut fx = prep::<i64, _>(delay(1.0, 4, 0.0, 100.0), RATE, RATE);
        set(fx.as_mut(), 0, time);
        fx.reset();
        fx
    };
    let (sample, mut send) = (i64_in(1), prepare(3.0));
    let f_dry = [sample, 0, 0, 0, 0, 0];
    let mid = render(prepare(1.5).as_mut(), &f_dry);
    let wet = render(prepare(1.5).as_mut(), &mid);
    let mut parallel = render(send.as_mut(), &f_dry[..1]);
    assert!(!send.tail_exhausted());
    parallel.extend(render(send.as_mut(), &f_dry[1..]));
    assert_eq!(wet, [0, 0, sample / 4, sample / 2, sample / 4, 0]);
    assert_eq!(parallel, [0, 0, 0, sample, 0, 0]);
    let gains = [1.0, 0.5, 0.5].map(|g| i64::coefficient(g).expect("gain"));
    let result: [i64; 6] = std::array::from_fn(|i| {
        let m = i64::weighted(&[f_dry[i], wet[i], parallel[i]], &gains).expect("weighted");
        i64::output::<FullScale>(m, Store::Checked)
            .expect("output")
            .get()
    });
    assert_eq!(result, [1, 0, 0, 1, 0, 0]);
    let big = typed::<i64, _>(delay(512.0, 512, 0.0, 100.0));
    let err = big.prepare(RATE, RATE, &pools_with_budget(64));
    assert!(matches!(err, Err(FxPrepareError::Pool(_))));
    let mut master = MasterSlot::new(MasterFx::Tone)
        .offer(MasterFx::Tone, big)
        .offer(MasterFx::Sub, big)
        .prepare(RATE, RATE, &pools())
        .expect("prep");
    set(master.as_mut(), 1, 1.0);
    master.reset();
    set(master.as_mut(), 0, 2.0);
    assert_eq!(render(master.as_mut(), &[1_i128 << 78; FADE]), [0; FADE]);
}

#[kithara::test]
fn phaser_eq_sub_mono_saturator_and_spectral() {
    let p_cfg = PhaserConfig::builder()
        .center(Center::MIN)
        .depth(Depth::MIN)
        .feedback(PhaserFeedback::MIN)
        .build();
    let mut phaser = prep::<i8, _>(p_cfg, RATE, RATE);
    let mut eq = prep::<i8, _>(GraphicEqConfig::default(), RATE, FAST);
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
    eq.update_sample_rate(NonZeroU32::new(64_000).expect("rate"));
    set(eq.as_mut(), BAND, 0.0);
    set(eq.as_mut(), 10, 12.0);
    eq.reset();
    let _ = render(eq.as_mut(), &[24_000, 0]);
    eq.update_sample_rate(NonZeroU32::new(32_001).expect("rate"));
    let _ = render(eq.as_mut(), &[0; FRAMES]);
    assert!(eq.tail_exhausted());
    let mut sub = prep::<f64, _>(SubMonoConfig::default(), FAST, FAST);
    let _ = render(sub.as_mut(), &[1.0]);
    let _ = render(sub.as_mut(), &[0.0; 2000]);
    sub.update_sample_rate(NonZeroU32::new(8000).expect("rate"));
    let tail = render(sub.as_mut(), &[0.0; FRAMES]);
    assert!(!sub.tail_exhausted() && tail.iter().any(|&v| v != 0.0));
    let _ = render(sub.as_mut(), &[0.0; 4000]);
    assert!(sub.tail_exhausted());
    let s_cfg = SaturatorConfig::builder().drive(Drive::MIN).build();
    let mut i64_fx = prep::<i64, _>(s_cfg, RATE, FAST);
    let dry = [i64_in(i64::MAX - 1), i64_in(i64::MAX)];
    assert_eq!(render(i64_fx.as_mut(), &dry), dry);
    let mut f64_fx = prep::<f64, _>(s_cfg, RATE, FAST);
    let fdry = [f64::MAX, 0.0, -0.0, 1.0_f64.next_up()];
    assert_eq!(bits(&render(f64_fx.as_mut(), &fdry)), bits(&fdry));
    set(f64_fx.as_mut(), 0, 1.0);
    let wet = render(f64_fx.as_mut(), &[0.5, f64::NAN, f64::INFINITY, -0.5]);
    assert!(wet.iter().all(|v| v.is_finite()) && !f64_fx.tail_exhausted());
    f64_fx.update_sample_rate(FAST);
    set(f64_fx.as_mut(), 0, 0.0);
    let _ = render(f64_fx.as_mut(), &[0.0; 8192]);
    assert!(f64_fx.tail_exhausted());
    let (rate, longest) = (NonZeroU32::new(8_000).expect("rate"), Longest::MIN);
    for len in [64, 48, 80, 240] {
        let cfg = SpectralDelayConfig::builder()
            .fft_len(FftLen::new(len).expect("fft_len"))
            .max_delay(longest)
            .longest(longest)
            .build()
            .expect("spectral");
        let mut fx = prep::<f64, _>(cfg, rate, rate);
        let input: Vec<f64> = (0..len * 3)
            .map(|i| (f64::from(u32::try_from(i).expect("idx")) * 0.13).sin() * 0.4)
            .collect();
        let out = render(fx.as_mut(), &input);
        assert!(out[..len].iter().all(|&v| v == 0.0));
        for i in len..len * 2 {
            assert!((out[i + len] - input[i]).abs() < 1e-10, "len={len} i={i}");
        }
        let _ = render(fx.as_mut(), &input[..len / 4 + 3]);
        fx.reset();
        assert!(fx.tail_exhausted());
        let mut fresh = prep::<f64, _>(cfg, rate, rate);
        let (after, clean) = (render(fx.as_mut(), &input), render(fresh.as_mut(), &input));
        assert_eq!(bits(&after), bits(&clean));
    }
    let refused =
        typed::<i64, _>(SpectralDelayConfig::default()).prepare(RATE, RATE, &pools_with_budget(64));
    assert!(matches!(refused, Err(FxPrepareError::Pool(_))));
}

#[kithara::test]
fn typed_limiter_and_stereo_eq() {
    let (cfg, stereo) = (lim_cfg(0.5, 0.5), NonZeroUsize::new(2).expect("stereo"));
    let f64_new = |c| TypedLimiter::<f64>::try_new(RATE, FAST, stereo, c, &pools()).expect("lim");
    let mut lim = TypedLimiter::<i64>::try_new(RATE, FAST, stereo, cfg, &pools()).expect("lim");
    assert_eq!(lim.latency(), 24);
    let (mut f64_lim, mut zero) = (f64_new(cfg), f64_new(LimiterConfig::default()));
    let (dry, [mut l, mut r]) = ([0.1, -0.0, 0.2, 0.0], [[0.0; 28]; 2]);
    l[..4].copy_from_slice(&dry);
    r[..4].copy_from_slice(&dry);
    f64_lim.set_enabled(false);
    f64_lim.reset();
    f64_lim.process_planar(&mut [&mut l, &mut r], []);
    assert_eq!(bits(&l[24..]), bits(&dry));
    let [mut zl, mut zr] = [dry, dry];
    zero.process_planar(&mut [&mut zl, &mut zr], []);
    assert_eq!(bits(&zl), bits(&dry));
    assert!(matches!(zero.take_lowest_gain(), LowestGain::Continued(g) if g == 1.0));
    let i_dry = [i64_in(i64::MAX / 4 * 3), i64_in(i64::MAX / 4 * 3 - 1)];
    let [mut il, mut ir] = [vec![0_i128; 40], vec![0_i128; 40]];
    il[..2].copy_from_slice(&i_dry);
    ir[..2].copy_from_slice(&i_dry);
    let ctrl = [LimiterControls {
        from: 0,
        ceiling: Ceiling::try_from(0.25).expect("ceiling"),
        enabled: true,
    }];
    lim.process_planar(&mut [&mut il, &mut ir], ctrl);
    assert!(il[24].abs() < i_dry[0].abs());
    assert!(matches!(lim.take_lowest_gain(), LowestGain::Continued(g) if g < 1.0));
    lim.retune(FAST).expect("retune");
    assert_eq!(lim.latency(), 48);
    let err = TypedLimiter::<i64>::try_new(RATE, FAST, stereo, cfg, &pools_with_budget(16));
    assert!(matches!(err, Err(kithara_effects::LimiterError::Pool(_))));
    let mut mono =
        TypedLimiter::<f64>::try_new(RATE, FAST, NonZeroUsize::MIN, cfg, &pools()).expect("lim");
    let ([mut ml, mut mr], mut imp28) = ([[1.0; 28]; 2], [0.0; 28]);
    imp28[0] = 1.0;
    mono.process([&[0.0; 28], &imp28], [&mut ml, &mut mr]);
    assert!(ml == [0.0; 28] && mr == [0.0; 28] && mono.tail_exhausted());
    let run_split = |c, data: &[f64], cuts: &[usize]| {
        let mut fx = f64_new(c);
        let (mut l, mut r) = (data.to_vec(), data.to_vec());
        let mut pos = 0;
        for &end in cuts.iter().chain(&[data.len()]) {
            fx.process_planar(&mut [&mut l[pos..end], &mut r[pos..end]], []);
            pos = end;
        }
        l
    };
    let (mut imp, z_cfg) = ([0.0; 17], lim_cfg(0.5, 0.0));
    imp[0] = 1.0;
    let (iw, is) = (run_split(z_cfg, &imp, &[]), run_split(z_cfg, &imp, &[1]));
    assert!(bits(&is) == bits(&iw) && (iw[0] - 0.5).abs() < 1e-12);
    let alt = [0.9, -0.9].repeat(32);
    let (aw, a_split) = (run_split(cfg, &alt, &[]), run_split(cfg, &alt, &[1, 7]));
    assert_eq!(bits(&a_split), bits(&aw));
    let s = std::f64::consts::FRAC_1_SQRT_2;
    let qtr = [s, s, -s, -s].repeat(16);
    let (qw, qs) = (run_split(cfg, &qtr, &[]), run_split(cfg, &qtr, &[1, 7]));
    assert!(bits(&qs) == bits(&qw) && qw[36..56].iter().all(|v| v.abs() < 0.40));
    let config = EqConfig::builder(pools()).build();
    let bands = generate_log_spaced_bands(3);
    let make = || Box::new(TypedIsolatorEq::<i64>::try_new(&config, &bands, RATE).expect("eq"));
    let mut eq = TypedStereoEq::with_layout(&config, RATE, make());
    let dry = [i64_in(i64::MAX - 1), i64_in(i64::MAX)];
    let [mut l, mut r] = [dry, dry];
    eq.process(&mut l, &mut r);
    assert_eq!(l, dry);
    for b in 0..3 {
        eq.set_kill(b, true);
    }
    let [mut sl, mut sr] = [vec![dry[0]; 8192], vec![dry[1]; 8192]];
    eq.process(&mut sl, &mut sr);
    assert_eq!(sl[8191], 0);
    let _ = eq.take_layout(make());
    eq.set_gain(0, GainDb::MAX);
    let [mut xl, mut xr] = [vec![dry[0] / 4; 2048], vec![dry[1] / 4; 2048]];
    eq.process(&mut xl, &mut xr);
    assert_ne!(xl[2047], dry[0] / 4);
    eq.update_sample_rate(FAST);
    eq.reset_gains();
    let f64_eq = |c: &_| Box::new(TypedIsolatorEq::<f64>::try_new(c, &bands, RATE).expect("eq"));
    let mut feq = TypedStereoEq::with_layout(&config, RATE, f64_eq(&config));
    let step = std::f64::consts::TAU * 250.0 / f64::from(RATE.get());
    let tone: Vec<f64> = (0..2112_u32)
        .map(|i| (f64::from(i) * step).sin() * 0.2)
        .collect();
    let (mut fl, mut fr) = (tone.clone(), tone.clone());
    feq.process(&mut fl[..64], &mut fr[..64]);
    assert_eq!(bits(&fl[..64]), bits(&tone[..64]));
    feq.set_gain(0, GainDb::MAX);
    feq.process(&mut fl[64..1088], &mut fr[64..1088]);
    feq.set_gain(0, GainDb::DEFAULT);
    feq.process(&mut fl[1088..], &mut fr[1088..]);
    assert!(fl.windows(2).all(|w| (w[1] - w[0]).abs() < 0.05));
    assert_eq!(bits(&fl[2096..]), bits(&tone[2096..]));
    let [mut ew, mut es] = std::array::from_fn(|_| {
        let mut e = TypedStereoEq::with_layout(&config, RATE, f64_eq(&config));
        let _ = e.take_layout(f64_eq(&config));
        e.process(&mut vec![0.2; 100], &mut vec![0.2; 100]);
        let _ = e.take_layout(f64_eq(&config));
        e.set_gain(0, GainDb::MAX);
        e
    });
    let [mut wl, mut wr, mut sl, mut sr] = std::array::from_fn(|_| vec![0.2; 1024]);
    ew.process(&mut wl, &mut wr);
    for r in [0..1, 1..400, 400..1024] {
        es.process(&mut sl[r.clone()], &mut sr[r]);
    }
    assert_eq!(bits(&wl), bits(&sl));
    let sm = kithara_dsp::param::SmootherConfig {
        smooth_seconds: 1.0,
        settle_ratio: 0.01,
    };
    let long = EqConfig::builder(pools()).smoothing(sm).build();
    let mut leq = TypedStereoEq::with_layout(&long, RATE, f64_eq(&long));
    leq.update_sample_rate(FAST);
    assert!(leq.is_tail_exhausted());
    leq.update_sample_rate(RATE);
    let _ = leq.take_layout(f64_eq(&long));
    let (mut a, mut b) = (vec![0.0; 47_999], vec![0.0; 47_999]);
    leq.process(&mut a[..24_000], &mut b[..24_000]);
    leq.update_sample_rate(FAST);
    leq.process(&mut a, &mut b);
    assert!(!leq.is_tail_exhausted());
    leq.process(&mut a[..1], &mut b[..1]);
    assert!(leq.is_tail_exhausted());
}
