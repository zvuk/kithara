#![cfg(not(target_arch = "wasm32"))]
use kithara::{
    self,
    command::When,
    events::TrackId,
    host::Tap,
    platform::sync::Arc,
    play::{DeckFxChange, FxSlotAddress::Rack, FxSlotChange, PlayError, RouteKnob, SessionError},
    queue::TrackSource,
};
use kithara_integration_tests::offline::{
    OfflinePlayer, OfflinePlayerOptions, asset_source, host::FxSlot,
};
pub(crate) use kithara_integration_tests::offline::{
    ROOMY_CAPACITY, load_source, play_source, playing_harness, render_blocks,
};
use kithara_test_fixtures::assets;

use crate::{deck_fx::route_to, underrun};

pub(super) const SAMPLE_RATE: u32 = 44_100;
pub(super) const BLOCK_FRAMES: usize = 512;
const BLOCKS: usize = 20;

#[kithara::test(tokio, platform = all, timeout(Long))]
async fn deck_eq_processes_the_crossfade_sum() {
    const DECK_EQ_BANDS: usize = 10;

    use std::num::NonZeroU32;

    use kithara::effects::{
        GainDb,
        eq::{EqConfig, StereoEq, generate_log_spaced_bands},
    };

    let flat = crossfade_take(None).await;
    let cut = crossfade_take(Some(GainDb::MIN)).await;
    let crossfade = flat.iter().any(|sample| *sample > 0.2 && *sample < 0.5)
        && flat.last().map(|sample| sample.to_bits()) == Some(0.2_f32.to_bits());
    assert!(crossfade, "the take spans the whole queue crossfade");

    let pools = kithara_test_utils::bufpool::pools();
    let config = EqConfig::builder(pools).build();
    let rate = NonZeroU32::new(SAMPLE_RATE).expect("nonzero fixture rate");
    let layout = kithara::effects::eq::EqLayout::new(
        &config,
        &generate_log_spaced_bands(DECK_EQ_BANDS),
        rate,
    )
    .expect("pool fits the reference layout");
    let mut reference = StereoEq::with_layout(&config, rate, Box::new(layout));
    reference.set_gain(0, GainDb::MIN);
    let mut expected = Vec::with_capacity(flat.len());
    for block in flat.chunks(64 * 2) {
        let (mut left, mut right): (Vec<f32>, Vec<f32>) =
            block.chunks(2).map(|frame| (frame[0], frame[1])).unzip();
        reference.process(&mut left, &mut right);
        expected.extend(left.into_iter().zip(right).flat_map(|(l, r)| [l, r]));
    }
    assert_ne!(expected, flat, "the band cut changes the crossfade");
    assert_eq!(
        cut.iter()
            .map(|sample| sample.to_bits())
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|sample| sample.to_bits())
            .collect::<Vec<_>>(),
        "one deck EQ state processes the gained sum of both faded slots"
    );
}

async fn crossfade_take(cut: Option<kithara::effects::GainDb>) -> Vec<f32> {
    use std::num::{NonZeroU32, NonZeroUsize};

    use kithara::{
        queue::{ActionAtItemEnd, Transition},
        warp::WarpConfig,
    };

    let harness = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .crossfade_duration(0.05)
            .output_block_frames(NonZeroU32::new(64).expect("nonzero callback size"))
            .warp(
                WarpConfig::builder()
                    .render_quantum_frames(NonZeroUsize::new(64).expect("nonzero quantum"))
                    .build(),
            )
            .build(),
        SAMPLE_RATE,
    )
    .await;
    harness
        .with_queue(|queue| queue.set_action_at_item_end(ActionAtItemEnd::None))
        .await;
    if let Some(gain) = cut {
        harness
            .with_queue(move |queue| queue.set_eq_gain(0, f32::from(gain)))
            .await
            .expect("the deck takes the band cut");
    }
    let harness = load_source(
        harness,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()).into(),
    )
    .await;
    assert_eq!(
        harness.player().action_at_item_end(),
        ActionAtItemEnd::None,
        "the take uses a manual crossfade"
    );
    let next = harness
        .with_queue(|queue| {
            queue
                .append(TrackSource::Uri(asset_source(
                    &assets::fixed_constant_wav_cd_fifth_1323000(),
                )))
                .expect("append the incoming track")
        })
        .await;
    let mut take = render_effect_window(&harness, 2048).await;
    kithara_integration_tests::waits::wait_for_loader_done(
        harness.player(),
        next,
        kithara::platform::time::Duration::from_secs(30),
    )
    .await
    .expect("the incoming track loads");
    harness
        .with_queue(|queue| queue.next(Transition::Crossfade))
        .await
        .expect("the queue crossfades to the next track");
    take.extend_from_slice(&render_effect_window(&harness, 44_100).await);
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    take
}

#[kithara::flash(true)]
pub(super) async fn render_effect_window(harness: &OfflinePlayer, frames: usize) -> Vec<f32> {
    use kithara::platform::time::{self, Duration};

    let sample_rate = harness.host().spec().await.sample_rate.get();
    let mut output = Vec::with_capacity(frames * 2);
    for start in (0..frames).step_by(64) {
        let block = 64.min(frames - start);
        output.extend_from_slice(&harness.render(block).await);
        time::sleep(Duration::from_secs_f64(
            f64::from(u32::try_from(block).expect("callback size fits u32"))
                / f64::from(sample_rate),
        ))
        .await;
    }
    output
}

#[kithara::test(tokio, platform = all, cfg(not(rtsan)))]
async fn deck_multiband_eq_keeps_pcm_and_settings_across_a_host_rate_change() {
    deck_eq_format_change(true).await;
}

#[kithara::test(
    tokio,
    tracing(
        "kithara_render_probe=trace,kithara_decode_probe=trace,kithara_audio_probe=trace,kithara_worker_probe=trace,kithara_test::host_rate_telemetry=info,host_rate_feed_intervals=info,warp_target_cost=debug"
    ),
    platform = all,
    cfg(not(rtsan))
)]
async fn nonblocking_deck_multiband_eq_keeps_pcm_and_settings_across_a_host_rate_change() {
    #[cfg(not(any(feature = "flash", feature = "no-block")))]
    let sampling = kithara::platform::tokio::task::spawn(trace_native_feeds());
    deck_eq_format_change(false).await;
    #[cfg(not(any(feature = "flash", feature = "no-block")))]
    {
        sampling.abort();
        let _ = sampling.await;
    }
}

#[kithara::test(tokio, platform = all, cfg(rtsan))]
async fn nonblocking_deck_multiband_eq_keeps_pcm_and_settings_across_a_host_rate_change() {
    deck_eq_format_change(false).await;
}

