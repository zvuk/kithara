use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    dsp::param::DEFAULT_SMOOTH_SECONDS,
    effects::{
        DeckEffect, FxParamChange, FxParamDescriptor,
        delay::{DelayTime, Feedback, FeedbackDelay, FeedbackDelayConfig, FeedbackHighPass},
        reverb::{Decay, Reverb, ReverbConfig},
    },
    platform::time::Duration,
    play::{DeckFxChange, FxMix},
    queue::QueueControl,
};
use kithara_command::When;
use kithara_integration_tests::offline::{OfflinePlayer, OfflinePlayerOptions, asset_source};
use kithara_test_fixtures::assets;
use kithara_test_utils::bufpool::pools;

use super::{deck_fx::FLOOR, mix_tap::load_source};

#[derive(Clone, Copy, Debug)]
enum Effects {
    Delay,
    Reverb,
    DelayReverb,
    ReverbDelay,
}

#[derive(Clone, Copy)]
enum ResetMode {
    Control,
    PowerCycle,
    Ignored,
}

struct IgnoredReset(Box<dyn DeckEffect>);

impl DeckEffect for IgnoredReset {
    fn reset(&mut self) {}

    delegate::delegate! {
        to self.0 {
            fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]);
            fn parameters(&self) -> &[FxParamDescriptor];
            fn set(&mut self, change: FxParamChange);
            fn tail_exhausted(&self) -> bool;
            fn update_sample_rate(&mut self, sample_rate: NonZeroU32);
        }
    }
}

fn units(kind: Effects, sample_rate: u32) -> Vec<Box<dyn DeckEffect>> {
    let rate = NonZeroU32::new(sample_rate).expect("sample rate");
    let delay = || {
        Box::new(
            FeedbackDelay::new(
                FeedbackDelayConfig::builder()
                    .sample_rate(rate)
                    .capacity(NonZeroUsize::new(1024).expect("delay capacity"))
                    .time(DelayTime::checked(256.0).expect("delay time"))
                    .feedback(Feedback::checked(0.5).expect("feedback"))
                    .high_pass(FeedbackHighPass::MIN)
                    .build(),
                &pools(),
            )
            .expect("prepared delay"),
        ) as Box<dyn DeckEffect>
    };
    let reverb = || {
        Box::new(
            Reverb::new(
                rate,
                rate,
                ReverbConfig::builder().decay(Decay::MIN).build(),
                &pools(),
            )
            .expect("prepared reverb"),
        ) as Box<dyn DeckEffect>
    };
    match kind {
        Effects::Delay => vec![delay()],
        Effects::Reverb => vec![reverb()],
        Effects::DelayReverb => vec![delay(), reverb()],
        Effects::ReverbDelay => vec![reverb(), delay()],
    }
}

#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5))]
async fn render(player: &OfflinePlayer, frames: usize, block: usize) -> Vec<f32> {
    let mut pcm = Vec::with_capacity(frames * 2);
    for begin in (0..frames).step_by(block) {
        hang_tick!();
        pcm.extend(player.render(block.min(frames - begin)).await);
        hang_reset!();
    }
    pcm
}

fn settle_blocks(rate: u32, block: usize) -> usize {
    let frames = usize::try_from(
        (Duration::from_secs_f32(DEFAULT_SMOOTH_SECONDS).as_nanos() * u128::from(rate))
            .div_ceil(1_000_000_000),
    )
    .expect("bounded owner smoothing window");
    frames.div_ceil(block) + 1
}

async fn take(rate: u32, block: usize, kind: Option<Effects>, reset: ResetMode) -> Vec<f32> {
    let player = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .crossfade_duration(0.0)
            .fx_units(2)
            .output_block_frames(
                NonZeroU32::new(u32::try_from(block).expect("block size"))
                    .expect("nonzero callback"),
            )
            .build(),
        rate,
    )
    .await;
    let _ = player.render(block).await;
    let settle_blocks = settle_blocks(rate, block);
    assert!(
        settle_blocks <= 1024,
        "preparation stays within its original block budget"
    );
    let installed = if let Some(kind) = kind {
        let previous: Vec<_> = player
            .deck_snapshot()
            .fx
            .iter()
            .map(|fx| fx.layout)
            .collect();
        assert_eq!(previous.len(), 2, "declared FX capacity");
        assert!(
            previous.iter().all(Option::is_some),
            "initial layout revisions published"
        );
        let effects = units(kind, rate)
            .into_iter()
            .map(|effect| {
                if matches!(reset, ResetMode::Ignored) {
                    Box::new(IgnoredReset(effect)) as Box<dyn DeckEffect>
                } else {
                    effect
                }
            })
            .collect::<Vec<_>>();
        let expected_units = effects.len();
        let changes = effects
            .into_iter()
            .enumerate()
            .flat_map(|(unit, effect)| {
                [
                    DeckFxChange::Install { unit, effect },
                    DeckFxChange::Mix {
                        unit,
                        value: FxMix::MAX,
                    },
                    DeckFxChange::Power { unit, on: true },
                ]
            })
            .collect();
        player
            .with_queue(move |queue| queue.fx(When::Next, changes))
            .await
            .expect("install prepared effects");
        for _ in 0..settle_blocks {
            let _ = player.render(block).await;
        }
        let snapshot = player.deck_snapshot();
        let changed = snapshot
            .fx
            .iter()
            .zip(&previous)
            .filter(|(fx, before)| fx.layout != **before)
            .count();
        assert_eq!(
            changed, expected_units,
            "every requested slot publishes its changed revision"
        );
        for (unit, (fx, before)) in snapshot.fx.iter().zip(&previous).enumerate() {
            assert_eq!(
                fx.layout != *before,
                unit < expected_units,
                "only the requested unit layout changed"
            );
            if unit < expected_units {
                assert_eq!(fx.mix.value(), Some(1.0), "the requested wet target is one");
            }
        }
        expected_units
    } else {
        for _ in 0..settle_blocks {
            let _ = player.render(block).await;
        }
        0
    };
    let player = load_source(
        player,
        asset_source(&assets::fixed_constant_wav_cd_half_441000()).into(),
    )
    .await;
    let lead = block * 32;
    let mut pcm = render(&player, lead, block).await;
    player.with_queue(QueueControl::pause).await;
    let tail = usize::try_from(rate).expect("sample rate") * 4;
    let pause_settle = settle_blocks * block;
    let ringing = render(&player, pause_settle, block).await;
    if !matches!(reset, ResetMode::Control) {
        assert!(
            ringing[ringing.len() - block * 2..]
                .iter()
                .any(|sample| sample.abs() > FLOOR),
            "power cycle starts while the actual effect tail is still audible"
        );
        let mut changes = Vec::new();
        for unit in 0..installed {
            changes.push(DeckFxChange::Power { unit, on: false });
            changes.push(DeckFxChange::Power { unit, on: true });
        }
        player
            .with_queue(move |queue| queue.fx(When::Next, changes))
            .await
            .expect("reset installed units through real power controls");
    }
    pcm.extend(ringing);
    pcm.extend(render(&player, tail - pause_settle, block).await);
    assert_eq!(
        player.metrics().underruns(),
        0,
        "offline reference retains every decoded frame"
    );
    assert!(pcm.iter().all(|sample| sample.is_finite()));
    let worker = player.worker().clone();
    player.close().await;
    kithara::platform::tokio::task::spawn_blocking(move || worker.shutdown_and_join())
        .await
        .expect("join task")
        .expect("playback worker and TLS teardown");
    pcm
}

