#![cfg(any(target_os = "macos", target_os = "ios"))]

use ::kithara::{
    decode::DecoderBackend,
    platform::time::{self, Duration, Instant},
    queue::{QueueControl, TrackSource, Transition},
    stream::ContainerFormat,
};
use kithara_integration_tests::{
    bufpool_ext::pools,
    hls_fixture::live::LiveRadio,
    offline::{OfflinePlayer, OfflinePlayerOptions},
};
use kithara_test_fixtures::signal::rms;
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

const FRAMES: usize = 1024;

async fn block(player: &OfflinePlayer) -> Vec<f32> {
    let started = Instant::now();
    let pcm = player.render(FRAMES).await;
    time::sleep(
        Duration::from_secs_f64(FRAMES.to_f64().expect("block frames") / 44_100.0)
            .saturating_sub(started.elapsed()),
    )
    .await;
    pcm
}

#[kithara::test(platform = apple, tokio, multi_thread, timeout(Duration::from_secs(30)))]
#[case::advancing_sequence(false)]
#[case::fixed_sequence(true)]
async fn live_radio_pause_survives_refresh_and_station_switch(#[case] fixed_sequence: bool) {
    let radio = LiveRadio::new(fixed_sequence, ContainerFormat::Adts).await;
    let config = radio.resource_config(DecoderBackend::Apple, pools());
    let player = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .crossfade_duration(0.0)
            .build(),
        44_100,
    )
    .await;
    let id = player.load_config(config).await;
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut sounding_past_window = false;
    while player.position() < 4.0 {
        assert!(Instant::now() < deadline);
        radio.advance(player.position().floor().to_usize().expect("live position"));
        let pcm = block(&player).await;
        if player.position() > 3.0 && rms(&pcm) > 0.01 {
            sounding_past_window = true;
        }
    }
    assert!(sounding_past_window);
    assert_eq!(player.player().current().map(|track| track.id), Some(id));
    player.with_queue(QueueControl::pause).await;
    for _ in 0..4 {
        block(&player).await;
    }
    assert_eq!(player.player().rate(), 0.0);
    let paused = player.position();
    radio.advance(4);
    let deadline = Instant::now() + Duration::from_secs(3);
    while radio.served_window() < 4 {
        assert!(Instant::now() < deadline);
        assert_eq!(rms(&block(&player).await), 0.0);
        assert_eq!(player.player().rate(), 0.0);
        assert_eq!(player.position(), paused);
    }
    for _ in 0..8 {
        assert_eq!(rms(&block(&player).await), 0.0);
        assert_eq!(player.player().rate(), 0.0);
        assert_eq!(player.position(), paused);
    }
    player.with_queue(QueueControl::play).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while player.position() < paused + 0.2 {
        assert!(Instant::now() < deadline);
        block(&player).await;
    }
    assert!(rms(&block(&player).await) > 0.01);
    assert_eq!(player.player().rate(), 1.0);

    let next = player
        .with_queue(|queue| {
            queue
                .append(TrackSource::from(
                    kithara_test_fixtures::assets::marked_sine_wav_a440_6s()
                        .path()
                        .expect("fixture file")
                        .to_string_lossy()
                        .into_owned(),
                ))
                .expect("append next station")
        })
        .await;
    player
        .with_queue(move |queue| queue.select(next, Transition::Crossfade))
        .await
        .expect("switch station");
    let deadline = Instant::now() + Duration::from_secs(3);
    while player.player().current().map(|track| track.id) != Some(next) {
        assert!(Instant::now() < deadline);
        block(&player).await;
    }
    let mut peak = 0.0_f32;
    for _ in 0..8 {
        peak = peak.max(rms(&block(&player).await));
    }
    assert!(peak > 0.01);
    assert_eq!(player.player().current().map(|track| track.id), Some(next));
    player.close().await;
}
