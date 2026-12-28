#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::num::{NonZeroU32, NonZeroUsize};

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use kithara_dsp::spectrum::FftLen;
use kithara_effects::{
    Ceiling, DeckEffect, FxChoices, FxParamChange, FxSlot, GainDb, LimiterConfig, LimiterControls,
    LookaheadMs, MasterFx, MasterSlot, PeakLimiter, Switch, TypedLimiter, TypedSlot,
    chorus::{BaseDelay, Chorus, ChorusConfig, Depth, Rate, StereoPhase},
    delay::Feedback,
    eq::{EqConfig, EqLayout, StereoEq, TypedIsolatorEq, TypedStereoEq, generate_log_spaced_bands},
    glue_compressor::{Amount, GlueCompressor, GlueCompressorConfig, GlueCompressorParam},
    graphic_eq::GraphicEqConfig,
    phaser::{self, Phaser, PhaserConfig},
    reverb::{Decay, Reverb, ReverbConfig, Width},
    saturator::{Drive, Saturator, SaturatorConfig},
    spectral::{Longest, SpectralDelay, SpectralDelayConfig, Tilt},
    sub_mono::{Frequency, SubMono, SubMonoConfig},
    tone::ToneConfig,
};
use kithara_test_utils::{bufpool::pools, kithara};

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

/// Processes silent stereo sizes inside the allocation guard, then requires positive zero.
fn exercise_silent_sizes(
    silence: &[f32; 4096],
    left: &mut [f32; 4096],
    right: &mut [f32; 4096],
    mut process: impl FnMut([&[f32]; 2], [&mut [f32]; 2]),
) {
    const FRAMES: [usize; 5] = [0, 1, 17, 513, 4096];
    assert_no_alloc(|| {
        for frames in FRAMES {
            process(
                [&silence[..frames], &silence[..frames]],
                [&mut left[..frames], &mut right[..frames]],
            );
        }
    });
    assert!(
        left.iter()
            .chain(right.iter())
            .all(|sample| sample.to_bits() == 0)
    );
}

#[kithara::test(native)]
fn reverb_process_reset_and_tail_retirement_never_allocate() {
    let config = ReverbConfig::builder()
        .decay(Decay::MIN)
        .width(Width::checked(0.37).unwrap())
        .build();
    let mut reverb = Reverb::new(
        NonZeroU32::new(8000).unwrap(),
        NonZeroU32::new(96_000).unwrap(),
        config,
        &pools(),
    )
    .unwrap();
    let silence = [0.0_f32; 4096];
    let mut left = [0.0_f32; 4096];
    let mut right = left;
    assert_no_alloc(|| {
        for rate in [48_000, 96_000, 1, 8000] {
            reverb.retune(NonZeroU32::new(rate).unwrap()).unwrap();
        }
        for (index, value) in [
            (0, f64::from(Decay::MAX)),
            (1, f64::from(kithara_effects::reverb::Damping::MAX)),
            (2, f64::from(Width::MIN)),
            (0, f64::from(Decay::MIN)),
        ] {
            reverb.set(FxParamChange { index, value }).unwrap();
        }
        reverb
            .process([&[1.0], &[-0.5]], [&mut left[..1], &mut right[..1]])
            .unwrap();
        reverb
            .set(FxParamChange {
                index: 0,
                value: f64::from(Decay::MAX),
            })
            .unwrap();
        reverb
            .set(FxParamChange {
                index: 0,
                value: f64::from(Decay::MIN),
            })
            .unwrap();
        reverb
            .process([&silence, &silence], [&mut left, &mut right])
            .unwrap();
        assert!(reverb.tail_exhausted());
        reverb.reset();
    });
    exercise_silent_sizes(&silence, &mut left, &mut right, |input, wet| {
        reverb.process(input, wet).unwrap();
    });
}

