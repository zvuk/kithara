use std::convert::Infallible;

use ::kithara::{
    net::Headers,
    platform::{sync::Arc, time::Duration, tokio::sync::broadcast::error::TryRecvError},
    play::{CrossfadeCurve, CrossfadeLength::Seconds, CrossfadeSettings},
    queue::{QueueEvent, TrackStatus},
};
use kithara_app_library::{Playable, PlaybackChoice};
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, PrivateTestServer, TestServerHelper, packaged_ladder,
};
use kithara_test_fixtures::{assets, signal::rms};
use kithara_test_utils::{kithara, off_thread::OffThread};
use url::Url;

use super::{Command, Envelope, mock, tests::capture};
use crate::{
    analysis::fixtures::{constant_fifth_wav, constant_tenth_wav, long_wav},
    document::Config,
    gui::rig::Rig,
};

#[derive(Clone, Copy)]
enum Source {
    File,
    Http,
    Hls,
}

fn register_bytes(
    helper: &TestServerHelper,
    bytes: Vec<u8>,
    content_type: Option<&'static str>,
    name: &str,
) -> String {
    helper
        .register_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(bytes),
                content_type,
            },
            delivery: Delivery::Range,
        })
        .child_url(name)
        .to_string()
}

fn register_status(helper: &TestServerHelper, status: u16, name: &str) -> String {
    helper
        .register_behavior(FixtureBehavior {
            content: Content::Status(status),
            delivery: Delivery::Normal,
        })
        .child_url(name)
        .to_string()
}

fn make_playable(
    source: &str,
    title: String,
    identity: Option<String>,
    adaptive: bool,
) -> Playable {
    let mut track = Playable::new(source.to_owned());
    track.title = Some(title);
    if let Some(identity) = identity {
        track.identity = Some(identity);
        track.choices.push(PlaybackChoice {
            headers: Headers::default(),
            source: Url::parse(source).expect("the fixture source is a URL"),
            label: "High".to_owned(),
            adaptive,
        });
    }
    track
}

fn pump_engine(rig: &mut Rig) {
    mock::render(rig, 512);
    rig.engine.tick();
    rig.engine.publish();
    rig.frame();
}

fn load_onto_deck(rig: &mut Rig, track: &Playable, seq: u64) {
    rig.engine.apply(Envelope {
        seq,
        command: Command::LoadOntoDeck {
            deck: rig.deck("a"),
            track: Box::new(track.clone()),
            resolved: None,
        },
    });
}

fn wait_for_track_failure(rig: &mut Rig, source: &str) {
    let expected = crate::catalog::canonical_source(source);
    rig.until(
        "failed load settles in the deck queue",
        Rig::DEADLINE,
        pump_engine,
        |rig| {
            rig.queues[0].tracks().iter().any(|entry| {
                entry.url.as_deref() == Some(expected.as_str())
                    && matches!(entry.status, TrackStatus::Failed(_))
            })
        },
    );
}

fn settle_deck_load(rig: &mut Rig, track: &Playable, adaptive: bool) {
    let source = crate::catalog::canonical_source(&track.source);
    rig.until(
        "replacement enters the deck",
        Rig::DEADLINE,
        pump_engine,
        |rig| {
            rig.queues[0]
                .current()
                .is_some_and(|current| current.url.as_deref() == Some(source.as_str()))
        },
    );
    assert_eq!(
        rig.queues[0]
            .current()
            .expect("the source entered the deck")
            .metadata()
            .title,
        track.title,
        "replacement keeps catalogue metadata"
    );
    rig.until(
        "the UI echoes the replacement title",
        Rig::DEADLINE,
        Rig::frame,
        |rig| rig.text("deck.track.title@deck=a") == track.title,
    );
    let length = if adaptive {
        Duration::from_millis(200)
    } else {
        Duration::from_secs_f64(5.1)
    };
    let audio = capture(rig, length);
    assert!(audio.pcm.iter().all(|sample| sample.is_finite()));
    assert!(
        audio
            .pcm
            .as_chunks::<2048>()
            .0
            .iter()
            .all(|block| rms(block) > 0.001),
        "the replacement keeps rendering through the handover and after the outgoing fade"
    );
    assert!(
        rig.queues[0]
            .position_seconds()
            .is_some_and(|position| position > 0.05)
    );
    rig.frame();
    assert_eq!(rig.text("deck.track.title@deck=a"), track.title);
}