#[cfg(not(any(feature = "flash", feature = "no-block", rtsan)))]
async fn trace_native_feeds() {
    use std::fs;

    use kithara::platform::time::{self, Duration, WallInstant};

    let started = WallInstant::now();
    for sample in 0..1024 {
        let Ok(tasks) = fs::read_dir("/proc/self/task") else {
            return;
        };
        for task in tasks.take(128).flatten() {
            let path = task.path();
            let Ok(name) = fs::read_to_string(path.join("comm")) else {
                continue;
            };
            if !name.starts_with("kithara-play-") && !name.starts_with("kithara-native-") {
                continue;
            }
            let read = |field| {
                fs::read_to_string(path.join(field)).map_or_else(
                    |error| format!("unavailable: {error}"),
                    |value| value.trim().to_owned(),
                )
            };
            let read_start_ns = started.elapsed().as_nanos();
            let stat = read("stat");
            let schedstat = read("schedstat");
            let syscall = read("syscall");
            let wchan = read("wchan");
            let cpu_read_start_ns = started.elapsed().as_nanos();
            #[cfg(target_os = "linux")]
            let live_cpu_ns = native_thread_cpu_ns(&task.file_name().to_string_lossy());
            #[cfg(not(target_os = "linux"))]
            let live_cpu_ns: Option<u128> = None;
            let cpu_read_end_ns = started.elapsed().as_nanos();
            tracing::info!(
                target: "host_rate_feed_intervals",
                sample,
                read_start_ns,
                elapsed_ns = started.elapsed().as_nanos(),
                tid = %task.file_name().to_string_lossy(),
                thread = name.trim(),
                stat, schedstat, syscall, wchan,
                cpu_read_start_ns,
                cpu_read_end_ns,
                live_cpu_ns = ?live_cpu_ns,
                "native feed interval snapshot"
            );
        }
        time::sleep(Duration::from_millis(2)).await;
    }
    tracing::info!(
        target: "host_rate_feed_intervals",
        "native feed interval snapshot limit reached"
    );
}

#[cfg(all(
    target_os = "linux",
    not(any(feature = "flash", feature = "no-block", rtsan))
))]
fn native_thread_cpu_ns(tid: &str) -> Option<u128> {
    let tid: i32 = tid.parse().ok()?;
    if tid <= 0 || tid > i32::MAX >> 3 {
        return None;
    }
    // Linux encodes the TID above the per-thread scheduler-clock selector bits.
    let time = nix::time::ClockId::from_raw((!tid << 3) | 6).now().ok()?;
    u128::try_from(time.tv_sec())
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(u128::try_from(time.tv_nsec()).ok()?)
}

#[kithara::test(
    native,
    cfg(all(
        target_os = "linux",
        not(any(feature = "flash", feature = "no-block", rtsan))
    ))
)]
fn native_cpu_clock_observes_the_selected_worker() {
    use std::{fs, hint::black_box, sync::mpsc};

    use kithara::platform::{
        thread,
        time::{Duration, ThreadTime},
    };

    let burn_cpu = || {
        let start = ThreadTime::try_now().expect("current thread CPU clock");
        while start.elapsed() < Duration::from_millis(20) {
            black_box(7_u64.wrapping_mul(6_364_136_223_846_793_005));
        }
    };
    let (ready_tx, ready_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = thread::spawn_named("cpu-clock-witness", move || {
        let path = fs::read_link("/proc/thread-self").expect("worker proc identity");
        let tid = path
            .file_name()
            .expect("worker TID")
            .to_string_lossy()
            .into_owned();
        ready_tx.send(tid).expect("publish worker identity");
        go_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("start worker CPU interval");
        burn_cpu();
        done_tx.send(()).expect("worker CPU interval ends");
        release_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("retain live worker through reading");
    });
    let tid = ready_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("worker starts");
    let parked_start = native_thread_cpu_ns(&tid).expect("live worker CPU clock");
    burn_cpu();
    let parked_end = native_thread_cpu_ns(&tid).expect("parked worker CPU clock");
    assert!(
        parked_end - parked_start < 2_000_000,
        "sampler CPU must not enter the worker clock"
    );
    let sampler_start = ThreadTime::try_now().expect("sampler CPU clock");
    go_tx.send(()).expect("start worker CPU use");
    done_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("worker finishes CPU use");
    let worker_end = native_thread_cpu_ns(&tid).expect("worker remains live");
    assert!(
        worker_end - parked_end >= 20_000_000,
        "observe actual worker CPU use"
    );
    assert!(
        sampler_start.elapsed() < Duration::from_millis(10),
        "worker CPU must not enter the sampler clock"
    );
    release_tx.send(()).expect("release worker");
    worker.join().expect("worker exits");
    for invalid in ["", "0", "-1", "2147483647", "not-a-tid"] {
        assert_eq!(native_thread_cpu_ns(invalid), None);
    }
}

async fn deck_eq_format_change(block_on_underrun: bool) {
    use std::num::{NonZeroU32, NonZeroUsize};

    use kithara::{
        effects::{GainDb, eq::generate_log_spaced_bands},
        warp::WarpConfig,
    };

    let mut bands = generate_log_spaced_bands(3);
    for (band, gain) in bands.iter_mut().zip([-12.0, 6.0, -3.0]) {
        band.set_gain_db(GainDb::from(gain));
    }
    let harness = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .block_on_underrun(block_on_underrun)
            .output_block_frames(NonZeroU32::new(64).expect("nonzero callback size"))
            .warp(
                WarpConfig::builder()
                    .render_quantum_frames(NonZeroUsize::new(64).expect("nonzero quantum"))
                    .build(),
            )
            .eq_layout(bands)
            .build(),
        SAMPLE_RATE,
    )
    .await;
    let mut underruns = underrun::Underruns::new(&harness);
    let harness = load_source(
        harness,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()).into(),
    )
    .await;
    let _ = render_effect_window(&harness, 4096).await;
    let metrics = harness.metrics();
    underruns.checkpoint(metrics, true, "initial ready playback");
    assert_eq!(metrics.underruns(), 0, "initial deck playback");
    assert_eq!(harness.player().eq_gain(1), Some(6.0));
    let mut tap = harness
        .host()
        .attach_tap(Tap::Master, ROOMY_CAPACITY)
        .await
        .expect("master tap attaches");
    harness
        .host()
        .set_sample_rate(NonZeroU32::new(48_000).expect("nonzero target rate"))
        .await
        .expect("Host accepts the new rate");
    let mut output = render_effect_window(&harness, 64).await;
    underruns.checkpoint(
        harness.metrics(),
        false,
        "first 64 frames after rate admission",
    );
    assert_eq!(harness.host().spec().await.sample_rate.get(), 48_000);
    output.extend_from_slice(&render_effect_window(&harness, 4032).await);
    underruns.checkpoint(
        harness.metrics(),
        true,
        "continued playback at the new rate",
    );
    assert_eq!(tap.drain(), output);
    assert!(output.iter().all(|sample| sample.is_finite()));
    assert!(
        output[output.len() - 128..]
            .iter()
            .any(|sample| *sample != 0.0)
    );
    assert_eq!(harness.player().eq_gain(1), Some(6.0));
    harness
        .with_queue(|queue| queue.set_eq_gain(1, f32::from(GainDb::MIN)))
        .await
        .expect("new EQ target is admitted");
    let output = render_effect_window(&harness, 2048).await;
    assert_eq!(tap.drain(), output);
    assert!(
        output[output.len() - 128..]
            .iter()
            .any(|sample| *sample != 0.0)
    );
    assert_eq!(harness.player().eq_gain(1), Some(f32::from(GainDb::MIN)));
    assert_eq!(tap.drops(), 0);
    underruns.checkpoint(harness.metrics(), true, "final deck playback");
    harness.close().await;
}

