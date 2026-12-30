use kithara::{
    beat::{BeatGridModel, BeatGridState, GridBeat, RawBeatGrid, SCHEMA_VERSION},
    command::When,
    host::{HostCommand, HostConfig, HostSettingsChange},
    link::{
        GridAnswer, LinkedConfig, LinkedFactory, LinkedHost, LinkedHostCommand, LinkedHostConfig,
        SyncStatus,
    },
    platform::{
        sync::{Arc, Mutex},
        time::{self, Duration},
    },
    play::{PlayWorker, PlayWorkerConfig, ResourcePrep, TrackStatus},
    queue::{Queue, QueueConfig, TrackSource, Transition},
};
use kithara_integration_tests::{
    offline::{
        OfflineHostHarness,
        linked::{LinkObservation, LinkedOwner, ObservedFactory},
    },
    waits::wait_for_loader_done,
};
use kithara_test_fixtures::assets;
use kithara_test_utils::bufpool::{TestPools, pools};

#[kithara::test(tokio, timeout(Long))]
async fn sync_keeps_the_alignment_sequence_on_the_deck() {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region.clone()).build());
    let config = HostConfig::offline(region).build();
    let observation = Arc::new(Mutex::new(LinkObservation::default()));
    let factory = LinkedFactory::new(
        LinkedConfig::builder()
            .inner(ObservedFactory::new(observation.clone()))
            .trajectory(config.settings().trajectory())
            .build(),
    );
    let queue = Queue::new(
        QueueConfig::with_factory(factory)
            .prep(ResourcePrep::builder().worker(worker).build())
            .build(),
    );
    let host: OfflineHostHarness<TestPools, LinkedOwner<TestPools>> =
        OfflineHostHarness::layered(config, None, |core| {
            LinkedHost::new(LinkedHostConfig::builder().inner(core).build())
        })
        .await
        .expect("offline linked Host");
    let player = host
        .insert_linked(queue, observation)
        .await
        .expect("linked deck");
    let deck = player.id();
    let control = player.control().clone();
    let asset = assets::signal_wav_sine440_60s();
    let path = asset
        .path()
        .expect("sine fixture")
        .to_string_lossy()
        .into_owned();
    let item = host
        .run(move || {
            let item = control.append(TrackSource::Uri(path)).expect("append sine");
            control.select(item, Transition::None).expect("select sine");
            control.play();
            item
        })
        .await;
    wait_for_loader_done(player.control(), item, Duration::from_secs(30))
        .await
        .expect("loaded sine");
    for block in 0..40 {
        if player.track_snapshot(item).is_some_and(|s| {
            matches!(s.track.status, TrackStatus::Playing { .. })
                && s.track.consumed_epoch.is_some()
        }) {
            break;
        }
        assert!(block < 39, "the deck consumes PCM");
        let _ = host.render(512).await;
        time::sleep(Duration::from_millis(12)).await;
    }
    let model = BeatGridModel::try_from(RawBeatGrid {
        schema_version: SCHEMA_VERSION,
        model_id: "sync".into(),
        revision: 1,
        state: BeatGridState::Final,
        duration: None,
        bpm: 120.0,
        beats: (0..32u32)
            .map(|i| GridBeat {
                at: f64::from(i) * 0.5,
                ordinal: i64::from(i),
            })
            .collect(),
        meter: None,
    })
    .expect("regular grid");
    host.with(move |h| {
        let answer = GridAnswer {
            item,
            model: Ok(model),
        };
        h.ask(LinkedHostCommand::Grid { deck, answer })
            .expect("grid accepted");
        assert!(matches!(
            h.ask(LinkedHostCommand::Sync { deck, on: true }),
            Ok(None)
        ));
        assert!(h.unsettled().is_empty());
        let change = HostSettingsChange::LimiterEnabled(false);
        let edit = h
            .ask(HostCommand::Configure(change, When::Next))
            .expect("limiter accepted")
            .expect("queued limiter");
        assert_eq!(h.unsettled(), [edit]);
    })
    .await;
    player.observe(|view| {
        let request = view.sync_requests.last().expect("SYNC reached the deck");
        let seq = request.seq.expect("queued alignment");
        assert!(
            view.speeds
                .iter()
                .any(|s| s.seq == seq && s.landing.is_some())
        );
        assert!(matches!(
            request.tracks[0].sync,
            SyncStatus::Scheduled { .. }
        ));
    });
    drop(player);
    host.close().await;
}