#[kithara::test(native)]
fn chorus_process_set_retune_reset_and_tail_retirement_never_allocate() {
    let mut chorus = Chorus::new(
        NonZeroU32::new(44_100).unwrap(),
        NonZeroU32::new(96_000).unwrap(),
        ChorusConfig::default(),
        &pools(),
    )
    .unwrap();
    let active_in = [0.25_f32; 513];
    let silence = [0.0_f32; 4096];
    let mut left = [0.0_f32; 4096];
    let mut right = left;
    assert_no_alloc(|| {
        for rate in [48_000, 96_000, 1, 44_100] {
            chorus.retune(NonZeroU32::new(rate).unwrap()).unwrap();
        }
        for (index, value) in [
            (0, f64::from(BaseDelay::MAX)),
            (1, f64::from(Rate::MAX)),
            (2, f64::from(Depth::MAX)),
            (3, f64::from(StereoPhase::MAX)),
            (0, f64::from(BaseDelay::MIN)),
            (2, f64::from(Depth::MIN)),
        ] {
            chorus.set(FxParamChange { index, value }).unwrap();
        }
        chorus
            .process(
                [&active_in, &active_in],
                [&mut left[..513], &mut right[..513]],
            )
            .unwrap();
        chorus
            .set(FxParamChange {
                index: 0,
                value: f64::from(BaseDelay::MAX),
            })
            .unwrap();
        chorus
            .process(
                [&active_in, &active_in],
                [&mut left[..513], &mut right[..513]],
            )
            .unwrap();
        chorus.retune(NonZeroU32::new(48_000).unwrap()).unwrap();
        chorus
            .process([&silence, &silence], [&mut left, &mut right])
            .unwrap();
        assert!(chorus.tail_exhausted());
        chorus.reset();
    });
    exercise_silent_sizes(&silence, &mut left, &mut right, |input, wet| {
        chorus.process(input, wet).unwrap();
    });
}

#[kithara::test(native)]
fn phaser_process_set_retune_reset_and_tail_retirement_never_allocate() {
    let mut phaser = Phaser::new(
        NonZeroU32::new(44_100).unwrap(),
        NonZeroU32::new(96_000).unwrap(),
        PhaserConfig::default(),
    )
    .unwrap();
    let active_in = [0.25_f32; 513];
    let silence = [0.0_f32; 4096];
    let mut left = [0.0_f32; 4096];
    let mut right = left;
    assert_no_alloc(|| {
        for rate in [48_000, 96_000, 1, 44_100] {
            phaser.retune(NonZeroU32::new(rate).unwrap()).unwrap();
        }
        for (index, value) in [
            (0, f64::from(phaser::Rate::MAX)),
            (1, f64::from(phaser::Depth::MAX)),
            (2, f64::from(phaser::Center::MAX)),
            (3, f64::from(phaser::PhaserFeedback::MIN)),
        ] {
            phaser.set(FxParamChange { index, value }).unwrap();
        }
        phaser
            .process(
                [&active_in, &active_in],
                [&mut left[..513], &mut right[..513]],
            )
            .unwrap();
        phaser.retune(NonZeroU32::new(48_000).unwrap()).unwrap();
        while !phaser.tail_exhausted() {
            phaser
                .process([&silence, &silence], [&mut left, &mut right])
                .unwrap();
        }
        phaser.reset();
    });
    exercise_silent_sizes(&silence, &mut left, &mut right, |input, wet| {
        phaser.process(input, wet).unwrap();
    });
}

