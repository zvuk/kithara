use std::{borrow::Cow, convert::Infallible, mem};

use ::kithara::{
    host::HostSettingsControl,
    net::Headers,
    platform::{
        sync::Arc,
        tokio::{
            sync::{broadcast::error::TryRecvError, watch},
            task,
        },
    },
    play::{CrossfadeCurve, CrossfadeLength::Seconds, CrossfadeSettings},
    queue::{QueueEvent, TrackStatus},
    ui::{
        module::IconName,
        render::{
            ReadValue, Reads, TableCell, TableRow, UiEvent, Walk, WriteValue,
            fonts::{SANS, load_once},
        },
    },
};
use iced::{
    Event, Point, Renderer, Size, Theme,
    advanced::{
        clipboard,
        renderer::{Headless, Style},
    },
    mouse::{self, Button, Cursor},
};
use iced_runtime::{UserInterface, user_interface::Cache};
use kithara_app_library::{BranchNode, LibrarySource, PageStatus, Playable, PlaybackChoice};
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, PrivateTestServer, packaged_ladder,
};
use kithara_test_fixtures::assets;
use kithara_test_utils::{kithara, off_thread::OffThread};
use url::Url;

use super::{
    library::{Library, listed},
    message::Message,
    reads::ReadRoot,
    rig::Rig,
    ui::settle,
    view,
};
use crate::{
    analysis::{
        AnalysisHandle, Request, TrackArtifacts,
        fixtures::{self, constant_fifth_wav, constant_tenth_wav, long_wav},
    },
    document::Config,
};

struct Tracks {
    branch: BranchNode,
    tracks: Vec<Playable>,
}

impl Tracks {
    fn new(tracks: Vec<Playable>) -> Self {
        let mut branch = BranchNode::new("startup", "Reload tracks".to_owned(), IconName::Playlist);
        branch.page = true;
        branch.count = u32::try_from(tracks.len()).ok();
        Self { branch, tracks }
    }
}

impl LibrarySource for Tracks {
    fn capabilities(&self) -> kithara_app_library::SourceCapabilities {
        kithara_app_library::SourceCapabilities::default()
    }

    fn analysis_key(&self, _row: usize) -> Option<&str> {
        None
    }

    fn branch(&self) -> &BranchNode {
        &self.branch
    }

    fn expand(&mut self, _node: &str) {}

    fn id(&self) -> &str {
        "startup"
    }

    fn row_key(&self, row: usize) -> Option<&str> {
        self.tracks.get(row).map(|track| track.source.as_str())
    }

    fn rows(&self, selected: Option<&str>) -> Vec<TableRow<'_>> {
        self.tracks
            .iter()
            .map(|track| {
                TableRow::new(
                    vec![TableCell::text(
                        "title",
                        track.title.as_deref().expect("fixture title"),
                    )],
                    selected == Some(track.source.as_str()),
                )
                .with_drag(Cow::Owned(track.clone().into()))
            })
            .collect()
    }

    fn select(&mut self, _node: &str) {}

    fn status(&self) -> PageStatus {
        PageStatus::Ready
    }

    fn tick(&mut self) {}
}

struct Immediate {
    cache: Cache,
    renderer: Renderer,
}

impl Immediate {
    fn new() -> Self {
        load_once().expect("toolkit fonts load");
        Self {
            cache: Cache::default(),
            renderer: futures::executor::block_on(Renderer::new(
                SANS,
                14.0.into(),
                Some("tiny-skia"),
            ))
            .expect("the immediate host has its software renderer"),
        }
    }

    fn drop(&mut self, rig: &mut Rig, row: usize) -> UiEvent {
        let from = self.row(rig, row);
        let over = Point::new(300.0, 250.0);
        let move_to = |at| (Event::Mouse(mouse::Event::CursorMoved { position: at }), at);
        let dropped = self.events(
            rig,
            &[
                move_to(from),
                (
                    Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
                    from,
                ),
                move_to(Point::new(from.x + 16.0, from.y)),
                move_to(Point::new(300.0, 500.0)),
                move_to(over),
                (
                    Event::Mouse(mouse::Event::ButtonReleased(Button::Left)),
                    over,
                ),
            ],
        );
        let [load] = dropped
            .try_into()
            .expect("one drop must publish one load write");
        assert!(matches!(&load, UiEvent::Write { key, .. } if key == "deck.queue.load@deck=a"));
        load
    }