fn steady(take: &[f32]) -> bool {
    const LEVEL: f32 = 0.2;

    take.iter()
        .all(|sample| sample.to_bits() == LEVEL.to_bits())
}

fn sounds(take: &[f32]) -> bool {
    take.iter().all(|sample| sample.is_finite()) && take.iter().any(|sample| *sample != 0.0)
}

const EFFECT_CALLBACK_FRAMES: u32 = 64;

async fn route_transition_frames(harness: &OfflinePlayer) -> usize {
    let callback = usize::try_from(EFFECT_CALLBACK_FRAMES).expect("a callback fits usize");
    let rate = harness.host().spec().await.sample_rate.get();
    let transition = usize::try_from(rate.div_ceil(200)).expect("a transition fits usize");
    (transition + callback).div_ceil(callback) * callback
}

fn param(index: usize, value: f64) -> FxSlotChange {
    FxSlotChange::new(Rack(0), index, value)
}

async fn set_fx(harness: &OfflinePlayer, changes: Vec<DeckFxChange>, what: &str) {
    harness
        .with_queue(move |queue| queue.fx(When::Next, changes))
        .await
        .expect(what);
}

async fn set_slot_fx(harness: &OfflinePlayer, changes: Vec<FxSlotChange>, what: &str) {
    harness.host().fx(When::Next, changes).await.expect(what);
}

async fn constant_deck(effect: FxSlot) -> OfflinePlayer {
    play_source(
        OfflinePlayer::with_fx_rack(
            vec![effect],
            OfflinePlayerOptions::builder()
                .block_on_underrun(true)
                .build(),
            SAMPLE_RATE,
        )
        .await,
        asset_source(&assets::fixed_constant_wav_cd_fifth_1323000()).into(),
    )
    .await
}