#[kithara::test(native)]
fn sub_mono_process_set_retune_reset_and_tail_retirement_never_allocate() {
    let mut sub_mono = SubMono::new(
        NonZeroU32::new(44_100).unwrap(),
        NonZeroU32::new(96_000).unwrap(),
        SubMonoConfig::default(),
    )
    .unwrap();
    let active_left = [0.25_f32; 513];
    let active_right = [-0.25_f32; 513];
    let silence = [0.0_f32; 4096];
    let mut left = [0.0_f32; 4096];
    let mut right = left;
    assert_no_alloc(|| {
        for rate in [48_000, 96_000, 1, 44_100] {
            sub_mono.retune(NonZeroU32::new(rate).unwrap()).unwrap();
        }
        for value in [Frequency::MIN, Frequency::DEFAULT, Frequency::MAX] {
            sub_mono
                .set(FxParamChange {
                    index: 0,
                    value: f64::from(value),
                })
                .unwrap();
        }
        sub_mono
            .process(
                [&active_left, &active_right],
                [&mut left[..513], &mut right[..513]],
            )
            .unwrap();
        sub_mono
            .set(FxParamChange {
                index: 0,
                value: f64::from(Frequency::MIN),
            })
            .unwrap();
        sub_mono.retune(NonZeroU32::new(48_000).unwrap()).unwrap();
        while !sub_mono.tail_exhausted() {
            sub_mono
                .process([&silence, &silence], [&mut left, &mut right])
                .unwrap();
        }
        sub_mono.reset();
    });
    exercise_silent_sizes(&silence, &mut left, &mut right, |input, wet| {
        sub_mono.process(input, wet).unwrap();
    });
}

#[kithara::test(native)]
fn saturator_process_set_retune_reset_silence_and_tail_retirement_never_allocate() {
    let mut saturator = Saturator::new(
        NonZeroU32::new(44_100).unwrap(),
        NonZeroU32::new(96_000).unwrap(),
        SaturatorConfig::default(),
    )
    .unwrap();
    let active_left = [0.9_f32; 513];
    let active_right = [-0.7_f32; 513];
    let silence = [0.0_f32; 4096];
    let mut left = [0.0_f32; 4096];
    let mut right = left;
    assert_no_alloc(|| {
        for rate in [48_000, 96_000, 1, 44_100] {
            saturator.retune(NonZeroU32::new(rate).unwrap()).unwrap();
        }
        for value in [Drive::MIN, Drive::DEFAULT, Drive::MAX] {
            saturator
                .set(FxParamChange {
                    index: 0,
                    value: f64::from(value),
                })
                .unwrap();
        }
        saturator
            .process(
                [&active_left, &active_right],
                [&mut left[..513], &mut right[..513]],
            )
            .unwrap();
        saturator.retune(NonZeroU32::new(48_000).unwrap()).unwrap();
        assert!(!saturator.tail_exhausted());
        while !saturator.tail_exhausted() {
            saturator
                .process([&silence, &silence], [&mut left, &mut right])
                .unwrap();
        }
        saturator.reset();
        for frames in [0, 1, 17, 513, 4096] {
            saturator
                .process(
                    [&silence[..frames], &silence[..frames]],
                    [&mut left[..frames], &mut right[..frames]],
                )
                .unwrap();
        }
        assert!(saturator.tail_exhausted());
    });
    assert!(
        left.iter()
            .chain(&right)
            .all(|sample| sample.to_bits() == 0)
    );
}

#[kithara::test(native)]
fn limiter_process_retune_and_reset_never_allocate() {
    let mut limiter = PeakLimiter::new(
        NonZeroU32::new(48_000).unwrap(),
        NonZeroU32::new(96_000).unwrap(),
        NonZeroUsize::new(2).unwrap(),
        LimiterConfig::builder()
            .lookahead_ms(LookaheadMs::try_from(5.0).unwrap())
            .build(),
        &pools(),
    )
    .unwrap();
    let mut left = [0.0; 600];
    let mut right = [0.0; 607];
    assert_no_alloc(|| {
        for frames in [600, 1, 0, 7, 255, 256, 257, 1, 0, 600] {
            for amplitude in [0.1, 2.0, 0.98, 0.001, 0.0] {
                left.fill(amplitude);
                right.fill(-amplitude);
                limiter.process_planar(&mut [&mut left[..frames], &mut right[..frames + 7]], []);
            }
            if frames == 0 {
                limiter.reset();
            }
        }
        limiter.reset();
        for rate in [96_000, 44_100, 48_000] {
            limiter.retune(NonZeroU32::new(rate).unwrap()).unwrap();
        }
    });
}

