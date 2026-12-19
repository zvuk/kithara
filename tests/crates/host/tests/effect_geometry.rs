use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    dsp::param::DEFAULT_SMOOTH_SECONDS,
    effects::{
        delay::{DelayTime, Feedback, FeedbackDelayConfig, FeedbackHighPass},
        reverb::{Decay, ReverbConfig},
    },
    platform::time::Duration,
    queue::QueueControl,
};
use kithara::command::When;
use kithara_integration_tests::offline::{
    OfflinePlayer, OfflinePlayerOptions, asset_source, host::FxSlot,
};
use kithara_test_fixtures::assets;
use kithara_test_utils::bufpool::pools;

use super::{
    deck_fx::{FLOOR, wet_units},
    mix_tap::load_source,
};

#[derive(Clone, Copy, Debug)]
enum Effects {
    Delay,
    Reverb,
    DelayReverb,
    ReverbDelay,
}

fn units(kind: Effects) -> Vec<FxSlot> {
    let delay: FxSlot = kithara::platform::sync::Arc::new(
        FeedbackDelayConfig::builder()
            .capacity(NonZeroUsize::new(1024).expect("delay capacity"))
            .time(DelayTime::checked(256.0).expect("delay time"))
            .feedback(Feedback::checked(0.5).expect("feedback"))
            .high_pass(FeedbackHighPass::MIN)
            .build()
            .expect("initial delay fits its capacity"),
    );
    let reverb: FxSlot =
        kithara::platform::sync::Arc::new(ReverbConfig::builder().decay(Decay::MIN).build());
    match kind {
        Effects::Delay => vec![delay],
        Effects::Reverb => vec![reverb],
        Effects::DelayReverb => vec![delay, reverb],
        Effects::ReverbDelay => vec![reverb, delay],
    }
}

async fn render(player: &OfflinePlayer, frames: usize, block: usize) -> Vec<f32> {
    player
        .on_owner(move |mut render| {
            let mut pcm = Vec::with_capacity(frames * 2);
            for begin in (0..frames).step_by(block) {
                pcm.extend(render.render(block.min(frames - begin)));
            }
            pcm
        })
        .await
}

fn settle_blocks(rate: u32, block: usize) -> usize {
    let frames = usize::try_from(
        (Duration::from_secs_f32(DEFAULT_SMOOTH_SECONDS).as_nanos() * u128::from(rate))
            .div_ceil(1_000_000_000),
    )
    .expect("bounded owner smoothing window");
    frames.div_ceil(block) + 1
}

async fn take(rate: u32, block: usize, kind: Option<Effects>) -> Vec<f32> {
    let effects = kind.map_or_else(Vec::new, units);
    let installed = effects.len();
    let player = OfflinePlayer::with_fx_rack(
        effects,
        OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .crossfade_duration(0.0)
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
    if installed > 0 {
        player
            .with_queue(move |queue| queue.fx(When::Next, wet_units(installed)))
            .await
            .expect("open the deck's effects");
    }
    player
        .on_owner(move |mut render| {
            for _ in 0..settle_blocks {
                let _ = render.render(block);
            }
        })
        .await;
    let snapshot = player.deck_snapshot();
    assert_eq!(snapshot.fx.len(), installed, "one unit per deck effect");
    assert!(
        snapshot.fx.iter().all(|fx| fx.route.value() == Some(1.0)),
        "every unit reports the requested wet target"
    );
    let player = load_source(
        player,
        asset_source(&assets::fixed_constant_wav_cd_half_441000()).into(),
    )
    .await;
    let lead = block * 32;
    let mut pcm = render(&player, lead, block).await;
    player.with_queue(QueueControl::pause).await;
    let tail = usize::try_from(rate).expect("sample rate") * 4;
    pcm.extend(render(&player, tail, block).await);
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
    let rate = NonZeroU32::new(rate).expect("reference rate");
    for slot in units(kind) {
        let mut effect = slot
            .prepare(rate, rate, &pools())
            .expect("prepare reference effect");
        let mut wet = Vec::with_capacity(pcm.len());
        let mut left = Vec::with_capacity(block);
        let mut right = Vec::with_capacity(block);
        let mut wet_left = vec![0.0; block];
        let mut wet_right = vec![0.0; block];
        for input in pcm.chunks(block * 2) {
            left.clear();
            right.clear();
            for frame in input.as_chunks::<2>().0 {
                left.push(frame[0]);
                right.push(frame[1]);
            }
            wet_left.resize(left.len(), 0.0);
            wet_right.resize(right.len(), 0.0);
            wet_left.fill(0.0);
            wet_right.fill(0.0);
            effect.process([&left, &right], [&mut wet_left, &mut wet_right]);
            wet.extend(
                wet_left
                    .iter()
                    .copied()
                    .zip(wet_right.iter().copied())
                    .flat_map(|(left, right)| [left, right]),
            );
        }
        pcm = wet;
    }
    pcm
}

#[kithara::test(native, tokio, timeout(Heavy))]
#[case::delay_cd_small(Effects::Delay, 44_100, 64)]
#[case::delay_render_large(Effects::Delay, 48_000, 512)]
#[case::reverb_cd_large(Effects::Reverb, 44_100, 512)]
#[case::reverb_render_small(Effects::Reverb, 48_000, 64)]
#[case::delay_reverb_cd_small(Effects::DelayReverb, 44_100, 64)]
#[case::delay_reverb_render_large(Effects::DelayReverb, 48_000, 512)]
#[case::reverb_delay_cd_large(Effects::ReverbDelay, 44_100, 512)]
#[case::reverb_delay_render_small(Effects::ReverbDelay, 48_000, 64)]
async fn owner_effects_preserve_their_response_tails_across_geometry(
    #[case] kind: Effects,
    #[case] rate: u32,
    #[case] block: usize,
) {
    let dry = take(rate, block, None).await;
    let wet = take(rate, block, Some(kind)).await;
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
