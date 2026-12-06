use kithara::{
    decode::DecoderBackend,
    platform::{
        sync::{Arc, mpsc},
        time::Duration,
        tokio::task::spawn_sync,
    },
    stream::{AudioCodec, ContainerFormat},
};
use kithara_integration_tests::hls_fixture::live::LiveRadio;
use kithara_test_utils::wait_until_blocking;

use crate::{
    config::FfiPlayerConfig,
    item::AudioPlayerItem,
    native::session::{FfiRealtimeOutput, set_host_output},
    observer::{PlayerObserver, SeekCallback},
    player::AudioPlayer,
    types::{FfiItemConfig, FfiItemStatus, FfiPlayerEvent, FfiTrackStatus},
};

pub(super) struct Completion(pub(super) mpsc::Sender<bool>);

impl SeekCallback for Completion {
    fn on_complete(&self, finished: bool) {
        let _ = self.0.send(finished);
    }
}

pub(super) struct Events(pub(super) mpsc::Sender<FfiPlayerEvent>);

impl PlayerObserver for Events {
    fn on_event(&self, event: FfiPlayerEvent) {
        let _ = self.0.send(event);
    }
}

// NSURLSession and the autonomous output pacer use OS clocks.
#[kithara::test(platform = apple, tokio, multi_thread, flash(false), timeout(Duration::from_secs(30)))]
#[case::direct(0, false)]
#[case::zero_during_load(1, false)]
#[case::repeated_zero_during_load(3, false)]
#[case::zero_after_ready(1, true)]
async fn live_insert_starts_without_explicit_selection(
    #[case] seeks: usize,
    #[case] ready_first: bool,
) {
    assert_eq!(DecoderBackend::default(), DecoderBackend::Apple);
    let radio = LiveRadio::with_codec(false, AudioCodec::AacLc, ContainerFormat::MpegTs).await;
    radio.advance(12);
    spawn_sync(move || {
        set_host_output(FfiRealtimeOutput::Null).expect("select autonomous realtime output");
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("public player");
        let (events, received) = mpsc::channel();
        player.set_observer(Arc::new(Events(events)));
        let meter = player.open_output_meter().expect("observe rendered PCM");
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(radio.url().as_str()));
        player.insert(item.clone(), None).expect("insert live item");
        if ready_first {
            wait_until_blocking(Duration::from_secs(3), "paused live item readiness", || {
                item.state().status == FfiItemStatus::ReadyToPlay
            })
            .unwrap_or_else(|error| panic!("{error}; paused={:?}", player.snapshot()));
            assert_eq!(player.rate(), 0.0);
        }
        let mut completions = Vec::new();
        for _ in 0..seeks {
            let (sender, completed) = mpsc::channel();
            player.seek(0.0, None, Arc::new(Completion(sender)));
            completions.push(completed);
        }
        player.play();

        wait_until_blocking(Duration::from_secs(10), "autonomous live PCM", || {
            player.rate() == 1.0
                && player.current_time() > 0.25
                && meter.latest().is_some_and(|levels| levels.left > 0.01)
        })
        .unwrap_or_else(|error| {
            panic!(
                "{error}; snapshot={:?}, item={:?}",
                player.snapshot(),
                item.state()
            )
        });
        for (index, completed) in completions.into_iter().enumerate() {
            let finished = completed.try_recv().expect("every initial seek settles");
            if index + 1 == seeks {
                assert!(finished, "the latest initial seek succeeds");
            }
        }
        player.pause();
        wait_until_blocking(Duration::from_secs(2), "live pause", || {
            player.rate() == 0.0
        })
        .expect("pause is applied");

        radio.advance(24);
        player.stop();
        player.remove_all_items();
        let next = AudioPlayerItem::new(FfiItemConfig::for_test(radio.url().as_str()));
        player
            .insert(next.clone(), None)
            .expect("replace live item");
        let (sender, completed) = mpsc::channel();
        player.seek(0.0, None, Arc::new(Completion(sender)));
        player.play();
        wait_until_blocking(Duration::from_secs(3), "replacement live PCM", || {
            player
                .current_item()
                .is_some_and(|item| Arc::ptr_eq(&item, &next))
                && player.rate() == 1.0
                && player.current_time() > 0.25
                && meter.latest().is_some_and(|levels| levels.left > 0.01)
        })
        .unwrap_or_else(|error| panic!("{error}; replacement={:?}", player.snapshot()));
        assert_eq!(completed.try_recv(), Ok(true));
        assert_eq!(
            received
                .try_iter()
                .filter(|event| matches!(
                    event,
                    FfiPlayerEvent::TrackStatusChanged {
                        status: FfiTrackStatus::Loaded,
                        ..
                    }
                ))
                .count(),
            2,
            "initial and replacement item each announce readiness once"
        );
    })
    .await
    .expect("synchronous client operations complete");
}