#[kithara::test(native)]
fn limiter_control_changes_and_reports_never_allocate() {
    let mut limiter = PeakLimiter::new(
        NonZeroU32::new(48_000).unwrap(),
        NonZeroU32::new(96_000).unwrap(),
        NonZeroUsize::new(2).unwrap(),
        LimiterConfig::builder()
            .lookahead_ms(LookaheadMs::try_from(5.0).unwrap())
            .build(),
        &pools(),
    )
    .unwrap();
    let mut left = [0.0; 600];
    let mut right = [0.0; 600];
    assert_no_alloc(|| {
        for (step, ceiling) in [Ceiling::MIN, Ceiling::MAX, Ceiling::DEFAULT, Ceiling::MIN]
            .into_iter()
            .enumerate()
        {
            for frames in [600, 1, 0, 7, 255, 256, 257] {
                left.fill(2.0);
                right.fill(-2.0);
                let controls = [0, frames / 3, frames / 2].map(|from| LimiterControls {
                    from,
                    ceiling,
                    enabled: (step + from) % 2 == 1,
                });
                limiter.process_planar(&mut [&mut left[..frames], &mut right[..frames]], controls);
                let _ = limiter.take_lowest_gain();
            }
        }
        limiter.reset();
        limiter.retune(NonZeroU32::new(96_000).unwrap()).unwrap();
        let _ = limiter.take_lowest_gain();
    });
}

#[kithara::test(native)]
fn eq_stereo_process_retune_gain_moves_and_layout_swap_never_allocate() {
    const NONFLAT_DB: [f32; 3] = [-12.0, 3.0, -6.0];
    const SENTINEL: f32 = -0.375;

    let rate_48 = NonZeroU32::new(48_000).expect("48 kHz");
    let config = EqConfig::builder(pools()).build();

    let mut three_bands = generate_log_spaced_bands(3);
    for (index, band) in three_bands.iter_mut().enumerate() {
        band.set_gain_db(GainDb::checked(NONFLAT_DB[index % NONFLAT_DB.len()]).expect("3-band db"));
    }
    let mut ten_bands = generate_log_spaced_bands(10);
    for (index, band) in ten_bands.iter_mut().enumerate() {
        band.set_gain_db(
            GainDb::checked(NONFLAT_DB[index % NONFLAT_DB.len()]).expect("10-band db"),
        );
    }

    let initial = Box::new(EqLayout::new(&config, &three_bands, rate_48).expect("initial layout"));
    let pending_ten =
        Box::new(EqLayout::new(&config, &ten_bands, rate_48).expect("ten-band layout"));
    let pending_three =
        Box::new(EqLayout::new(&config, &three_bands, rate_48).expect("replacement 3-band"));
    let mut eq = StereoEq::with_layout(&config, rate_48, initial);

    let mut retired: [Option<Box<EqLayout>>; 4] = [None, None, None, None];
    let mut left = [0.25_f32; 512];
    let mut right = [-0.125_f32; 515];
    right[512..].fill(SENTINEL);
    let gain_curve_band0 = vec![-6.0_f64; 512];
    let gain_curve_band1 = vec![3.0_f64; 512];
    let gain_curve_band2 = vec![-12.0_f64; 512];

    let mut pending_slots = [Some(pending_ten), Some(pending_three)];

    assert_no_alloc(|| {
        for frames in [0, 1, 7, 127, 255, 256, 257, 512] {
            left[..frames].fill(0.25);
            right[..frames].fill(-0.125);
            eq.process(&mut left[..frames], &mut right[..frames + 3]);
        }

        eq.set_gain(0, GainDb::MAX);
        eq.set_kill(1, true);
        eq.process(&mut left[..256], &mut right[..259]);
        eq.set_kill(1, false);

        let explicit_64 = [
            &gain_curve_band0[..64],
            &gain_curve_band1[..64],
            &gain_curve_band2[..64],
        ];
        eq.advance_gains(&explicit_64, 64)
            .expect("explicit advance within block");
        let explicit = [&gain_curve_band0, &gain_curve_band1, &gain_curve_band2];
        eq.process_with_gains(&mut left[..512], &mut right[..515], &explicit)
            .expect("explicit per-frame EQ");

        retired[0] = eq.take_layout(pending_slots[0].take().expect("10-band layout"));
        for _ in 0..8 {
            eq.process(&mut left[..512], &mut right[..515]);
        }
        retired[1] = eq.take_layout(pending_slots[1].take().expect("3-band layout"));
        for _ in 0..8 {
            eq.process(&mut left[..512], &mut right[..515]);
        }

        for rate_hz in [44_100, 48_000, 96_000, 44_100] {
            let rate = NonZeroU32::new(rate_hz).expect("valid stream rate");
            eq.update_sample_rate(rate);
            eq.process(&mut left[..128], &mut right[..131]);
        }

        eq.reset_gains();
        eq.process(&mut left[..256], &mut right[..259]);
    });

    drop(retired);
    assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
    assert_eq!(&right[512..], &[SENTINEL; 3]);
}

