use std::convert::Infallible;

use ::kithara::{
    net::Headers,
    platform::{sync::Arc, time::Duration, tokio::sync::broadcast::error::TryRecvError},
    play::{CrossfadeCurve, CrossfadeLength::Seconds, CrossfadeSettings},
    queue::QueueEvent,
};
use kithara_app_library::{Playable, PlaybackChoice};
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, PrivateTestServer, packaged_ladder,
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

#[kithara::test(
    native,
    tokio,
    tracing("kithara_app=debug,kithara_queue=debug,kithara_play=debug")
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
            server
                .helper()
                .register_behavior(FixtureBehavior {
                    content: Content::StaticBytes {
                        bytes: Arc::new(asset.bytes().to_vec()),
                        content_type: Some("audio/wav"),
                    },
                    delivery: Delivery::Range,
                })
                .child_url("track.wav")
                .to_string()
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
                let mut track = Playable::new(source.clone());
                track.title = Some(format!("Reload {index}"));
                if catalogue {
                    track.identity = Some(format!("zvuk:track:{index}"));
                    track.choices.push(PlaybackChoice {
                        headers: Headers::default(),
                        source: Url::parse(&source).expect("the fixture source is a URL"),
                        label: "High".to_owned(),
                        adaptive,
                    });
                }
                track
            })
            .collect::<Vec<_>>();

        let load = |rig: &mut Rig, index: usize, seq| {
            rig.engine.apply(Envelope {
                seq,
                command: Command::LoadOntoDeck {
                    deck: rig.deck("a"),
                    track: Box::new(tracks[index].clone()),
                    resolved: None,
                },
            });
        };
        let settle = |rig: &mut Rig, index: usize| {
            let source = crate::catalog::canonical_source(&tracks[index].source);
            rig.until(
                &format!("replacement {index} enters the deck"),
                Rig::DEADLINE,
                |rig| {
                    mock::render(rig, 512);
                    rig.engine.tick();
                    rig.engine.publish();
                    rig.frame();
                },
                |rig| {
                    rig.queues[0]
                        .current()
                        .is_some_and(|track| track.url.as_deref() == Some(source.as_str()))
                },
            );
            assert_eq!(
                rig.queues[0]
                    .current()
                    .expect("the source entered the deck")
                    .metadata()
                    .title,
                tracks[index].title,
                "replacement {index} keeps catalogue metadata"
            );
            rig.until(
                "the UI echoes the replacement title",
                Rig::DEADLINE,
                Rig::frame,
                |rig| rig.text("deck.track.title@deck=a") == tracks[index].title,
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
            assert_eq!(rig.text("deck.track.title@deck=a"), tracks[index].title);
        };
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
            load(
                rig,
                index,
                u64::try_from(seq + 1).expect("fixture sequence"),
            );
            settle(rig, index);
        }
        assert_eq!(
            rig.queues[0].tracks().len(),
            3,
            "reloading an identity does not append another entry"
        );

        load(rig, 1, 6);
        assert_eq!(
            rig.queues[0]
                .current()
                .expect("the earlier track stays current during preparation")
                .metadata()
                .title,
            tracks[0].title
        );
        load(rig, 2, 7);
        settle(rig, 2);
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
        load(rig, 2, 8);
        settle(rig, 2);
        load(rig, 0, 9);
        settle(rig, 0);

        queue
            .set_crossfade_settings(
                CrossfadeSettings::new(Seconds(0.5), CrossfadeCurve::Linear, 1.0, 0.5)
                    .expect("overlapping crossfade"),
            )
            .expect("the deck accepts its crossfade");
        let mut events = queue.subscribe::<QueueEvent>();
        load(rig, 1, 10);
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
        load(rig, 2, 11);
        settle(rig, 2);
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