fn expected(mut pcm: Vec<f32>, kind: Effects, rate: u32, block: usize) -> Vec<f32> {
    for mut effect in units(kind, rate) {
        let mut wet = Vec::with_capacity(pcm.len());
        for input in pcm.chunks(block * 2) {
            let left: Vec<f32> = input
                .as_chunks::<2>()
                .0
                .iter()
                .map(|frame| frame[0])
                .collect();
            let right: Vec<f32> = input
                .as_chunks::<2>()
                .0
                .iter()
                .map(|frame| frame[1])
                .collect();
            let mut wet_left = vec![0.0; left.len()];
            let mut wet_right = vec![0.0; right.len()];
            effect.process([&left, &right], [&mut wet_left, &mut wet_right]);
            wet.extend(
                wet_left
                    .into_iter()
                    .zip(wet_right)
                    .flat_map(|(left, right)| [left, right]),
            );
        }
        pcm = wet;
    }
    pcm
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::delay_cd_small(Effects::Delay, 44_100, 64)]
#[case::delay_render_large(Effects::Delay, 48_000, 512)]
#[case::reverb_cd_large(Effects::Reverb, 44_100, 512)]
#[case::reverb_render_small(Effects::Reverb, 48_000, 64)]
#[case::delay_reverb_cd_small(Effects::DelayReverb, 44_100, 64)]
#[case::delay_reverb_render_large(Effects::DelayReverb, 48_000, 512)]
#[case::reverb_delay_cd_large(Effects::ReverbDelay, 44_100, 512)]
#[case::reverb_delay_render_small(Effects::ReverbDelay, 48_000, 64)]
async fn owner_effects_preserve_their_response_tails_and_reset_across_geometry(
    #[case] kind: Effects,
    #[case] rate: u32,
    #[case] block: usize,
) {
    let dry = take(rate, block, None, ResetMode::Control).await;
    let wet = take(rate, block, Some(kind), ResetMode::Control).await;
    let reset = take(rate, block, Some(kind), ResetMode::PowerCycle).await;
    let broken = take(rate, block, Some(kind), ResetMode::Ignored).await;
    let first = (block * 32 + settle_blocks(rate, block) * block) * 2;
    let end = first + block * 8 * 2;
    assert!(
        dry[first..end].iter().all(|sample| *sample == 0.0),
        "reset witness starts after the dry pause fade has completed"
    );
    assert!(
        wet[first..end].iter().any(|sample| sample.abs() > FLOOR),
        "the un-cycled control still rings during the reset window"
    );
    assert!(
        reset[first..end].iter().all(|sample| *sample == 0.0),
        "power cycling an enabled ringing unit clears its actual tail"
    );
    assert!(
        broken[first..end].iter().any(|sample| sample.abs() > FLOOR),
        "the reset witness rejects an effect whose reset operation is broken"
    );
    let model = expected(dry.clone(), kind, rate, block);
    assert_eq!(wet.len(), model.len());
    let mismatch = wet
        .iter()
        .zip(&model)
        .position(|(actual, expected)| (actual - expected).abs() > FLOOR);
    assert_eq!(
        mismatch,
        None,
        "effect response differs beyond the existing -120 dBFS tail floor at {:?}",
        mismatch.map(|index| (index, wet[index], model[index], dry[index]))
    );
    let dry_end = dry
        .as_chunks::<2>()
        .0
        .iter()
        .rposition(|frame| frame.iter().any(|sample| sample.abs() > FLOOR))
        .expect("the dry source sounded")
        + 1;
    assert!(
        wet[dry_end * 2..].iter().any(|sample| sample.abs() > FLOOR),
        "the real effect rings after its input stops"
    );
    assert!(
        wet[wet.len() - block * 2..]
            .iter()
            .all(|sample| sample.abs() <= FLOOR),
        "the declared bounded tail drains before closure"
    );
}