#[kithara::test(native)]
fn glue_compressor_process_controls_reset_tail_and_retune_never_allocate() {
    let mut effect = GlueCompressor::new(
        NonZeroU32::new(48_000).unwrap(),
        NonZeroU32::new(96_000).unwrap(),
        GlueCompressorConfig::default(),
    )
    .unwrap();
    let input = [0.75; 4096];
    let silence = [0.0; 4096];
    let mut left = [0.0; 4096];
    let mut right = [0.0; 4096];
    assert_no_alloc(|| {
        for hz in [44_100, 48_000, 96_000, 1] {
            DeckEffect::update_sample_rate(&mut effect, NonZeroU32::new(hz).unwrap());
            for amount in [0.0, 1.0, 0.3] {
                DeckEffect::set(
                    &mut effect,
                    FxParamChange {
                        index: GlueCompressorParam::Amount as usize,
                        value: amount,
                    },
                );
                for frames in [0, 1, 37, 513, 4096] {
                    DeckEffect::process(
                        &mut effect,
                        [&input[..frames], &input[..frames]],
                        [&mut left[..frames], &mut right[..frames]],
                    );
                    if amount == 1.0 && frames == 4096 {
                        assert!(!effect.tail_exhausted());
                    }
                }
                DeckEffect::process(&mut effect, [&silence, &silence], [&mut left, &mut right]);
                effect.reset();
                assert!(effect.tail_exhausted());
            }
        }
    });
}

#[kithara::test(native)]
fn graphic_eq_switch_recall_glide_retune_and_reenable_never_allocate() {
    const ENABLED: usize = 11;
    let mut eq = Switch::new(GraphicEqConfig::default())
        .prepare(
            NonZeroU32::new(48_000).unwrap(),
            NonZeroU32::new(384_000).unwrap(),
            &pools(),
        )
        .unwrap();
    let active = [0.25_f32; 513];
    let silence = [0.0_f32; 4096];
    let mut left = [0.0_f32; 4096];
    let mut right = left;
    assert_no_alloc(|| {
        eq.set(FxParamChange {
            index: ENABLED,
            value: 1.0,
        });
        eq.process([&active, &active], [&mut left[..513], &mut right[..513]]);
        for index in 0..ENABLED {
            eq.set(FxParamChange { index, value: 12.0 });
        }
        for frames in [1, 7, 16, 17, 64, 513] {
            eq.process(
                [&active[..frames], &active[..frames]],
                [&mut left[..frames], &mut right[..frames]],
            );
        }
        for rate in [44_100, 384_000, 32_000, 48_000] {
            eq.update_sample_rate(NonZeroU32::new(rate).unwrap());
            eq.set(FxParamChange {
                index: 1,
                value: -12.0,
            });
            eq.process([&active, &active], [&mut left[..513], &mut right[..513]]);
        }
        eq.set(FxParamChange {
            index: ENABLED,
            value: 0.0,
        });
        while !eq.tail_exhausted() {
            eq.process([&silence, &silence], [&mut left, &mut right]);
        }
        eq.set(FxParamChange {
            index: ENABLED,
            value: 1.0,
        });
        eq.process([&active, &active], [&mut left[..513], &mut right[..513]]);
    });
    assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
}