#[kithara::test(
    timeout(Long),
    native,
    tokio,
    tracing("kithara_app=debug,kithara_queue=debug,kithara_play=debug"),
    flash(false)
)]
#[case(false, Source::File)]
#[case(true, Source::File)]
#[case(false, Source::Http)]
#[case(true, Source::Http)]
#[case(false, Source::Hls)]
#[case(true, Source::Hls)]
async fn repeated_engine_loads_replace_the_same_deck(
    #[case] playing: bool,
    #[case] source: Source,
    constant_fifth_wav: String,
    constant_tenth_wav: String,
    long_wav: String,
) {
    let server = PrivateTestServer::start().await;
    let catalogue = !matches!(source, Source::File);
    let adaptive = matches!(source, Source::Hls);
    let sources = if adaptive {
        let mut sources = Vec::new();
        for _ in 0..3 {
            let hls = server
                .helper()
                .create_hls(packaged_ladder())
                .await
                .expect("register a real adaptive stream");
            sources.push(hls.master_url().to_string());
        }
        sources.try_into().expect("three adaptive tracks")
    } else if catalogue {
        [
            assets::fixed_constant_wav_cd_fifth_1323000(),
            assets::fixed_constant_wav_cd_tenth_1323000(),
            assets::sine_wav_a440_12s(),
        ]
        .map(|asset| {
            register_bytes(
                &server.helper(),
                asset.bytes().to_vec(),
                Some("audio/wav"),
                "track.wav",
            )
        })
    } else {
        [constant_fifth_wav, constant_tenth_wav, long_wav]
    };
    let rig = OffThread::spawn("engine-reload", || {
        let queue = Config::load(None, None)
            .expect("the baked nightly configuration loads")
            .queue();
        Ok::<_, Infallible>(Rig::playback_on(queue))
    })
    .await
    .expect("the offline engine starts");
    rig.call(move |rig| {
        assert!(rig.queues[0].tracks().is_empty());
        assert!(rig.queues[0].current().is_none());
        let tracks = sources
            .into_iter()
            .enumerate()
            .map(|(index, source)| {
                make_playable(
                    &source,
                    format!("Reload {index}"),
                    catalogue.then(|| format!("zvuk:track:{index}")),
                    adaptive,
                )
            })
            .collect::<Vec<_>>();

        for (seq, index) in [0, 1, 2, 0, 0].into_iter().enumerate() {
            if !playing {
                rig.queues[0].pause();
                rig.pump();
                rig.until(
                    "Pause lands before replacement",
                    Rig::DEADLINE,
                    |_| {},
                    |rig| !rig.queues[0].is_playing(),
                );
            } else if seq > 0 {
                let audio = capture(rig, Duration::from_millis(50));
                assert!(
                    rms(&audio.pcm) > 0.001,
                    "the outgoing track has actually rendered"
                );
            }
            load_onto_deck(
                rig,
                &tracks[index],
                u64::try_from(seq + 1).expect("fixture sequence"),
            );
            settle_deck_load(rig, &tracks[index], adaptive);
        }
        assert_eq!(
            rig.queues[0].tracks().len(),
            3,
            "reloading an identity does not append another entry"
        );

        load_onto_deck(rig, &tracks[1], 6);
        assert_eq!(
            rig.queues[0]
                .current()
                .expect("the earlier track stays current during preparation")
                .metadata()
                .title,
            tracks[0].title
        );
        load_onto_deck(rig, &tracks[2], 7);
        settle_deck_load(rig, &tracks[2], adaptive);
        assert_eq!(
            rig.applied_seq(),
            7,
            "the latest load also wins during preparation"
        );

        let queue = rig.queues[0].clone();
        let duration = queue
            .duration_seconds()
            .expect("the last track has a duration");
        let mut events = queue.subscribe::<QueueEvent>();
        queue
            .seek(duration - 0.01)
            .expect("seek near the last track's end");
        rig.until(
            "the last track ends and stops",
            Rig::DEADLINE,
            |_| {},
            |_| {
                loop {
                    match events.try_recv() {
                        Ok(event) if matches!(event.event, QueueEvent::QueueEnded) => return true,
                        Ok(_) => {}
                        Err(TryRecvError::Empty) => return false,
                        Err(error) => panic!("the queue end receipt is intact: {error}"),
                    }
                }
            },
        );
        assert!(!queue.is_playing());
        load_onto_deck(rig, &tracks[2], 8);
        settle_deck_load(rig, &tracks[2], adaptive);
        load_onto_deck(rig, &tracks[0], 9);
        settle_deck_load(rig, &tracks[0], adaptive);

        queue
            .set_crossfade_settings(
                CrossfadeSettings::new(Seconds(0.5), CrossfadeCurve::Linear, 1.0, 0.5)
                    .expect("overlapping crossfade"),
            )
            .expect("the deck accepts its crossfade");
        let mut events = queue.subscribe::<QueueEvent>();
        load_onto_deck(rig, &tracks[1], 10);
        rig.until(
            "a real crossfade starts before another reload",
            Rig::DEADLINE,
            |_| {},
            |_| {
                loop {
                    match events.try_recv() {
                        Ok(event) if matches!(event.event, QueueEvent::CrossfadeStarted { .. }) => {
                            return true;
                        }
                        Ok(_) => {}
                        Err(TryRecvError::Empty) => return false,
                        Err(error) => panic!("the crossfade receipt is intact: {error}"),
                    }
                }
            },
        );
        load_onto_deck(rig, &tracks[2], 11);
        settle_deck_load(rig, &tracks[2], adaptive);
        let audio = capture(rig, Duration::from_secs(1));
        assert!(
            rms(&audio.pcm) > 0.001,
            "the latest replacement sounds after its predecessor leaves"
        );
        assert!(rig.queues[1].tracks().is_empty(), "deck B is independent");
    })
    .await;
    rig.close().await;
}