    fn event(&mut self, rig: &mut Rig, event: Event, at: Point) -> Vec<UiEvent> {
        self.events(rig, &[(event, at)])
    }

    fn events(&mut self, rig: &mut Rig, events: &[(Event, Point)]) -> Vec<UiEvent> {
        let mut messages = Vec::new();
        let mut interface = UserInterface::build(
            view::view(&rig.ui, rig.ui.window_id),
            Size::new(1440.0, 900.0),
            mem::take(&mut self.cache),
            &mut self.renderer,
        );
        for (event, at) in events {
            interface.update(
                std::slice::from_ref(event),
                Cursor::Available(*at),
                &mut self.renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            interface.draw(
                &mut self.renderer,
                &Theme::Dark,
                &Style::default(),
                Cursor::Available(*at),
            );
        }
        self.cache = interface.into_cache();
        messages
            .into_iter()
            .filter_map(|message| {
                let Message::Ui(published) = message else {
                    panic!("the document publishes UI events")
                };
                let observed = settle(&mut rig.ui, published.clone());
                rig.message(Message::Ui(published));
                observed
            })
            .collect()
    }

    fn move_to(&mut self, rig: &mut Rig, at: Point) -> Vec<UiEvent> {
        self.event(
            rig,
            Event::Mouse(mouse::Event::CursorMoved { position: at }),
            at,
        )
    }

    fn row(&mut self, rig: &mut Rig, row: usize) -> Point {
        for y in (600_u16..880).step_by(8) {
            let at = Point::new(400.0, f32::from(y));
            self.move_to(rig, at);
            self.event(
                rig,
                Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
                at,
            );
            let events = self.event(
                rig,
                Event::Mouse(mouse::Event::ButtonReleased(Button::Left)),
                at,
            );
            if events.iter().any(|event| {
                matches!(event,
                UiEvent::Write { key, value: WriteValue::Index(index) }
                    if key == "source.select@source=startup" && *index == row)
            }) {
                return at;
            }
        }
        panic!("the shipped library must expose row {row}");
    }
}

fn drop_track(window: &mut Immediate, rig: &mut Rig, row: usize, track: &Playable) {
    let load = window.drop(rig, row);
    let UiEvent::Write {
        key,
        value: WriteValue::Record(record),
    } = load
    else {
        panic!("the pointer drop publishes a track record");
    };
    assert_eq!(key, "deck.queue.load@deck=a");
    assert_eq!(
        &Playable::try_from(record).expect("valid drag record"),
        track
    );
}

fn loaded(rig: &mut Rig, track: &Playable, previous_wave: &mut Option<u64>, adaptive: bool) {
    let source = crate::catalog::canonical_source(&track.source);
    rig.until(
        "the dropped track replaces the occupied deck",
        Rig::DEADLINE,
        |rig| {
            rig.pump();
            rig.frame();
        },
        |rig| {
            rig.queues[0].current().is_some_and(|current| {
                current.url.as_deref() == Some(source.as_str())
                    && rig.text("deck.track.title@deck=a") == track.title
            })
        },
    );
    let current = rig.queues[0].current().expect("the drop becomes current");
    assert_eq!(current.metadata().title, track.title);
    let shown = rig.ui.snapshot.lettered("a").expect("deck A");
    assert_eq!(
        shown.tracks[shown.current_track_index.expect("shown track")].id,
        current.id
    );
    rig.until("the replacement publishes its waveform", Rig::DEADLINE, Rig::frame, |rig| {
        matches!(Walk::new(&ReadRoot::new(&rig.ui)).get("deck.playback.waveform@deck=a"),
            Some(ReadValue::Waveform(wave)) if !wave.buckets.is_empty() && *previous_wave != Some(wave.revision))
    });
    *previous_wave = Some({
        let root = ReadRoot::new(&rig.ui);
        let reads = Walk::new(&root);
        let Some(ReadValue::Waveform(wave)) = reads.get("deck.playback.waveform@deck=a") else {
            panic!("the loaded deck exposes its waveform");
        };
        wave.revision
    });
    let rate = u64::from(crate::engine::mock::host(rig).sample_rate().get());
    let frames = if adaptive { rate / 5 } else { rate * 6 };
    let mut audio = crate::mock::Capture::default();
    crate::engine::mock::render_into(rig, frames, &mut audio);
    assert!(audio.samples().iter().all(|sample| sample.is_finite()));
    assert!(
        audio.samples()[audio.samples().len() - 4096..]
            .iter()
            .any(|sample| sample.abs() > 0.001),
        "the replacement renders audio"
    );
}

fn make_gui_track(
    source: &str,
    title: String,
    identity: Option<String>,
    adaptive: bool,
) -> Playable {
    let mut track = Playable::new(source.to_owned());
    track.title = Some(title);
    track.artist = Some("Fixture artist".to_owned());
    if let Some(identity) = identity {
        track.identity = Some(identity);
        track.choices.push(PlaybackChoice {
            headers: Headers::default(),
            source: Url::parse(source).expect("adaptive source URL"),
            label: "AUTO".to_owned(),
            adaptive,
        });
    }
    track
}

fn spawn_analysis_mock(tracks: &[(Playable, bool)]) -> (AnalysisHandle, task::JoinHandle<()>) {
    let (analysis, mut requests) = AnalysisHandle::channel(watch::channel(Arc::default()).1);
    let answers = tracks
        .iter()
        .map(|(track, valid)| {
            let source = crate::catalog::canonical_source(&track.source);
            let artifacts = if *valid {
                let snapshot = fixtures::snapshot(
                    source.clone().into(),
                    1,
                    1_000,
                    fixtures::fingerprint(),
                    None,
                );
                TrackArtifacts::new(Some(snapshot), false)
            } else {
                TrackArtifacts::new(None, true)
            };
            (source, watch::channel(Some(artifacts)).0)
        })
        .collect::<Vec<_>>();
    let served = task::spawn(async move {
        while let Some(request) = requests.recv().await {
            if let Request::Subscribe { source, reply, .. } = request {
                let (_, answer) = answers
                    .iter()
                    .find(|(url, _)| Some(url.as_str()) == source.uri())
                    .expect("analysis request names a collection track");
                let _ = reply.send(answer.subscribe());
            }
        }
    });
    (analysis, served)
}

async fn spawn_gui_rig(analysis: AnalysisHandle) -> OffThread<Rig> {
    OffThread::spawn("immediate-reload", move || {
        let queue = Config::load(None, None)
            .expect("the baked nightly configuration loads")
            .queue();
        Ok::<_, Infallible>(Rig::playback_rig(analysis, queue))
    })
    .await
    .expect("the application rig starts")
}

fn mount_tracks(rig: &mut Rig, tracks: Vec<Playable>) {
    rig.ui.library = Library::new(
        vec![listed("startup", move |_| {
            Ok(Box::new(Tracks::new(tracks)))
        })],
        rig.ui.ui.package.text(),
    )
    .expect("the collection mounts");
    rig.frame();
    assert!(rig.queues[0].tracks().is_empty());
    assert!(rig.queues[0].current().is_none());
}

fn wait_failed_drop(rig: &mut Rig, source: &str) {
    let expected = crate::catalog::canonical_source(source);
    rig.until(
        "failed pointer drop settles in the deck queue",
        Rig::DEADLINE,
        |rig| {
            rig.pump();
            rig.frame();
        },
        |rig| {
            rig.queues[0].tracks().iter().any(|entry| {
                entry.url.as_deref() == Some(expected.as_str())
                    && matches!(entry.status, TrackStatus::Failed(_))
            })
        },
    );
}

#[kithara::test(
    native,
    tokio,
    tracing("kithara_app=debug,kithara_queue=debug,kithara_play=debug"),
    timeout(Long)
)]
#[case(false, false)]
#[case(true, false)]
#[case(false, true)]
#[case(true, true)]
async fn repeated_pointer_drops_replace_the_same_deck(
    #[case] playing: bool,
    #[case] adaptive: bool,
    constant_fifth_wav: String,
    constant_tenth_wav: String,
    long_wav: String,
) {
    let server = PrivateTestServer::start().await;
    let urls = if adaptive {
        let mut urls = Vec::new();
        for _ in 0..3 {
            urls.push(
                server
                    .helper()
                    .create_hls(packaged_ladder())
                    .await
                    .expect("register adaptive collection track")
                    .master_url()
                    .to_string(),
            );
        }
        urls
    } else {
        vec![constant_fifth_wav, constant_tenth_wav, long_wav]
    };
    let tracks = urls
        .into_iter()
        .enumerate()
        .map(|(index, source)| {
            make_gui_track(
                &source,
                format!("Reload {index}"),
                adaptive.then(|| format!("zvuk:track:{index}")),
                adaptive,
            )
        })
        .collect::<Vec<_>>();
    let tagged: Vec<_> = tracks.iter().cloned().map(|track| (track, true)).collect();
    let (analysis, served) = spawn_analysis_mock(&tagged);
    let rig = spawn_gui_rig(analysis).await;
    rig.call(move |rig| {
        mount_tracks(rig, tracks.clone());
        let mut window = Immediate::new();
        let mut previous_wave = None;
        for row in [0, 1, 2, 0] {
            if !playing {
                rig.queues[0].pause();
                rig.pump();
                rig.until(
                    "the occupied deck displays Pause",
                    Rig::DEADLINE,
                    Rig::frame,
                    |rig| !rig.queues[0].is_playing() && !rig.flag("deck.playback.playing@deck=a"),
                );
            }
            drop_track(&mut window, rig, row, &tracks[row]);
            assert_eq!(
                rig.pump().len(),
                1,
                "every pointer drop reaches the engine once"
            );
            loaded(rig, &tracks[row], &mut previous_wave, adaptive);
        }
        drop_track(&mut window, rig, 1, &tracks[1]);
        assert_eq!(
            rig.apply().len(),
            1,
            "the first pending drop reaches the engine"
        );
        let earlier = crate::catalog::canonical_source(&tracks[0].source);
        assert_eq!(
            rig.queues[0]
                .current()
                .expect("the earlier track stays current during preparation")
                .url
                .as_deref(),
            Some(earlier.as_str())
        );
        drop_track(&mut window, rig, 2, &tracks[2]);
        assert_eq!(
            rig.apply().len(),
            1,
            "the superseding pointer drop reaches the engine"
        );
        loaded(rig, &tracks[2], &mut previous_wave, adaptive);
        let queue = rig.queues[0].clone();
        let mut events = queue.subscribe::<QueueEvent>();
        let duration = queue
            .duration_seconds()
            .expect("the loaded track has a duration");
        queue
            .seek(duration - 0.01)
            .expect("seek near the last track's end");
        rig.until(
            "the last dropped track ends",
            Rig::DEADLINE,
            Rig::frame,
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
        assert!(queue.current().is_none());
        previous_wave = None;
        for row in [2, 0] {
            drop_track(&mut window, rig, row, &tracks[row]);
            assert_eq!(
                rig.pump().len(),
                1,
                "the post-EOF pointer drop reaches the engine once"
            );
            loaded(rig, &tracks[row], &mut previous_wave, adaptive);
        }
        queue
            .set_crossfade_settings(
                CrossfadeSettings::new(Seconds(0.5), CrossfadeCurve::Linear, 1.0, 0.5)
                    .expect("overlapping crossfade"),
            )
            .expect("the deck accepts its crossfade");
        let mut events = queue.subscribe::<QueueEvent>();
        drop_track(&mut window, rig, 1, &tracks[1]);
        assert_eq!(
            rig.pump().len(),
            1,
            "the crossfading pointer drop reaches the engine once"
        );
        rig.until(
            "the pointer drop starts its real crossfade",
            Rig::DEADLINE,
            Rig::frame,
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
        drop_track(&mut window, rig, 2, &tracks[2]);
        assert_eq!(
            rig.pump().len(),
            1,
            "the pointer drop during a crossfade reaches the engine once"
        );
        loaded(rig, &tracks[2], &mut previous_wave, adaptive);
        assert_eq!(rig.queues[0].tracks().len(), 3);
        assert!(rig.queues[1].tracks().is_empty());
    })
    .await;
    rig.close().await;
    served.abort();
}

#[kithara::test(
    native,
    tokio,
    tracing("kithara_app=debug,kithara_queue=debug,kithara_play=debug"),
    timeout(Long)
)]
async fn failed_pointer_drop_does_not_block_subsequent_pointer_drops() {
    let server = PrivateTestServer::start().await;
    let helper = server.helper();
    let bad_403 = make_gui_track(
        helper
            .register_behavior(FixtureBehavior {
                content: Content::Status(403),
                delivery: Delivery::Normal,
            })
            .child_url("forbidden.mp3")
            .as_str(),
        "Forbidden".to_owned(),
        None,
        false,
    );
    let valid_http = make_gui_track(
        helper
            .register_behavior(FixtureBehavior {
                content: Content::StaticBytes {
                    bytes: Arc::new(
                        assets::fixed_constant_wav_cd_fifth_1323000()
                            .bytes()
                            .to_vec(),
                    ),
                    content_type: Some("audio/wav"),
                },
                delivery: Delivery::Range,
            })
            .child_url("valid-http.wav")
            .as_str(),
        "Valid HTTP".to_owned(),
        None,
        false,
    );
    let bad_404 = make_gui_track(
        helper
            .register_behavior(FixtureBehavior {
                content: Content::Status(404),
                delivery: Delivery::Normal,
            })
            .child_url("missing.mp3")
            .as_str(),
        "Missing".to_owned(),
        None,
        false,
    );
    let hls = helper
        .create_hls(packaged_ladder())
        .await
        .expect("register adaptive collection track");
    let valid_hls = make_gui_track(
        hls.master_url().as_str(),
        "Valid HLS".to_owned(),
        Some("zvuk:track:2001".to_owned()),
        true,
    );
    let entries = vec![
        (bad_403, false),
        (valid_http, true),
        (bad_404, false),
        (valid_hls, true),
    ];
    let tracks: Vec<_> = entries.iter().map(|(track, _)| track.clone()).collect();
    let (analysis, served) = spawn_analysis_mock(&entries);
    let rig = spawn_gui_rig(analysis).await;
    rig.call(move |rig| {
        mount_tracks(rig, tracks.clone());
        let mut window = Immediate::new();
        let mut previous_wave = None;

        drop_track(&mut window, rig, 0, &tracks[0]);
        assert_eq!(rig.pump().len(), 1);
        wait_failed_drop(rig, &tracks[0].source);
        assert!(rig.queues[0].current().is_none());

        drop_track(&mut window, rig, 1, &tracks[1]);
        assert_eq!(rig.pump().len(), 1);
        loaded(rig, &tracks[1], &mut previous_wave, false);

        drop_track(&mut window, rig, 2, &tracks[2]);
        assert_eq!(rig.pump().len(), 1);
        wait_failed_drop(rig, &tracks[2].source);
        let http_source = crate::catalog::canonical_source(&tracks[1].source);
        assert_eq!(
            rig.queues[0]
                .current()
                .expect("playing HTTP track remains current after failed drop")
                .url
                .as_deref(),
            Some(http_source.as_str())
        );

        drop_track(&mut window, rig, 3, &tracks[3]);
        assert_eq!(rig.pump().len(), 1);
        loaded(rig, &tracks[3], &mut previous_wave, true);
        assert!(rig.queues[1].tracks().is_empty());
    })
    .await;
    rig.close().await;
    served.abort();
}