#[kithara::test(native)]
fn spectral_delay_process_set_retune_reset_and_tail_retirement_never_allocate() {
    let mut delay = SpectralDelay::new(
        NonZeroU32::new(44_100).unwrap(),
        NonZeroU32::new(96_000).unwrap(),
        SpectralDelayConfig::default(),
        &pools(),
    )
    .unwrap();
    let active_in = [0.25_f32; 513];
    let silence = [0.0_f32; 4096];
    let mut left = [0.0_f32; 4096];
    let mut right = left;
    assert_no_alloc(|| {
        for rate in [48_000, 96_000, 1, 44_100] {
            delay.retune(NonZeroU32::new(rate).unwrap()).unwrap();
        }
        for (index, value) in [
            (0, f64::from(Longest::MAX)),
            (1, f64::from(f32::from(Tilt::MAX))),
            (2, f64::from(f32::from(Feedback::MAX))),
            (0, f64::from(Longest::MIN)),
            (1, f64::from(f32::from(Tilt::MIN))),
            (2, f64::from(f32::from(Feedback::MIN))),
        ] {
            delay.set(FxParamChange { index, value }).unwrap();
            delay
                .process(
                    [&active_in, &active_in],
                    [&mut left[..513], &mut right[..513]],
                )
                .unwrap();
            assert!(
                left[..513]
                    .iter()
                    .chain(&right[..513])
                    .all(|sample| sample.is_finite())
            );
        }
        delay
            .set(FxParamChange {
                index: 0,
                value: f64::from(Longest::MAX),
            })
            .unwrap();
        delay.retune(NonZeroU32::new(48_000).unwrap()).unwrap();
        delay
            .process([&silence, &silence], [&mut left, &mut right])
            .unwrap();
        assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
        while !delay.tail_exhausted() {
            delay
                .process([&silence, &silence], [&mut left, &mut right])
                .unwrap();
            assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
        }
        delay.reset();
        assert!(delay.tail_exhausted());
    });
    exercise_silent_sizes(&silence, &mut left, &mut right, |input, wet| {
        delay.process(input, wet).unwrap();
    });
}