#[kithara::test(
    native,
    tokio,
    tracing("kithara_app=debug,kithara_queue=debug,kithara_play=debug")
)]
async fn failed_deck_loads_do_not_block_subsequent_valid_loads() {
    let server = PrivateTestServer::start().await;
    let helper = server.helper();
    let bad_403_a = make_playable(
        &register_status(&helper, 403, "forbidden-a.mp3"),
        "Forbidden A".to_owned(),
        None,
        false,
    );
    let bad_404_a = make_playable(
        &register_status(&helper, 404, "missing-a.mp3"),
        "Missing A".to_owned(),
        None,
        false,
    );
    let corrupt = make_playable(
        &register_bytes(
            &helper,
            b"not-valid-audio-bytes".to_vec(),
            Some("audio/mpeg"),
            "corrupt.mp3",
        ),
        "Corrupt".to_owned(),
        None,
        false,
    );
    let bad_403_b = make_playable(
        &register_status(&helper, 403, "forbidden-b.mp3"),
        "Forbidden B".to_owned(),
        None,
        false,
    );
    let bad_404_b = make_playable(
        &register_status(&helper, 404, "missing-b.mp3"),
        "Missing B".to_owned(),
        None,
        false,
    );
    let valid_a = make_playable(
        &register_bytes(
            &helper,
            assets::fixed_constant_wav_cd_fifth_1323000()
                .bytes()
                .to_vec(),
            Some("audio/wav"),
            "valid-a.wav",
        ),
        "Valid A".to_owned(),
        Some("zvuk:track:1001".to_owned()),
        false,
    );
    let hls = helper
        .create_hls(packaged_ladder())
        .await
        .expect("register valid HLS stream");
    let valid_hls = make_playable(
        hls.master_url().as_str(),
        "Valid HLS".to_owned(),
        Some("zvuk:track:1002".to_owned()),
        true,
    );
    let valid_c = make_playable(
        &register_bytes(
            &helper,
            assets::fixed_constant_wav_cd_tenth_1323000()
                .bytes()
                .to_vec(),
            Some("audio/wav"),
            "valid-c.wav",
        ),
        "Valid C".to_owned(),
        Some("zvuk:track:1003".to_owned()),
        false,
    );

    let rig = OffThread::spawn("engine-error-recovery", || {
        let queue = Config::load(None, None)
            .expect("the baked nightly configuration loads")
            .queue();
        Ok::<_, Infallible>(Rig::playback_on(queue))
    })
    .await
    .expect("the offline engine starts");
    rig.call(move |rig| {
        load_onto_deck(rig, &bad_403_a, 1);
        wait_for_track_failure(rig, &bad_403_a.source);
        assert!(rig.queues[0].current().is_none());

        load_onto_deck(rig, &bad_404_a, 2);
        wait_for_track_failure(rig, &bad_404_a.source);
        assert!(rig.queues[0].current().is_none());

        load_onto_deck(rig, &corrupt, 3);
        wait_for_track_failure(rig, &corrupt.source);
        assert!(rig.queues[0].current().is_none());

        load_onto_deck(rig, &valid_a, 4);
        settle_deck_load(rig, &valid_a, false);

        load_onto_deck(rig, &bad_403_b, 5);
        wait_for_track_failure(rig, &bad_403_b.source);
        let valid_a_url = crate::catalog::canonical_source(&valid_a.source);
        assert_eq!(
            rig.queues[0]
                .current()
                .expect("playing track survives subsequent failed load")
                .url
                .as_deref(),
            Some(valid_a_url.as_str())
        );
        let audio = capture(rig, Duration::from_millis(200));
        assert!(
            rms(&audio.pcm) > 0.001,
            "playing track stays audible after failed load"
        );

        load_onto_deck(rig, &valid_hls, 6);
        settle_deck_load(rig, &valid_hls, true);

        load_onto_deck(rig, &bad_404_b, 7);
        load_onto_deck(rig, &valid_c, 8);
        settle_deck_load(rig, &valid_c, false);
        assert_eq!(rig.applied_seq(), 8);
        assert!(rig.queues[1].tracks().is_empty(), "deck B is independent");
    })
    .await;
    rig.close().await;
}
