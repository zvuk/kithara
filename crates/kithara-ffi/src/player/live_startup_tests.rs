use kithara::{
    decode::DecoderBackend,
    platform::{
        sync::{Arc, mpsc},
        time::Duration,
    },
    stream::ContainerFormat,
};
use kithara_integration_tests::hls_fixture::live::LiveRadio;
use kithara_test_utils::wait_until;

use crate::{
    config::FfiPlayerConfig,
    item::AudioPlayerItem,
    native::session::{FfiRealtimeOutput, set_host_output},
    observer::SeekCallback,
    player::AudioPlayer,
    types::FfiItemConfig,
};

struct Completion(mpsc::Sender<bool>);

impl SeekCallback for Completion {
    fn on_complete(&self, finished: bool) {
        let _ = self.0.send(finished);
    }
}

// NSURLSession and the autonomous output pacer use OS clocks.
#[kithara::test(platform = apple, tokio, multi_thread, flash(false), timeout(Duration::from_secs(30)))]
#[case::direct(0)]
#[case::zero_during_load(1)]
#[case::repeated_zero_during_load(3)]
async fn live_insert_starts_without_explicit_selection(#[case] seeks: usize) {
    assert_eq!(DecoderBackend::default(), DecoderBackend::Apple);
    let radio = LiveRadio::new(false, ContainerFormat::MpegTs).await;
    radio.advance(12);
    set_host_output(FfiRealtimeOutput::Null).expect("select autonomous realtime output");
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("public player");
    let meter = player.open_output_meter().expect("observe rendered PCM");
    let item = AudioPlayerItem::new(FfiItemConfig::for_test(radio.url().as_str()));
    player.insert(item.clone(), None).expect("insert live item");
    let (sender, completed) = mpsc::channel();
    for _ in 0..seeks {
        player.seek(0.0, None, Arc::new(Completion(sender.clone())));
    }
    player.play();

    wait_until(Duration::from_secs(10), "autonomous live PCM", || {
        player.rate() == 1.0
            && player.current_time() > 0.25
            && meter.latest().is_some_and(|levels| levels.left > 0.01)
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "{error}; snapshot={:?}, item={:?}",
            player.snapshot(),
            item.state()
        )
    });
    for _ in 0..seeks {
        assert_eq!(completed.try_recv(), Ok(true), "initial seek must settle");
    }
    player.pause();
    wait_until(Duration::from_secs(2), "live pause", || {
        player.rate() == 0.0
    })
    .await
    .expect("pause is applied");
}