#[kithara::test(native)]
fn master_slot_choices_edits_and_retunes_never_allocate() {
    let rate = |hz| NonZeroU32::new(hz).unwrap();
    let mut slot = MasterSlot::new(MasterFx::Sub)
        .offer(MasterFx::Sub, SubMonoConfig::default())
        .offer(MasterFx::Tone, ToneConfig::default())
        .offer(MasterFx::Glue, GlueCompressorConfig::default())
        .offer(MasterFx::Drive, SaturatorConfig::default())
        .prepare(rate(48_000), rate(192_000), &pools())
        .unwrap();
    let ends: Vec<_> = slot.parameters().iter().map(|p| *p.range().end()).collect();
    let active = [0.25_f32; 513];
    let silence = [0.0_f32; 4096];
    let mut left = [0.0_f32; 4096];
    let mut right = left;
    assert_no_alloc(|| {
        let mut edit = |slot: &mut dyn DeckEffect, index, value, frames: usize| {
            slot.set(FxParamChange { index, value });
            slot.process(
                [&active[..frames], &active[..frames]],
                [&mut left[..frames], &mut right[..frames]],
            );
        };
        for hz in [48_000, 192_000, 44_100] {
            slot.update_sample_rate(rate(hz));
            slot.set_half_beat(0.25);
            edit(&mut *slot, FxChoices::ENABLED, 1.0, 17);
            for (choice, seconds) in [
                (1.0, 0.25),
                (2.0, 0.30),
                (3.0, 0.24),
                (4.0, 0.20),
                (2.0, 0.03),
                (0.0, 30.0),
                (3.0, 0.25),
            ] {
                slot.set_half_beat(seconds);
                edit(&mut *slot, FxChoices::SELECTOR, choice, 100);
                for (index, end) in ends.iter().enumerate().skip(2) {
                    edit(&mut *slot, index, *end, 7);
                }
                slot.set_half_beat(0.30);
                edit(&mut *slot, FxChoices::SELECTOR, choice, 513);
            }
            slot.set_half_beat(0.20);
            edit(&mut *slot, FxChoices::ENABLED, 0.0, 1);
        }
        while !slot.tail_exhausted() {
            slot.process([&silence, &silence], [&mut left, &mut right]);
        }
    });
    assert!(
        left.iter()
            .chain(&right)
            .all(|sample| sample.to_bits() == 0)
    );
}

#[kithara::test(native)]
fn working_phaser_and_glue_keep_prepared_storage() {
    let rate = NonZeroU32::new(48_000).unwrap();
    let max = NonZeroU32::new(96_000).unwrap();
    let slot = TypedSlot::<i64, _>::new(PhaserConfig::default());
    let mut phaser = slot.prepare(rate, max, &pools()).unwrap();
    let config = GlueCompressorConfig::builder().amount(Amount::MAX).build();
    let mut glue = TypedSlot::<i64, _>::new(config)
        .prepare(rate, max, &pools())
        .unwrap();
    let input = [1_i128 << 78; 513];
    let [mut left, mut right, mut a, mut b] = [[0_i128; 513]; 4];
    assert_no_alloc(|| {
        phaser.update_sample_rate(max);
        phaser.process([&input, &input], [&mut left, &mut right]);
        glue.set_half_beat(0.5);
        glue.process([&left, &right], [&mut a, &mut b]);
        glue.set(FxParamChange {
            index: 0,
            value: 0.0,
        });
        glue.reset();
        phaser.reset();
    });
    assert_ne!(left, input);
    assert_ne!(left, [0; 513]);
    assert_ne!(a, left);
    assert_ne!(a, [0; 513]);
    glue.process([&left, &right], [&mut a, &mut b]);
    assert_eq!([a, b], [left, right]);
}

#[kithara::test(native)]
fn working_chorus_preserves_integer_taps_and_sub_mono_filters_side() {
    let rate = NonZeroU32::new(48_000).unwrap();
    let config = ChorusConfig::builder()
        .base_delay(BaseDelay::MIN)
        .depth(Depth::MIN)
        .build();
    let mut chorus = TypedSlot::<i64, _>::new(config)
        .prepare(rate, rate, &pools())
        .unwrap();
    let slot = TypedSlot::<i64, _>::new(SubMonoConfig::default());
    let mut sub = slot.prepare(rate, rate, &pools()).unwrap();
    let mut input = [0_i128; 512];
    input[0] = i128::from(i64::MAX) << 16;
    input[1] = input[0] - (1 << 16);
    let [mut left, mut right, mut a, mut b] = [[0_i128; 512]; 4];
    assert_no_alloc(|| {
        chorus.process([&input, &[0; 512]], [&mut left, &mut right]);
        sub.process([&left, &right], [&mut a, &mut b]);
    });
    assert_eq!(&left[240..242], &input[..2]);
    assert_eq!(right, [0; 512]);
    assert!(chorus.tail_exhausted());
    assert_ne!(a, left);
    assert_ne!(b, right);
    assert!(!sub.tail_exhausted());
}