async fn close_and_assert_dry(harness: OfflinePlayer) {
    set_fx(&harness, route_to(0, RouteKnob::DEFAULT), "close the unit").await;
    let _ = render_blocks(&harness, 1).await;
    assert!(
        steady(&render_blocks(&harness, 2).await),
        "the deck with its unit closed is dry"
    );
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_delay_open_change_retarget_and_close_during_playback() {
    use kithara::effects::delay::{Feedback, FeedbackHighPass};

    use crate::deck_fx::{delay_config, delay_time};

    const ECHO: usize = 16 * BLOCK_FRAMES;
    let harness = constant_deck(Arc::new(delay_config(ECHO))).await;
    assert!(steady(&render_blocks(&harness, 2).await), "the dry deck");

    set_fx(&harness, route_to(0, RouteKnob::MAX), "open the delay").await;
    let wet = render_blocks(&harness, 2 * ECHO / BLOCK_FRAMES).await;
    assert!(wet.contains(&0.0), "the fully wet delay starts silent");
    assert!(
        steady(&wet[wet.len() - BLOCK_FRAMES * 2..]),
        "the first echo repeats the deck"
    );

    set_slot_fx(
        &harness,
        vec![
            param(0, f64::from(delay_time(ECHO / 2))),
            param(1, f64::from(f32::from(Feedback::MIN))),
            param(2, f64::from(f32::from(FeedbackHighPass::MAX))),
        ],
        "change the time, the feedback and the high-pass",
    )
    .await;
    let changed = render_blocks(&harness, ECHO / BLOCK_FRAMES - 1).await;
    assert!(
        !steady(&changed[..BLOCK_FRAMES * 2]),
        "the echoes fed back before the change still sound"
    );
    assert!(
        steady(&changed[changed.len() - BLOCK_FRAMES * 2..]),
        "the shorter delay, feeding nothing back, repeats the deck"
    );

    let half = route_to(0, RouteKnob::checked(0.5).expect("half is a route"));
    set_fx(&harness, half, "retarget the mix").await;
    assert!(
        steady(&render_blocks(&harness, 2).await[BLOCK_FRAMES * 2..]),
        "half dry, half echo"
    );

    close_and_assert_dry(harness).await;
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_reverb_open_change_and_close_during_playback() {
    use kithara::effects::reverb::{Damping, Decay, ReverbConfig};

    let reverb = Arc::new(ReverbConfig::default());
    let harness = constant_deck(reverb).await;
    assert!(steady(&render_blocks(&harness, 2).await), "the dry deck");

    set_fx(&harness, route_to(0, RouteKnob::MAX), "open the reverb").await;
    assert!(
        sounds(&render_blocks(&harness, 8).await),
        "the open reverb washes the deck"
    );

    for (decay, damping) in [(Decay::MAX, Damping::MIN), (Decay::MIN, Damping::MAX)] {
        set_slot_fx(
            &harness,
            vec![param(0, f64::from(decay)), param(1, f64::from(damping))],
            "change the decay and the damping",
        )
        .await;
        assert!(
            sounds(&render_blocks(&harness, 4).await),
            "the retuned reverb keeps washing the deck"
        );
    }

    close_and_assert_dry(harness).await;
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_chorus_open_change_retune_and_close_during_playback() {
    use std::num::{NonZeroU32, NonZeroUsize};

    use kithara::{
        effects::chorus::{ChorusConfig, Depth, Rate},
        warp::WarpConfig,
    };

    let chorus = Arc::new(ChorusConfig::default());
    let callback = usize::try_from(EFFECT_CALLBACK_FRAMES).expect("a callback fits usize");
    let harness = OfflinePlayer::with_fx_rack(
        vec![chorus],
        OfflinePlayerOptions::builder()
            .block_on_underrun(false)
            .output_block_frames(
                NonZeroU32::new(EFFECT_CALLBACK_FRAMES).expect("nonzero callback size"),
            )
            .warp(
                WarpConfig::builder()
                    .render_quantum_frames(NonZeroUsize::new(callback).expect("nonzero quantum"))
                    .build(),
            )
            .build(),
        SAMPLE_RATE,
    )
    .await;
    let mut underruns = underrun::Underruns::new(&harness);
    let harness = load_source(
        harness,
        asset_source(&assets::signal_wav_sine440_1s()).into(),
    )
    .await;
    let _ = render_effect_window(&harness, 2048).await;
    underruns.checkpoint(harness.metrics(), true, "initial ready playback");

    set_fx(&harness, route_to(0, RouteKnob::MAX), "open the chorus").await;

    let opened = render_effect_window(&harness, 2048).await;
    assert!(sounds(&opened), "the open chorus outputs audio");
    assert!(
        opened
            .as_chunks::<2>()
            .0
            .iter()
            .any(|frame| frame[0].to_bits() != frame[1].to_bits()),
        "stereo phase offsets left and right channels"
    );

    for (lfo_rate, depth) in [(Rate::MAX, Depth::MAX), (Rate::MIN, Depth::MIN)] {
        set_slot_fx(
            &harness,
            vec![param(1, f64::from(lfo_rate)), param(2, f64::from(depth))],
            "change chorus rate and depth",
        )
        .await;
        assert!(
            sounds(&render_effect_window(&harness, 1024).await),
            "modulated chorus keeps sounding across parameter updates"
        );
    }

    harness
        .host()
        .set_sample_rate(NonZeroU32::new(48_000).expect("nonzero target rate"))
        .await
        .expect("Host accepts the new rate");
    let _ = render_effect_window(&harness, 64).await;
    underruns.checkpoint(
        harness.metrics(),
        false,
        "first 64 frames after chorus rate switch",
    );
    assert_eq!(harness.host().spec().await.sample_rate.get(), 48_000);
    let retuned = render_effect_window(&harness, 2048).await;
    assert!(sounds(&retuned), "chorus continues cleanly at 48 kHz");
    underruns.checkpoint(harness.metrics(), true, "continued playback at 48 kHz");

    set_fx(&harness, route_to(0, RouteKnob::DEFAULT), "close the unit").await;
    // A route change moves the INSERT's mix over a linear transition, so the
    // window it lands in is still part wet. Settle the transition before
    // reading the dry signal, as `close_and_assert_dry` does for the blocking
    // decks, and keep the settle window under the finiteness check rather than
    // discarding it.
    let settle = render_effect_window(&harness, route_transition_frames(&harness).await).await;
    assert!(
        settle.iter().all(|sample| sample.is_finite()),
        "the deck stays finite across the route transition"
    );
    let dry_after = render_effect_window(&harness, 1024).await;
    assert!(
        dry_after.iter().all(|sample| sample.is_finite()),
        "the deck with its unit closed stays finite"
    );
    // An all-zero window is the dry buffer after the ramp, which on this
    // non-blocking deck means a short read. Report the underrun count here:
    // the checkpoint below does not run once this assert panics.
    assert!(
        dry_after.iter().any(|sample| *sample != 0.0),
        "the deck with its unit closed keeps sounding dry ({} underruns so far)",
        harness.metrics().underruns()
    );
    underruns.checkpoint(harness.metrics(), true, "dry deck playback");
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_phaser_open_sweep_retune_and_close_during_playback() {
    use std::num::{NonZeroU32, NonZeroUsize};

    use kithara::{
        effects::phaser::{Depth, PhaserConfig, PhaserFeedback},
        warp::WarpConfig,
    };

    let harness = OfflinePlayer::with_fx_rack(
        vec![Arc::new(PhaserConfig::default())],
        OfflinePlayerOptions::builder()
            .block_on_underrun(false)
            .output_block_frames(NonZeroU32::new(64).expect("nonzero callback size"))
            .warp(
                WarpConfig::builder()
                    .render_quantum_frames(NonZeroUsize::new(64).expect("nonzero quantum"))
                    .build(),
            )
            .build(),
        SAMPLE_RATE,
    )
    .await;
    let mut underruns = underrun::Underruns::new(&harness);
    let harness = load_source(
        harness,
        asset_source(&assets::signal_wav_sine440_1s()).into(),
    )
    .await;
    let _ = render_effect_window(&harness, 2048).await;
    underruns.checkpoint(harness.metrics(), true, "initial ready playback");

    set_fx(&harness, route_to(0, RouteKnob::MAX), "open the phaser").await;
    assert!(
        sounds(&render_effect_window(&harness, 2048).await),
        "the open phaser outputs audio"
    );

    for (depth, feedback) in [
        (Depth::MAX, PhaserFeedback::MAX),
        (Depth::MIN, PhaserFeedback::MIN),
    ] {
        set_slot_fx(
            &harness,
            vec![param(1, f64::from(depth)), param(3, f64::from(feedback))],
            "sweep phaser depth and feedback",
        )
        .await;
        assert!(
            sounds(&render_effect_window(&harness, 1024).await),
            "the phaser keeps sounding across parameter updates"
        );
    }

    harness
        .host()
        .set_sample_rate(NonZeroU32::new(48_000).expect("nonzero target rate"))
        .await
        .expect("Host accepts the new rate");
    let _ = render_effect_window(&harness, 64).await;
    underruns.checkpoint(
        harness.metrics(),
        false,
        "first 64 frames after phaser rate switch",
    );
    assert_eq!(harness.host().spec().await.sample_rate.get(), 48_000);
    assert!(
        sounds(&render_effect_window(&harness, 2048).await),
        "the phaser continues cleanly at 48 kHz"
    );
    underruns.checkpoint(harness.metrics(), true, "continued playback at 48 kHz");

    set_fx(&harness, route_to(0, RouteKnob::DEFAULT), "close the unit").await;
    // The INSERT mix moves over its 5 ms transition. On this non-blocking deck
    // that window can be a short read, all zeros, which is not a dry deck.
    // Settle it, as the chorus case does, then read the signal after.
    let settle = render_effect_window(&harness, route_transition_frames(&harness).await).await;
    assert!(
        settle.iter().all(|sample| sample.is_finite()),
        "the deck stays finite across the route transition"
    );
    let dry_after = render_effect_window(&harness, 1024).await;
    assert!(
        dry_after.iter().all(|sample| sample.is_finite()),
        "the deck with its unit closed stays finite"
    );
    assert!(
        dry_after.iter().any(|sample| *sample != 0.0),
        "the deck with its unit closed keeps sounding dry ({} underruns so far)",
        harness.metrics().underruns()
    );
    underruns.checkpoint(harness.metrics(), true, "dry deck playback");
    harness.close().await;
}

/// Opens the spectral delay, sweeps longest delay, tilt and feedback to both
/// extremes, switches rate to `48 kHz`, and closes it during playback. Under
/// `RTSan`, callbacks must not allocate, free, or block.
#[kithara::test(tokio, platform = all)]
async fn deck_fx_spectral_delay_install_sweep_and_clear_during_playback() {
    use std::num::{NonZeroU32, NonZeroUsize};

    use kithara::{
        effects::{
            delay::Feedback,
            spectral::{Longest, SpectralDelayConfig, Tilt},
        },
        warp::WarpConfig,
    };

    let harness = OfflinePlayer::with_fx_rack(
        vec![Arc::new(SpectralDelayConfig::default())],
        OfflinePlayerOptions::builder()
            .block_on_underrun(false)
            .output_block_frames(NonZeroU32::new(64).expect("nonzero callback size"))
            .warp(
                WarpConfig::builder()
                    .render_quantum_frames(NonZeroUsize::new(64).expect("nonzero quantum"))
                    .build(),
            )
            .build(),
        SAMPLE_RATE,
    )
    .await;
    let mut underruns = underrun::Underruns::new(&harness);
    let harness = load_source(
        harness,
        asset_source(&assets::signal_wav_sine440_1s()).into(),
    )
    .await;
    let _ = render_effect_window(&harness, 2048).await;
    underruns.checkpoint(harness.metrics(), true, "initial ready playback");

    set_fx(
        &harness,
        route_to(0, RouteKnob::MAX),
        "open the spectral delay",
    )
    .await;
    assert!(
        sounds(&render_effect_window(&harness, 16_384).await),
        "the open spectral delay outputs audio"
    );

    for (longest, tilt, feedback) in [
        (Longest::MAX, Tilt::MAX, Feedback::MAX),
        (Longest::MIN, Tilt::MIN, Feedback::MIN),
    ] {
        set_slot_fx(
            &harness,
            vec![
                param(0, f64::from(longest)),
                param(1, f64::from(f32::from(tilt))),
                param(2, f64::from(f32::from(feedback))),
            ],
            "sweep spectral delay longest, tilt and feedback",
        )
        .await;
        assert!(
            sounds(&render_effect_window(&harness, 4096).await),
            "the spectral delay keeps sounding across parameter updates"
        );
    }

    harness
        .host()
        .set_sample_rate(NonZeroU32::new(48_000).expect("nonzero target rate"))
        .await
        .expect("Host accepts the new rate");
    let _ = render_effect_window(&harness, 64).await;
    underruns.checkpoint(
        harness.metrics(),
        false,
        "first 64 frames after spectral delay rate switch",
    );
    assert_eq!(harness.host().spec().await.sample_rate.get(), 48_000);
    assert!(
        sounds(&render_effect_window(&harness, 16_384).await),
        "the spectral delay continues cleanly at 48 kHz"
    );
    underruns.checkpoint(harness.metrics(), true, "continued playback at 48 kHz");

    set_fx(&harness, route_to(0, RouteKnob::DEFAULT), "close the unit").await;
    let settle = render_effect_window(&harness, route_transition_frames(&harness).await).await;
    assert!(
        settle.iter().all(|sample| sample.is_finite()),
        "the deck stays finite across the route transition"
    );
    let dry_after = render_effect_window(&harness, 1024).await;
    assert!(
        dry_after.iter().all(|sample| sample.is_finite()),
        "the deck with its unit closed stays finite"
    );
    assert!(
        dry_after.iter().any(|sample| *sample != 0.0),
        "the deck with its unit closed keeps sounding dry ({} underruns so far)",
        harness.metrics().underruns()
    );
    underruns.checkpoint(harness.metrics(), true, "dry deck playback");
    harness.close().await;
}

async fn render_with_tap() -> (Vec<f32>, Vec<f32>, u64) {
    let harness = playing_harness().await;
    let mut tap = harness
        .host()
        .attach_tap(Tap::Master, ROOMY_CAPACITY)
        .await
        .expect("enable mix tap");
    let rendered = render_blocks(&harness, BLOCKS).await;
    let tapped = tap.drain();
    let drops = tap.drops();
    harness.close().await;
    (rendered, tapped, drops)
}

#[kithara::test(tokio, platform = all)]
async fn zero_output_sink_is_processed_beside_graph_out() {
    let (rendered, tapped, drops) = render_with_tap().await;

    assert_eq!(
        rendered.len(),
        BLOCKS * BLOCK_FRAMES * 2,
        "graph_out keeps producing while the sink is attached"
    );
    assert_eq!(
        tapped.len(),
        rendered.len(),
        "the zero-output sink must process every block"
    );
    assert_eq!(drops, 0);
}

#[kithara::test(tokio, platform = all)]
async fn mix_tap_matches_graph_out_bit_exactly() {
    let (rendered, tapped, _) = render_with_tap().await;

    assert!(
        rendered.iter().any(|sample| sample.abs() > 0.0),
        "the fixture must render audible signal"
    );
    assert!(
        rendered.iter().rev().take(BLOCK_FRAMES).all(|s| *s == 0.0),
        "the render must reach past the track into silence"
    );
    assert_eq!(tapped, rendered, "mix tap must be bit-exact with graph_out");
}

#[kithara::test(tokio, platform = all)]
async fn a_tap_armed_before_playback_reaches_the_graph_it_waits_for() {
    let harness =
        OfflinePlayer::with_sample_rate(OfflinePlayerOptions::builder().build(), SAMPLE_RATE).await;
    let mut tap = harness
        .host()
        .attach_tap(Tap::Master, ROOMY_CAPACITY)
        .await
        .expect("arm the mix tap before a session output exists");
    assert!(tap.drain().is_empty(), "an idle session feeds nothing");

    let deck_source = asset_source(&assets::fixed_constant_wav_cd_half_4410());
    let deck_id = harness
        .with_queue(move |player| {
            let deck_id = TrackId::allocate();
            player
                .append_with_id(deck_id, deck_source)
                .expect("append PCM deck");
            player
                .select(deck_id, kithara::queue::Transition::None)
                .expect("select the item");
            player.play();
            deck_id
        })
        .await;
    kithara_integration_tests::waits::wait_for_loader_done(
        harness.player(),
        deck_id,
        kithara::platform::time::Duration::from_secs(30),
    )
    .await
    .expect("PCM deck loads before the first render");

    let rendered = render_blocks(&harness, BLOCKS).await;
    assert_eq!(
        tap.drain(),
        rendered,
        "the waiting tap catches the mix from the first block the graph renders"
    );
    harness.close().await;
}

#[kithara::test(tokio, timeout(Heavy), cfg(not(target_os = "android")))]
async fn live_outputs_record_both_rates_while_broadcast_drops_excess_pcm() {
    use std::{
        env,
        num::{NonZeroU32, NonZeroUsize},
    };

    use kithara::{
        assets::{AssetResource, AssetScope, AssetSource, ReadSide, ResourceKey},
        broadcast::{Broadcast, BroadcastConfig},
        encode::EncodeConfig,
        output::OutputGroup,
        platform::{time::Duration, tokio::task::spawn_blocking},
        record::{
            LiveRecorder, LiveRecordingConfig, PartSinkFactory, RecordingConfig,
            assets::{AssetPartSink, AssetPartSinkError},
        },
        worker::{Worker, WorkerConfig},
    };
    use kithara_integration_tests::{
        bufpool_ext::{TestPools, pools},
        memory_asset_store,
    };
    use kithara_test_utils::wait_until_blocking;

    struct Parts(AssetScope<TestPools>);

    fn key(scope: &AssetScope<TestPools>, part: u64) -> ResourceKey {
        scope
            .key(&AssetResource::Named {
                namespace: "mix-tap".to_owned(),
                name: format!("{part}.wav"),
            })
            .expect("part key")
    }

    impl PartSinkFactory for Parts {
        type Sink = AssetPartSink<TestPools>;

        fn open(&mut self, part: u64) -> Result<Self::Sink, AssetPartSinkError> {
            AssetPartSink::acquire(self.0.store(), &key(&self.0, part))
        }
    }

    let harness = playing_harness().await;
    let store = memory_asset_store();
    let scope = store
        .scope::<Parts>(&AssetSource::Local {
            path: env::temp_dir().join("mix-tap"),
        })
        .expect("recording scope");
    let worker = Worker::new(WorkerConfig::new());
    let encode = EncodeConfig::builder()
        .sample_rate(SAMPLE_RATE)
        .channels(2)
        .build();
    let config = LiveRecordingConfig::builder(worker.clone(), pools(), Parts(scope.clone()))
        .recording(RecordingConfig::builder().encode(encode).build())
        .buffer_frames(NonZeroUsize::new(ROOMY_CAPACITY).expect("recording capacity"))
        .build();
    let (record, recording) = LiveRecorder::start(config).expect("recorder");
    let config = BroadcastConfig::builder(worker, pools())
        .sample_rate(SAMPLE_RATE)
        .buffer_frames(NonZeroUsize::MIN)
        .build();
    let (broadcast, stream) = Broadcast::start(config).expect("broadcast");
    let mut group = OutputGroup::new();
    group.push(broadcast);
    group.push(record);
    let host = harness.host();
    host.attach_outputs(Tap::Master, group)
        .await
        .expect("attach");
    let before = render_blocks(&harness, 2).await;
    let rate = NonZeroU32::new(48_000).expect("new rate");
    host.set_sample_rate(rate).await.expect("change rate");
    let after = render_blocks(&harness, 2).await;
    host.detach_tap(Tap::Master).await.expect("detach");
    assert!(before.iter().any(|sample| sample.abs() > 0.0));
    let frames = u64::try_from((before.len() + after.len()) / 2).expect("frames");
    spawn_blocking(move || {
        stream.stop();
        let status = stream.status();
        assert!(status.dropped_samples > 0);
        assert!(!status.is_live && status.last_error.is_none(), "{status:?}");
        wait_until_blocking(Duration::from_secs(10), "commit both rates", || {
            let Some(result) = recording.finish() else {
                return false;
            };
            let report = result.expect("recording");
            assert_eq!((report.frames, report.parts), (frames, 2));
            true
        })
        .expect("drain recording");
        assert_eq!(recording.status().sample_rate, rate.get());
    })
    .await
    .expect("drain both outputs");
    for (part, hz, expected) in [(1, SAMPLE_RATE, before), (2, rate.get(), after)] {
        let reader = store
            .open_resource(&key(&scope, part), None)
            .expect("committed WAV");
        let mut wav = pools().get::<u8>();
        reader.read_into(&mut wav).expect("read WAV");
        assert_eq!(&wav[24..28], &hz.to_le_bytes());
        assert!(
            wav[44..]
                .iter()
                .copied()
                .eq(expected.into_iter().flat_map(f32::to_le_bytes))
        );
    }
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn the_tap_keeps_feeding_across_a_device_route_restart() {
    let harness = playing_harness().await;
    let mut tap = harness
        .host()
        .attach_tap(Tap::Master, ROOMY_CAPACITY)
        .await
        .expect("enable mix tap");
    render_blocks(&harness, 2).await;
    assert!(!tap.drain().is_empty(), "the feed runs before the restart");

    harness
        .host()
        .invalidate_audio_route("mix tap route restart")
        .await
        .expect("invalidate the audio route");

    let rendered = render_blocks(&harness, 4).await;
    assert!(
        tap.writer_alive(),
        "a stream restart at the same rate keeps the producer"
    );
    assert_eq!(
        tap.drain(),
        rendered,
        "the same producer carries the mix rendered after the restart"
    );
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn mix_tap_overflow_drops_exactly_the_capacity_deficit() {
    const TIGHT_CAPACITY: usize = 2_048;

    let harness = playing_harness().await;
    let mut tap = harness
        .host()
        .attach_tap(Tap::Master, TIGHT_CAPACITY)
        .await
        .expect("enable mix tap");

    let rendered = render_blocks(&harness, BLOCKS).await;
    let tapped = tap.drain();

    assert_eq!(tapped.len(), TIGHT_CAPACITY, "the ring fills to capacity");
    assert_eq!(
        tapped,
        rendered[..TIGHT_CAPACITY],
        "what the ring holds is a contiguous prefix of the mix"
    );
    assert_eq!(
        tap.drops(),
        (rendered.len() - TIGHT_CAPACITY) as u64,
        "every sample the ring had no room for is counted"
    );
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn second_enable_is_rejected_and_disable_releases_the_writer() {
    let harness = playing_harness().await;
    let tap = harness
        .host()
        .attach_tap(Tap::Master, ROOMY_CAPACITY)
        .await
        .expect("enable mix tap");

    match harness
        .host()
        .attach_tap(Tap::Master, ROOMY_CAPACITY)
        .await
        .map(|_| ())
    {
        Err(PlayError::Session(SessionError::TapActive)) => {}
        other => panic!("a second consumer must be rejected, got {other:?}"),
    }
    assert!(tap.writer_alive());

    harness
        .host()
        .detach_tap(Tap::Master)
        .await
        .expect("disable mix tap");
    render_blocks(&harness, 2).await;
    assert!(
        !tap.writer_alive(),
        "disabling the tap must drop the producer so the consumer sees the feed end"
    );

    let re_enabled = harness
        .host()
        .attach_tap(Tap::Master, ROOMY_CAPACITY)
        .await
        .expect("re-enable mix tap after disable");
    assert!(re_enabled.writer_alive());
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn the_master_and_output_taps_run_together() {
    let harness = playing_harness().await;
    let mut master = harness
        .host()
        .attach_tap(Tap::Master, ROOMY_CAPACITY)
        .await
        .expect("master tap");
    let mut output = harness
        .host()
        .attach_tap(Tap::Output, ROOMY_CAPACITY)
        .await
        .expect("output tap beside the master tap");

    let rendered = render_blocks(&harness, BLOCKS).await;

    assert_eq!(
        master.drain(),
        rendered,
        "the master tap carries the limited mix"
    );
    assert_eq!(
        output.drain(),
        rendered,
        "the output tap carries what graph_out plays"
    );
    harness.close().await;
}

const PRODUCTION_FX_PROCESSORS: usize = 25;

struct ProcessorCounters {
    next: std::sync::atomic::AtomicUsize,
    calls: [std::sync::atomic::AtomicUsize; PRODUCTION_FX_PROCESSORS],
}

impl ProcessorCounters {
    fn new() -> Self {
        Self {
            next: std::sync::atomic::AtomicUsize::new(0),
            calls: std::array::from_fn(|_| std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn reset(&self) {
        for cell in &self.calls {
            cell.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn prepared(&self) -> usize {
        self.next.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn active_count(&self) -> usize {
        self.calls
            .iter()
            .filter(|cell| cell.load(std::sync::atomic::Ordering::Relaxed) > 0)
            .count()
    }
}

struct CountingEffect {
    inner: Box<dyn kithara::effects::DeckEffect>,
    counters: Arc<ProcessorCounters>,
    id: usize,
}

impl kithara::effects::DeckEffect for CountingEffect {
    delegate::delegate! {
        to self.inner {
            fn parameters(&self) -> &[kithara::effects::FxParamDescriptor];
            fn reset(&mut self);
            fn set(&mut self, change: kithara::effects::FxParamChange);
            fn tail_exhausted(&self) -> bool;
            fn update_sample_rate(&mut self, sample_rate: std::num::NonZeroU32);
        }
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        if let Some(cell) = self.counters.calls.get(self.id) {
            cell.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.inner.process(input, wet);
    }
}

struct CountingSlot<S> {
    inner: Arc<dyn kithara::effects::FxSlot<S>>,
    counters: Arc<ProcessorCounters>,
}

impl<S> kithara::effects::FxSlot<S> for CountingSlot<S> {
    delegate::delegate! {
        to self.inner {
            fn parameters(&self) -> Vec<kithara::effects::FxSlotParam>;
            fn parameters_at(&self, rate: std::num::NonZeroU32) -> Vec<kithara::effects::FxSlotParam>;
        }
    }

    fn prepare(
        &self,
        rate: std::num::NonZeroU32,
        max_rate: std::num::NonZeroU32,
        pools: &kithara::bufpool::PoolRegion<S>,
    ) -> Result<Box<dyn kithara::effects::DeckEffect>, kithara::effects::FxPrepareError> {
        let inner = self.inner.prepare(rate, max_rate, pools)?;
        let id = self
            .counters
            .next
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Box::new(CountingEffect {
            inner,
            counters: Arc::clone(&self.counters),
            id,
        }))
    }
}

#[kithara::test(tokio, platform = all)]
#[case::rate_48k_block_128(48_000, 128)]
#[case::rate_48k_block_512(48_000, 512)]
#[case::rate_192k_block_512(192_000, 512)]
async fn production_group_fx_rack_four_sends_and_sixteen_inserts_meet_realtime_deadline(
    #[case] rate_hz: u32,
    #[case] block_frames: u32,
) {
    run_production_group_fx_rack_stress(rate_hz, block_frames, true).await;
}

#[kithara::test(tokio, platform = all)]
async fn production_group_fx_rack_four_sends_and_sixteen_inserts_functional_at_768k_ceiling() {
    run_production_group_fx_rack_stress(768_000, 512, false).await;
}

fn write_quarter_wav(rate_hz: u32, n: usize) -> (kithara_test_utils::TestTempDir, String) {
    let (dir, pcm) = (
        kithara_test_utils::TestTempDir::new(),
        0.25_f32.to_le_bytes().repeat(256 * n),
    );
    let d = u32::try_from(pcm.len()).expect("wav");
    let [w, fmt, dat] = [*b"WAVE", *b"fmt ", *b"data"].map(u32::from_le_bytes);
    let h0 = [36 + d, w, fmt, 16, 0x0002_0003];
    let h1 = [rate_hz, rate_hz * 8, 0x0020_0008, dat, d];
    let mut wav = b"RIFF".to_vec();
    for word in h0.into_iter().chain(h1) {
        wav.extend_from_slice(&word.to_le_bytes());
    }
    wav.extend_from_slice(&pcm);
    let wav_path = dir.path().join("quarter.wav");
    std::fs::write(&wav_path, wav).expect("wav");
    let src = wav_path.to_string_lossy().into_owned();
    (dir, src)
}

fn counted_production_rack(
    rate: std::num::NonZeroU32,
    max_rate: std::num::NonZeroU32,
    counters: &Arc<ProcessorCounters>,
) -> kithara::host::FxRack<kithara_test_utils::bufpool::TestPools> {
    kithara::host::production_fx_rack::<kithara_test_utils::bufpool::TestPools>(rate, max_rate)
        .into_iter()
        .map(|inner| -> Arc<dyn kithara::effects::FxSlot<_>> {
            Arc::new(CountingSlot {
                inner,
                counters: Arc::clone(counters),
            })
        })
        .collect()
}

type StressPools = kithara_test_utils::bufpool::TestPools;
type StressControl = kithara::queue::QueueControl<StressPools>;
type StressOwned = kithara::host::HostOwned<kithara::queue::Queue<StressPools>>;

fn all_finite(take: &[f32]) -> bool {
    take.iter().all(|sample| sample.is_finite())
}

fn finite_and_sounds(take: &[f32]) -> bool {
    all_finite(take) && sounds(take)
}

fn loaded_block_ok(step: usize, chunk: &[f32]) -> bool {
    let audible = if step < 6 {
        sounds(chunk)
    } else {
        chunk.iter().any(|sample| sample.abs() > 1e-4)
    };
    all_finite(chunk) && audible
}

async fn assert_idle_production_rack(h: &OfflinePlayer, rate_hz: u32) {
    use kithara::play::{DeckParameter, FxTarget};

    let rack = h.host().fx_snapshot().await;
    let counts: Vec<_> = rack
        .rack()
        .iter()
        .map(|slot| slot.params().count())
        .collect();
    assert_eq!(counts, vec![3, 3, 4, 4, 3]);
    assert_eq!(
        rack.value(Rack(1), 0),
        Some((f64::from(rate_hz) * 0.375).round())
    );
    let deck = h.deck_snapshot();
    for unit in 0..counts.len() {
        let parameter = deck.parameter(DeckParameter::Fx {
            unit,
            target: FxTarget::Route,
        });
        assert_eq!(parameter.expect("r").value(), Some(0.0));
    }
}

async fn play_companion_decks(
    h: &OfflinePlayer,
    src: &str,
) -> (Vec<StressOwned>, Vec<StressControl>) {
    use kithara::queue::{Queue, QueueConfig, Transition};
    use kithara_integration_tests::offline::append_source_loaded;

    let (mut extras, mut controls) = (Vec::with_capacity(3), vec![h.player().clone()]);
    for _ in 0..3 {
        let prep = h.resource_prep().clone();
        let queue = Queue::new(QueueConfig::builder().prep(prep).build());
        let owned = h.insert(queue).await;
        let control = owned.control().clone();
        let id = append_source_loaded(h, &control, src.to_owned()).await;
        h.run(&control, move |queue| {
            queue.select(id, Transition::None).expect("select");
            queue.play();
        })
        .await;
        controls.push(control);
        extras.push(owned);
    }
    (extras, controls)
}

async fn route_decks(h: &OfflinePlayer, controls: &[StressControl], knob: RouteKnob, what: &str) {
    for control in controls {
        let routed = (0..5)
            .map(|unit| DeckFxChange::Route { unit, value: knob })
            .collect::<Vec<_>>();
        h.run(control, move |queue| queue.fx(When::Next, routed))
            .await
            .expect(what);
    }
}

async fn tick_decks(h: &OfflinePlayer, controls: &[StressControl]) {
    use kithara::queue::QueueControl;

    for control in controls {
        h.run(control, QueueControl::tick).await.expect("tick");
    }
}

async fn arm_delay_feedback(h: &OfflinePlayer, block_frames: u32) {
    use kithara::{
        play::{CurveShape, DeckParameter, DeckProgram, FxTarget, ParameterKnot},
        signal::SessionFrame,
    };

    let pos = i64::try_from(h.host().position()).expect("f");
    let block = i64::from(block_frames);
    let start = SessionFrame::new(pos + block);
    let end = SessionFrame::new(pos + 5 * block);
    let start_knot = ParameterKnot::new(start, 0.2, CurveShape::LINEAR).expect("s");
    let end_knot = ParameterKnot::new(end, 0.7, CurveShape::HOLD).expect("e");
    let programs = vec![
        DeckProgram::new(
            DeckParameter::Fx {
                unit: 1,
                target: FxTarget::Param(1),
            },
            vec![start_knot, end_knot],
        )
        .expect("p"),
    ];
    h.with_queue(move |queue| queue.deck_programs(programs))
        .await
        .expect("p");
}

async fn mute_decks(h: &OfflinePlayer, controls: &[StressControl]) {
    use kithara::play::DeckMixSettingsChange;

    for control in controls {
        let mute = DeckMixSettingsChange::Volume(0.0.into());
        h.run(control, move |queue| queue.mix(When::Next, mute))
            .await
            .expect("v");
    }
}

fn median_duration(
    samples: &mut [kithara::platform::time::Duration],
) -> kithara::platform::time::Duration {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

async fn sample_loaded_rack(
    h: &OfflinePlayer,
    controls: &[StressControl],
    counters: &ProcessorCounters,
    frames: usize,
) -> (
    kithara::platform::time::Duration,
    kithara::platform::time::Duration,
) {
    counters.reset();
    let (first_elapsed, first_chunk) = h.host().render_cpu_elapsed(frames).await;
    tick_decks(h, controls).await;
    assert_eq!(
        counters.active_count(),
        PRODUCTION_FX_PROCESSORS,
        "all 5 SEND and 20 INSERT processors must execute simultaneously in the measured block"
    );
    assert!(finite_and_sounds(&first_chunk));
    let mut loaded_callbacks = Vec::with_capacity(6);
    let mut muted_callbacks = Vec::with_capacity(8);
    loaded_callbacks.push(first_elapsed);
    for step in 1..14 {
        if step == 6 {
            mute_decks(h, controls).await;
        }
        let (elapsed, chunk) = h.host().render_cpu_elapsed(frames).await;
        tick_decks(h, controls).await;
        assert!(loaded_block_ok(step, &chunk));
        if step < 6 {
            loaded_callbacks.push(elapsed);
        } else {
            muted_callbacks.push(elapsed);
        }
    }
    // Separate phase medians filter out single-block OS scheduler preemptions on
    // shared CI runners while strictly enforcing both loaded and muted DSP cost.
    (
        median_duration(&mut loaded_callbacks),
        median_duration(&mut muted_callbacks),
    )
}

async fn assert_callback_within_budget(
    rate: std::num::NonZeroU32,
    phase_medians: (
        kithara::platform::time::Duration,
        kithara::platform::time::Duration,
    ),
    rate_hz: u32,
    block_frames: u32,
) {
    use kithara::{host::DEFAULT_MAX_SAMPLE_RATE, platform::time::Duration};

    let budget = Duration::from_secs_f64(f64::from(block_frames) / f64::from(rate_hz));
    assert!(
        rate <= DEFAULT_MAX_SAMPLE_RATE,
        "realtime callback deadline qualification applies up to DEFAULT_MAX_SAMPLE_RATE"
    );
    let (loaded_median, muted_median) = phase_medians;
    tracing::info!(
        rate_hz,
        block_frames,
        ?loaded_median,
        ?muted_median,
        ?budget,
        "production rack callback phase medians"
    );
    if cfg!(target_os = "android")
        && kithara::platform::tokio::task::spawn_sync(|| {
            std::process::Command::new("/system/bin/getprop")
                .arg("ro.boot.qemu")
                .output()
                .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"1")
        })
        .await
        .expect("read Android boot properties")
    {
        tracing::info!("Android emulator timings cannot qualify a realtime deadline");
        return;
    }
    // RTSan and llvm-cov instrumentation multiply the callback's CPU cost, so an
    // instrumented build cannot qualify a realtime deadline.
    for (phase, median_callback) in [("loaded", loaded_median), ("muted", muted_median)] {
        assert!(
            cfg!(any(coverage, rtsan)) || median_callback < budget,
            "{phase} median callback {median_callback:?} >= {budget:?} at {rate_hz} Hz / {block_frames} frames"
        );
    }
}

async fn run_production_group_fx_rack_stress(
    rate_hz: u32,
    block_frames: u32,
    enforce_deadline: bool,
) {
    use std::num::{NonZeroU32, NonZeroUsize};

    use kithara::{
        host::{DEFAULT_MAX_SAMPLE_RATE, HostConfig, HostSettings},
        warp::WarpConfig,
    };
    use kithara_test_utils::bufpool::pools;

    let rate = NonZeroU32::new(rate_hz).expect("rate");
    let block = NonZeroU32::new(block_frames).expect("block");
    let max_rate = rate.max(DEFAULT_MAX_SAMPLE_RATE);
    let frames = usize::try_from(block_frames).expect("block");
    let quantum = NonZeroUsize::try_from(block).expect("quantum");
    let warp = WarpConfig::builder().render_quantum_frames(quantum).build();
    let opts = OfflinePlayerOptions::builder()
        .block_on_underrun(true)
        .warp(warp)
        .build();
    let settings = HostSettings::builder().sample_rate(rate).build();
    let counters = Arc::new(ProcessorCounters::new());
    let cfg = HostConfig::offline(pools())
        .fx_rack(counted_production_rack(rate, max_rate, &counters))
        .max_sample_rate(max_rate)
        .max_block_frames(block)
        .settings(settings)
        .build();
    let (_dir, src) = write_quarter_wav(rate_hz, frames);
    let player = OfflinePlayer::with_options(opts, cfg).await;
    let h = play_source(player, src.clone().into()).await;
    assert_idle_production_rack(&h, rate_hz).await;
    let (extras, controls) = play_companion_decks(&h, &src).await;
    assert_eq!(
        counters.prepared(),
        PRODUCTION_FX_PROCESSORS,
        "5 SEND plus 20 INSERT processors must be prepared"
    );
    let send = RouteKnob::checked(-0.65).expect("k");
    let insert = RouteKnob::checked(0.65).expect("k");
    route_decks(&h, &controls, send, "send").await;
    let prefill = h.render(4 * frames).await;
    assert!(finite_and_sounds(&prefill));
    tick_decks(&h, &controls).await;
    arm_delay_feedback(&h, block_frames).await;
    let updates = [
        (0, 0, 2.4),
        (1, 0, 2_400.0),
        (2, 1, 1.8),
        (3, 0, 1.5),
        (4, 0, 0.05),
    ]
    .map(|(slot, index, value)| FxSlotChange::new(Rack(slot), index, value));
    set_slot_fx(&h, updates.to_vec(), "update all five production slots").await;
    route_decks(&h, &controls, insert, "insert").await;
    let insert_prefill = h.render(frames).await;
    assert!(finite_and_sounds(&insert_prefill));
    tick_decks(&h, &controls).await;
    let phase_medians = sample_loaded_rack(&h, &controls, &counters, frames).await;
    if enforce_deadline {
        assert_callback_within_budget(rate, phase_medians, rate_hz, block_frames).await;
    }
    assert_eq!(h.metrics().underruns(), 0);
    drop(extras);
    h.close().await;
}