#[kithara::test(native)]
fn working_reverb_retains_the_impulse_when_retuned() {
    let rate = NonZeroU32::new(44_100).unwrap();
    let max = NonZeroU32::new(48_000).unwrap();
    let slot = TypedSlot::<f64, _>::new(ReverbConfig::default());
    let mut effect = slot.prepare(rate, max, &pools()).unwrap();
    let [mut left, mut right] = [[0.0; 2048]; 2];
    assert_no_alloc(|| {
        effect.process([&[1.0], &[0.0]], [&mut [0.0], &mut [0.0]]);
        effect.update_sample_rate(max);
        effect.set(FxParamChange {
            index: 2,
            value: 0.0,
        });
        effect.process([&[0.0; 2048]; 2], [&mut left, &mut right]);
    });
    assert_eq!(left, right);
    assert!(left.iter().all(|v| v.is_finite()));
    assert!(left.iter().any(|v| v.abs() > 0.0));
    assert!(!effect.tail_exhausted());
    effect.reset();
    assert!(effect.tail_exhausted());
}

fn typed_i64<C>(c: C) -> TypedSlot<i64, C> {
    TypedSlot::new(c)
}

#[kithara::test(native)]
fn typed_saturator_spectral_limiter_and_stereo_eq_never_allocate() {
    let (rate, max, stereo, p) = (
        NonZeroU32::new(48_000).unwrap(),
        NonZeroU32::new(96_000).unwrap(),
        NonZeroUsize::new(2).unwrap(),
        pools(),
    );
    let sat_cfg = SaturatorConfig::builder().drive(Drive::MAX).build();
    let mut sat = typed_i64(sat_cfg).prepare(rate, max, &p).unwrap();
    let spectral = SpectralDelayConfig::builder()
        .fft_len(FftLen::new(64).unwrap())
        .max_delay(Longest::checked(0.01).unwrap())
        .longest(Longest::checked(0.01).unwrap())
        .build()
        .unwrap();
    let mut sd = typed_i64(spectral).prepare(rate, max, &p).unwrap();
    let lim_cfg = LimiterConfig::builder()
        .ceiling(Ceiling::try_from(0.5).unwrap())
        .lookahead_ms(LookaheadMs::try_from(0.5).unwrap())
        .build();
    let mut lim = TypedLimiter::<i64>::try_new(rate, max, stereo, lim_cfg, &p).unwrap();
    let eq_cfg = EqConfig::builder(p.clone()).build();
    let layout =
        TypedIsolatorEq::<i64>::try_new(&eq_cfg, &generate_log_spaced_bands(3), rate).unwrap();
    let mut eq = TypedStereoEq::with_layout(&eq_cfg, rate, Box::new(layout));
    let mut master = MasterSlot::<_, kithara_signal::Sample<i64>>::new(MasterFx::Sub)
        .offer(MasterFx::Sub, typed_i64(SubMonoConfig::default()))
        .offer(MasterFx::Tone, typed_i64(ToneConfig::default()))
        .offer(MasterFx::Glue, typed_i64(GlueCompressorConfig::default()))
        .offer(MasterFx::Drive, typed_i64(SaturatorConfig::default()))
        .prepare(rate, max, &p)
        .unwrap();
    let (input, mut l, mut r) = ([1_i128 << 78; 128], [0_i128; 128], [0_i128; 128]);
    assert_no_alloc(|| {
        sat.process([&input, &input], [&mut l, &mut r]);
        sd.process([&input, &input], [&mut l, &mut r]);
        lim.process_planar(&mut [&mut l, &mut r], []);
        eq.set_gain(1, GainDb::MAX);
        eq.process(&mut l, &mut r);
        master.set(FxParamChange {
            index: FxChoices::ENABLED,
            value: 1.0,
        });
        master.set(FxParamChange {
            index: FxChoices::SELECTOR,
            value: 4.0,
        });
        master.process([&input, &input], [&mut l, &mut r]);
    });
}
