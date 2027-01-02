use std::{cell::Cell, convert::Infallible, num::NonZeroU16};

use ::kithara::{
    analysis::{BeatGridModel, BeatGridState, GRID_SCHEMA_VERSION, GridBeat, Meter, RawBeatGrid},
    host::{
        HostSettingsControl,
        api::{SESSION_BEATS_PER_BAR, Tempo},
    },
    link::LinkConfig,
    net::Headers,
    output::{RenderSink, RenderSinkError},
    platform::{
        sync::Arc,
        time::Duration,
        tokio::{
            sync::{mpsc, watch},
            task::{self, JoinHandle},
        },
    },
    play::TrackSettingsChange,
    queue::{QueueCommand, TrackId, TrackStatus, Transition},
    signal::SessionFrame,
    ui::render::ControlAction,
    warp::{Beat, BeatGrid, BeatGridQuery, BeatGridSnapshot, MapPoint, MapPosition},
};
use kithara_app_library::{Playable, PlaybackChoice};
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, HlsFixtureBuilder, PrivateTestServer, TestServerHelper,
};
use kithara_test_fixtures::{assets, signal::rms};
use kithara_test_utils::{kithara, off_thread::OffThread};
use num_traits::cast::AsPrimitive;
use url::Url;

use super::{
    command::{Command, DeckCmd, Envelope},
    owner::mock,
};
use crate::{
    analysis::{
        AnalysisHandle, Request, TrackArtifacts,
        fixtures::{
            self, constant_fifth_wav, constant_tenth_wav, long_wav, rhythm_a_wav, rhythm_b_wav,
        },
    },
    gui::rig::Rig,
};

mod consts {
    use super::Duration;

    pub(super) const TRACK_BEATS_PER_BAR: u16 = 4;
    pub(super) const BEAT: Duration = Duration::from_millis(500);
    pub(super) const CHANGE_BEATS: usize = 4;
    pub(super) const CHANNELS: u16 = 2;
    pub(super) const CROSSFADE: Duration = Duration::from_secs(1);
    pub(super) const GAPLESS_SHARE: f64 = 0.99;
    pub(super) const INCOMING_BEATS: usize = 8;
    pub(super) const KEYLOCK_SPEED: f32 = 1.08;
    pub(super) const LEVEL_TOLERANCE: f32 = 1e-3;
    pub(super) const MEASURED_BEATS: usize = 16;
    pub(super) const ONSET_THRESHOLD: f32 = 0.15;
    pub(super) const ONSET_TOLERANCE: Duration = Duration::from_millis(5);
    pub(super) const PAUSE: Duration = Duration::from_millis(200);
    pub(super) const PITCH_MEASURE: Duration = Duration::from_millis(500);
    pub(super) const PITCH_TOLERANCE: f64 = 0.02;
    pub(super) const PLAY_ANSWER: Duration = Duration::from_secs(4);
    pub(super) const PULSE: Duration = Duration::from_millis(40);
    pub(super) const REFRACTORY: Duration = Duration::from_millis(100);
    pub(super) const REVISION_ANSWER: Duration = Duration::from_secs(2);
    pub(super) const SETTLE: Duration = Duration::from_secs(1);
    pub(super) const SILENCE_SHARE: f32 = 0.01;
    pub(super) const SILENT_RUN: Duration = Duration::from_millis(1);
    pub(super) const STEPPED_BPM: f64 = 122.0;
    pub(super) const SEMITONE: f64 = 1.059_463_094_359_295_3;
    pub(super) const SYNC_BPM: f64 = 126.0;
    pub(super) const TONE_HZ: f64 = 440.0;
    pub(super) const TRACK_BEATS: i64 = 23;
    pub(super) const TRACK_BPM: f64 = 120.0;
    pub(super) const TRACK_FIRST_BEAT: f64 = 0.5;
    pub(super) const TRACK_SECONDS: f64 = 12.0;
}

fn rhythm_grid() -> BeatGridModel {
    let period = 60.0 / consts::TRACK_BPM;
    let at = |ordinal: i64| {
        let ordinal = i32::try_from(ordinal).expect("fixture beat ordinal fits i32");
        f64::from(ordinal).mul_add(period, consts::TRACK_FIRST_BEAT)
    };
    BeatGridModel::try_from(RawBeatGrid {
        schema_version: GRID_SCHEMA_VERSION,
        model_id: "rhythm".to_owned(),
        revision: 1,
        state: BeatGridState::Final,
        duration: Some(consts::TRACK_SECONDS),
        bpm: consts::TRACK_BPM,
        beats: (0..consts::TRACK_BEATS)
            .map(|ordinal| GridBeat {
                at: at(ordinal),
                ordinal,
            })
            .collect(),
        meter: Some(Meter {
            beats_per_bar: NonZeroU16::new(consts::TRACK_BEATS_PER_BAR).expect("a bar holds beats"),
            origin_beat_ordinal: 0,
        }),
    })
    .expect("the rhythm grid holds together")
}

fn unreachable_grid() -> BeatGridModel {
    let mut raw = rhythm_grid().as_raw().clone();
    raw.bpm = 4.0;
    raw.duration = Some(40.0);
    raw.beats = (0..3)
        .map(|ordinal| GridBeat {
            at: f64::from(i32::try_from(ordinal).expect("a small ordinal")) * 15.0,
            ordinal,
        })
        .collect();
    BeatGridModel::try_from(raw).expect("the slow grid holds together")
}

fn grid_with_an_early_last_beat() -> BeatGridModel {
    let mut raw = rhythm_grid().as_raw().clone();
    let last = raw.beats.last_mut().expect("the rhythm grid holds beats");
    last.at -= 0.1;
    raw.duration = Some(last.at);
    BeatGridModel::try_from(raw).expect("the grid holds together")
}

fn grid_past_the_end() -> BeatGridModel {
    let mut raw = rhythm_grid().as_raw().clone();
    let period = 60.0 / consts::TRACK_BPM;
    raw.beats.push(GridBeat {
        at: consts::TRACK_SECONDS + period,
        ordinal: consts::TRACK_BEATS + 1,
    });
    raw.duration = Some(consts::TRACK_SECONDS + 2.0 * period);
    BeatGridModel::try_from(raw).expect("the extended grid holds together")
}

fn grid_a_quarter_beat_late() -> BeatGridModel {
    let mut raw = rhythm_grid().as_raw().clone();
    let shift = 0.25 * 60.0 / consts::TRACK_BPM;
    raw.state = BeatGridState::Provisional;
    for beat in &mut raw.beats {
        beat.at += shift;
    }
    BeatGridModel::try_from(raw).expect("the shifted grid holds together")
}

fn grid_two_beats_off_the_bar() -> BeatGridModel {
    let mut raw = rhythm_grid().as_raw().clone();
    raw.state = BeatGridState::Provisional;
    raw.meter = Some(Meter {
        beats_per_bar: NonZeroU16::new(consts::TRACK_BEATS_PER_BAR).expect("a bar holds beats"),
        origin_beat_ordinal: 2,
    });
    BeatGridModel::try_from(raw).expect("the misplaced bars hold together")
}

#[derive(Default)]
struct Capture(Vec<f32>);

impl RenderSink for Capture {
    fn write(&mut self, samples: &[f32]) -> Result<(), RenderSinkError> {
        self.0.extend_from_slice(samples);
        Ok(())
    }
}

pub(super) struct Rendered {
    start: i64,
    pub(super) pcm: Vec<f32>,
}

struct Synced<T> {
    rig: OffThread<Rig>,
    served: JoinHandle<T>,
}

pub(super) fn capture(rig: &mut Rig, length: Duration) -> Rendered {
    let start = rig.rendered_frames;
    let end = start + frames(rig, length);
    let mut sink = Capture::default();
    while rig.rendered_frames < end {
        let block = u64::from(Rig::DEVICE_BLOCK_FRAMES.get()).min(end - rig.rendered_frames);
        mock::render_into(rig, block, &mut sink);
        rig.engine.tick();
        rig.engine.publish();
    }
    Rendered {
        start: i64::try_from(start).expect("rendered frames fit the session axis"),
        pcm: sink.0,
    }
}

fn bar(bpm: f64) -> Duration {
    Duration::from_secs_f64(60.0 / bpm * f64::from(SESSION_BEATS_PER_BAR.get()))
}

fn frames(rig: &mut Rig, length: Duration) -> u64 {
    let rate = mock::host(rig).sample_rate().get();
    (length.as_secs_f64() * f64::from(rate)).round().as_()
}

#[derive(Debug)]
struct Onset {
    frame: i64,
    energy: f32,
}

fn onsets(rig: &mut Rig, start: i64, pcm: &[f32]) -> Vec<Onset> {
    let level: Vec<f32> = pcm
        .chunks_exact(usize::from(consts::CHANNELS))
        .map(|frame| {
            frame
                .iter()
                .fold(0.0_f32, |peak, sample| peak.max(sample.abs()))
        })
        .collect();
    let threshold = consts::ONSET_THRESHOLD * level.iter().copied().fold(0.0, f32::max);
    let pulse = usize::try_from(frames(rig, consts::PULSE)).expect("pulse fits usize");
    let refractory =
        usize::try_from(frames(rig, consts::REFRACTORY)).expect("refractory fits usize");
    let mut found = Vec::new();
    let mut quiet = 0;
    let mut at = 0;
    while at < level.len() {
        if level[at] <= threshold {
            quiet += 1;
            at += 1;
            continue;
        }
        if quiet >= pulse {
            let energy = level[at..level.len().min(at + pulse)]
                .iter()
                .map(|sample| sample * sample)
                .sum();
            found.push(Onset {
                frame: start + i64::try_from(at).expect("capture offset fits i64"),
                energy,
            });
            at += refractory;
        } else {
            at += 1;
        }
        quiet = 0;
    }
    found
}

fn host_beat(grid: &BeatGridSnapshot, frame: i64) -> f64 {
    let query = grid.beat_at(MapPoint::new(
        grid.stamp(),
        MapPosition::Session(SessionFrame::new(frame)),
    ));
    let BeatGridQuery::Resolved(beat) = query else {
        panic!("the host grid resolves frame {frame}: {query:?}");
    };
    f64::from(*beat.value().value())
}

fn beat_frame(grid: &BeatGridSnapshot, beat: f64) -> i64 {
    let query = grid.position_at(MapPoint::new(
        grid.stamp(),
        Beat::new(beat).expect("finite host beat"),
    ));
    let BeatGridQuery::Resolved(position) = query else {
        panic!("the host grid resolves beat {beat}: {query:?}");
    };
    let MapPosition::Session(at) = *position.value().value() else {
        panic!("host beats sit on the session axis");
    };
    i64::from(at)
}

fn next_bar(rig: &mut Rig, beats: f64) -> i64 {
    let grid = mock::host(rig).snapshot();
    let now = i64::try_from(rig.rendered_frames).expect("rendered frames fit the session axis");
    let bar = f64::from(SESSION_BEATS_PER_BAR.get());
    beat_frame(&grid, ((host_beat(&grid, now) + beats) / bar).ceil() * bar)
}

fn capture_to(rig: &mut Rig, to: i64) -> Rendered {
    let rate = f64::from(mock::host(rig).sample_rate().get());
    let from: i64 = rig.rendered_frames.as_();
    let length: f64 = (to - from).max(0).as_();
    capture(rig, Duration::from_secs_f64(length / rate))
}

async fn synced<T: Send + 'static>(
    urls: Vec<String>,
    host_bpm: f64,
    serve: impl FnOnce(mpsc::Receiver<Request>, Vec<TrackId>) -> JoinHandle<T>,
) -> Synced<T> {
    let (analysis, requests) = AnalysisHandle::channel(watch::channel(Arc::default()).1);
    let rig = OffThread::spawn("engine", move || {
        Ok::<_, Infallible>(Rig::playback_with(analysis).on_device())
    })
    .await
    .expect("rig fixture is infallible");
    let tracks = rig
        .call(move |rig| {
            urls.iter()
                .map(|url| {
                    rig.queues[0]
                        .append(url.as_str())
                        .expect("deck A takes the track")
                })
                .collect()
        })
        .await;
    let served = serve(requests, tracks);
    rig.call(move |rig| {
        rig.send("deck-a/play", ControlAction::Activate);
        rig.pump();
        rig.until(
            "deck A plays the track with its grid",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.queues[0].is_playing()
                    && rig.text("deck.playback.bpm@deck=a").as_deref() == Some("120.0")
            },
        );
        let tempo = Tempo::new(host_bpm).expect("fixture tempo is in range");
        mock::host(rig)
            .set_tempo(tempo)
            .expect("the host takes the tempo");
        rig.until(
            &format!("the host confirms {host_bpm} BPM"),
            Rig::DEADLINE,
            Rig::frame,
            |rig| mock::host(rig).tempo() == tempo,
        );
        rig.send("deck-a/sync", ControlAction::Activate);
        rig.pump();
    })
    .await;
    Synced { rig, served }
}

async fn synced_one(url: String, host_bpm: f64) -> Synced<watch::Sender<Option<TrackArtifacts>>> {
    synced(vec![url], host_bpm, |requests, tracks| {
        task::spawn(fixtures::serve_grid(requests, tracks[0], rhythm_grid()))
    })
    .await
}

async fn serve_tracks(
    mut requests: mpsc::Receiver<Request>,
    channels: Vec<(TrackId, watch::Sender<Option<TrackArtifacts>>)>,
) {
    while let Some(request) = requests.recv().await {
        if let Request::Subscribe {
            track_id, reply, ..
        } = request
        {
            let (_, channel) = channels
                .iter()
                .find(|(id, _)| *id == track_id)
                .expect("the deck asks for a track it was given");
            let _ = reply.send(channel.subscribe());
        }
    }
}

fn assert_on_host_beats(rig: &mut Rig, host_bpm: f64, beats: usize) -> Rendered {
    let period = Duration::from_secs_f64(60.0 / host_bpm);
    let measured = period * u32::try_from(beats).expect("beat count fits u32");
    let played = rig.queues[0].position_seconds();
    let rendered = capture(rig, measured);
    let played = rig.queues[0]
        .position_seconds()
        .zip(played)
        .map(|(to, from)| to - from);
    assert!(
        played.is_some_and(|played| played >= consts::GAPLESS_SHARE * measured.as_secs_f64()),
        "deck A plays through the capture of {measured:?}: {played:?}"
    );
    let found = onsets(rig, rendered.start, &rendered.pcm);
    assert!(
        found.len() >= beats - 1,
        "the capture holds the clicks: {found:?}"
    );
    assert_clicks_on_host_beats(rig, &found);
    rendered
}

fn assert_clicks_on_host_beats(rig: &mut Rig, found: &[Onset]) {
    let grid = mock::host(rig).snapshot();
    let tolerance =
        i64::try_from(frames(rig, consts::ONSET_TOLERANCE)).expect("tolerance fits i64");
    let bar = i64::from(SESSION_BEATS_PER_BAR.get());
    let mut loudness = vec![(0.0_f32, 0_u16); usize::from(SESSION_BEATS_PER_BAR.get())];
    let mut off_beat = Vec::new();
    for onset in found {
        let beat = host_beat(&grid, onset.frame).round();
        let offset = onset.frame - beat_frame(&grid, beat);
        if offset.abs() > tolerance {
            off_beat.push((onset.frame, beat, offset));
        }
        let slot = usize::try_from(AsPrimitive::<i64>::as_(beat).rem_euclid(bar))
            .expect("a bar slot fits usize");
        loudness[slot].0 += onset.energy;
        loudness[slot].1 += 1;
    }
    assert!(
        off_beat.is_empty(),
        "clicks off the host beats (frame, host beat, offset): {off_beat:?}"
    );
    let mean: Vec<f32> = loudness
        .iter()
        .map(|(sum, count)| sum / f32::from((*count).max(1)))
        .collect();
    let loudest = mean
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(slot, _)| slot);
    assert_eq!(
        loudest,
        Some(0),
        "the accented clicks fall on the host downbeats, mean energy per bar slot: {mean:?}"
    );
}

#[kithara::test(native, tokio, timeout(Long))]
async fn sync_puts_the_deck_on_the_host_beat(rhythm_a_wav: String) {
    let Synced { rig, served } = synced_one(rhythm_a_wav, 124.0).await;
    rig.call(|rig| {
        let _ = capture(rig, consts::SETTLE);
        assert_on_host_beats(rig, 124.0, consts::MEASURED_BEATS);
    })
    .await;
    rig.close().await;
    drop(served);
}

#[kithara::test(native, tokio, timeout(Long))]
async fn offline_sync_capture_keeps_the_host_beat_clicks(rhythm_a_wav: String) {
    let Synced { rig, served } = synced_one(rhythm_a_wav, 124.0).await;
    rig.call(|rig| {
        rig.device = None;
        let _ = capture(rig, consts::SETTLE);
        assert_on_host_beats(rig, 124.0, consts::MEASURED_BEATS);
    })
    .await;
    rig.close().await;
    drop(served);
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_seek_on_a_synced_deck_shows_the_position_moving_on(rhythm_a_wav: String) {
    let Synced { rig, served } = synced_one(rhythm_a_wav, 124.0).await;
    rig.call(|rig| {
        let _ = capture(rig, consts::SETTLE);
        let bar = f64::from(consts::TRACK_BEATS_PER_BAR) * 60.0 / consts::TRACK_BPM;
        let half_bar = bar / 2.0;
        let duration = rig.queues[0]
            .duration_seconds()
            .expect("the playing deck knows its duration");
        let mut shown = rig.queues[0]
            .position_seconds()
            .expect("the playing deck knows its position");
        let target = 2.0f64.mul_add(bar, shown);

        rig.send("deck-a/wave", ControlAction::SetScalar(target / duration));
        rig.pump();

        let mut landed = None;
        rig.until(
            "the deck jumps near the request and plays on",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                let last =
                    std::mem::replace(&mut shown, rig.scalar("deck.playback.position_secs@deck=a"));
                if (shown - target).abs() >= half_bar {
                    landed = None;
                } else if (shown - last).abs() >= half_bar {
                    landed = Some(shown);
                }
                landed.is_some_and(|at| shown > at)
            },
        );
    })
    .await;
    rig.close().await;
    drop(served);
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_refused_sync_leaves_a_later_track_free(rhythm_a_wav: String, rhythm_b_wav: String) {
    let (analysis, mut requests) = AnalysisHandle::channel(watch::channel(Arc::default()).1);
    let rig = OffThread::spawn("engine", move || {
        Ok::<_, Infallible>(Rig::playback_with(analysis).on_device())
    })
    .await
    .expect("rig fixture is infallible");
    let first = rig
        .call(move |rig| {
            rig.queues[0]
                .append(rhythm_a_wav.as_str())
                .expect("deck A takes the track")
        })
        .await;
    let served = task::spawn(async move {
        let (slow, _) = watch::channel(Some(fixtures::settled_analysis(unreachable_grid())));
        let (later, _) = watch::channel(Some(fixtures::settled_analysis(rhythm_grid())));
        while let Some(request) = requests.recv().await {
            if let Request::Subscribe {
                track_id, reply, ..
            } = request
            {
                let channel = if track_id == first { &slow } else { &later };
                let _ = reply.send(channel.subscribe());
            }
        }
    });
    rig.call(move |rig| {
        rig.send("deck-a/play", ControlAction::Activate);
        rig.pump();
        rig.until(
            "deck A plays the track with its grid",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.queues[0].is_playing()
                    && rig.text("deck.playback.bpm@deck=a").as_deref() == Some("4.0")
            },
        );
        rig.send("deck-a/sync", ControlAction::Activate);
        rig.pump();
        rig.frame();
        assert!(
            !rig.flag("deck.playback.synced@deck=a"),
            "the host refuses SYNC on a tempo it cannot reach"
        );
        rig.queues[0]
            .append(rhythm_b_wav.as_str())
            .expect("deck A takes the later track");
        rig.send("deck-a/next", ControlAction::Activate);
        rig.pump();
        rig.until(
            "deck A moves to the later track",
            Rig::DEADLINE,
            Rig::frame,
            |rig| rig.queues[0].current_index() == Some(1),
        );
        let _ = capture(rig, consts::SETTLE);
        assert!(
            rig.queues[0]
                .configure_track(TrackSettingsChange::Speed(1.0))
                .is_ok(),
            "the later track inherits the SYNC the host refused"
        );
    })
    .await;
    rig.close().await;
    served.abort();
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_ready_grid_recovers_sync_smoothly_until_a_seek_aligns_it(rhythm_a_wav: String) {
    let Synced { rig, served } = synced_one(rhythm_a_wav, 126.0).await;
    let analysis = served.await.expect("the analysis fixture serves");
    rig.call(|rig| {
        rig.until(
            "deck A plays synced at +5.0%",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.flag("deck.playback.synced@deck=a")
                    && rig.text("deck.playback.tempo@deck=a").as_deref() == Some("+5.0%")
            },
        );
    })
    .await;
    analysis.send_replace(Some(fixtures::refused()));
    rig.call(|rig| {
        rig.until(
            "the refusal turns the SYNC indicator off",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                !rig.flag("deck.playback.synced@deck=a")
                    && rig.text("deck.playback.sync_status@deck=a").as_deref()
                        == Some("SYNC UNAVAILABLE")
            },
        );
        rig.send("deck-a/tempo", ControlAction::StepScalar(1.0));
        rig.pump();
        rig.until(
            "the tempo fader steps from the played speed",
            Rig::DEADLINE,
            Rig::frame,
            |rig| rig.text("deck.playback.tempo@deck=a").as_deref() == Some("+6.5%"),
        );
        let tempo = Tempo::new(124.0).expect("fixture tempo is in range");
        mock::host(rig)
            .set_tempo(tempo)
            .expect("the host takes the tempo");
        rig.until(
            "the host confirms 124 BPM",
            Rig::DEADLINE,
            Rig::frame,
            |rig| mock::host(rig).tempo() == tempo,
        );
    })
    .await;
    analysis.send_replace(Some(fixtures::settled_analysis(rhythm_grid())));
    rig.call(|rig| {
        let from = rig.queues[0].rate();
        assert_revision_keeps_playback(rig);
        rig.frame();
        assert!(
            rig.flag("deck.playback.synced@deck=a"),
            "the usable grid restores SYNC during continuous playback"
        );
        let target = 124.0 / consts::TRACK_BPM;
        let corrected = f64::from(rig.queues[0].rate());
        assert!(
            (target..f64::from(from)).contains(&corrected),
            "recovery approaches the latest host tempo continuously: {from} -> {corrected}, target {target}"
        );

        rig.send("deck-a/wave", ControlAction::SetScalar(0.25));
        rig.pump();
        rig.until(
            "the seek aligns to the latest host tempo",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.flag("deck.playback.synced@deck=a")
                    && rig.text("deck.playback.tempo@deck=a").as_deref() == Some("+3.3%")
                    && rig.text("deck.playback.bpm@deck=a").as_deref() == Some("124.0")
            },
        );
    })
    .await;
    rig.close().await;
    drop(analysis);
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_sync_press_after_a_refusal_shows_sync_on_before_a_grid_arrives(rhythm_a_wav: String) {
    let Synced { rig, served } = synced_one(rhythm_a_wav, 126.0).await;
    let analysis = served.await.expect("the analysis fixture serves");
    rig.call(|rig| {
        rig.until("deck A turns SYNC on", Rig::DEADLINE, Rig::frame, |rig| {
            rig.flag("deck.playback.synced@deck=a")
        });
    })
    .await;
    analysis.send_replace(Some(fixtures::refused()));
    rig.call(|rig| {
        rig.until(
            "the refusal turns the SYNC indicator off",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                !rig.flag("deck.playback.synced@deck=a")
                    && rig.text("deck.playback.sync_status@deck=a").as_deref()
                        == Some("SYNC UNAVAILABLE")
            },
        );

        rig.send("deck-a/sync", ControlAction::Activate);
        rig.pump();

        rig.until(
            "the press requests SYNC while waiting for a grid",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.flag("deck.playback.sync_requested@deck=a")
                    && !rig.flag("deck.playback.synced@deck=a")
                    && rig.text("deck.playback.sync_status@deck=a").as_deref()
                        == Some("SYNC WAITING")
            },
        );
    })
    .await;
    rig.close().await;
    drop(analysis);
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_tempo_during_a_refusal_reaches_the_next_track(
    rhythm_a_wav: String,
    rhythm_b_wav: String,
) {
    let grid = || Some(fixtures::settled_analysis(rhythm_grid()));
    let (current, _) = watch::channel(grid());
    let refusal = current.clone();
    let Synced { rig, served } = synced(
        vec![rhythm_a_wav, rhythm_b_wav],
        126.0,
        move |requests, tracks| {
            let (next, _) = watch::channel(grid());
            task::spawn(serve_tracks(
                requests,
                vec![(tracks[0], current), (tracks[1], next)],
            ))
        },
    )
    .await;
    rig.call(|rig| {
        rig.until("deck A turns SYNC on", Rig::DEADLINE, Rig::frame, |rig| {
            rig.flag("deck.playback.synced@deck=a")
        });
    })
    .await;
    refusal.send_replace(Some(fixtures::refused()));
    rig.call(|rig| {
        rig.until(
            "the refusal turns the SYNC indicator off",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                !rig.flag("deck.playback.synced@deck=a")
                    && rig.text("deck.playback.sync_status@deck=a").as_deref()
                        == Some("SYNC UNAVAILABLE")
            },
        );
        let tempo = Tempo::new(124.0).expect("fixture tempo is in range");
        mock::host(rig)
            .set_tempo(tempo)
            .expect("the host takes the tempo");
        rig.until(
            "the host confirms 124 BPM",
            Rig::DEADLINE,
            Rig::frame,
            |rig| mock::host(rig).tempo() == tempo,
        );
        let _ = capture(rig, consts::SETTLE);
        rig.send("deck-a/next", ControlAction::Activate);
        rig.pump();
        rig.until(
            "deck A crossfades into its next track",
            Rig::playout(bar(124.0)),
            Rig::frame,
            |rig| rig.queues[0].current_index() == Some(1),
        );
        let _ = capture(rig, consts::CROSSFADE);
        assert_on_host_beats(rig, 124.0, consts::INCOMING_BEATS);
    })
    .await;
    rig.close().await;
    served.abort();
}

#[kithara::test(native, tokio, timeout(Long))]
async fn sync_on_a_playing_deck_with_a_grid_past_its_end(rhythm_a_wav: String) {
    let Synced { rig, served } = synced(vec![rhythm_a_wav], 124.0, |requests, tracks| {
        task::spawn(fixtures::serve_grid(
            requests,
            tracks[0],
            grid_past_the_end(),
        ))
    })
    .await;
    rig.call(|rig| {
        rig.until("deck A turns SYNC on", Rig::DEADLINE, Rig::frame, |rig| {
            rig.flag("deck.playback.synced@deck=a")
        });
        let _ = capture(rig, consts::SETTLE);
        assert_on_host_beats(rig, 124.0, consts::MEASURED_BEATS);
    })
    .await;
    rig.close().await;
    drop(served);
}

async fn crossfade_into_the_next_track(first: String, second: String, ready: bool) {
    let grid = || Some(fixtures::settled_analysis(rhythm_grid()));
    let (next, _) = watch::channel(if ready { grid() } else { None });
    let served_next = next.clone();
    let Synced { rig, served } = synced(vec![first, second], 124.0, move |requests, tracks| {
        let (current, _) = watch::channel(grid());
        task::spawn(serve_tracks(
            requests,
            vec![(tracks[0], current), (tracks[1], served_next)],
        ))
    })
    .await;
    rig.call(move |rig| {
        let _ = capture(rig, consts::SETTLE);
        rig.send("deck-a/next", ControlAction::Activate);
        rig.pump();
        if !ready {
            let _ = capture(rig, consts::PULSE);
            next.send_replace(grid());
        }
        rig.until(
            "deck A crossfades into its next track",
            Rig::playout(bar(124.0)),
            Rig::frame,
            |rig| rig.queues[0].current_index() == Some(1),
        );
        let _ = capture(rig, consts::CROSSFADE);
        assert_on_host_beats(rig, 124.0, consts::INCOMING_BEATS);
    })
    .await;
    rig.close().await;
    served.abort();
}

fn assert_revision_keeps_playback(rig: &mut Rig) {
    let mut position = rig.queues[0]
        .position_seconds()
        .expect("the sounding deck has a position");
    let mut speed = f64::from(rig.queues[0].rate());
    assert!(speed > 0.0, "the revision starts on a playing track");
    let rate = f64::from(mock::host(rig).sample_rate().get());
    let epsilon = f64::from(LinkConfig::default().epsilon());
    let observation = f64::from(Rig::DEVICE_BLOCK_FRAMES.get()) / rate;
    let pulses = consts::REVISION_ANSWER.as_nanos() / consts::PULSE.as_nanos();
    for _ in 0..pulses {
        let _ = capture(rig, consts::PULSE);
        let next = rig.queues[0]
            .position_seconds()
            .expect("the deck keeps playing through the revision");
        let next_speed = f64::from(rig.queues[0].rate());
        assert!(next_speed > 0.0);
        let low = speed.min(next_speed);
        let high = speed.max(next_speed);
        let roundoff = f64::from(f32::EPSILON) * high;
        assert!(
            (next_speed - speed).abs() <= epsilon + roundoff,
            "analysis changes the applied speed by a bounded step: {speed} -> {next_speed}"
        );
        let elapsed = consts::PULSE.as_secs_f64();
        let advance = next - position;
        let budget = observation * high;
        assert!(advance > 0.0, "analysis keeps playback moving forward");
        assert!(
            (elapsed * low - budget..=elapsed * high + budget).contains(&advance),
            "analysis must preserve media continuity at its applied speed: {position} -> {next}, speed {speed} -> {next_speed}"
        );
        position = next;
        speed = next_speed;
    }
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_bar_revision_keeps_playing_and_a_seek_lands_on_the_host_downbeat(rhythm_a_wav: String) {
    let early = grid_two_beats_off_the_bar();
    let revised = watch::channel(Some(fixtures::settled_analysis(early))).0;
    let served_grid = revised.clone();
    let Synced { rig, served } = synced(vec![rhythm_a_wav], 124.0, move |requests, tracks| {
        task::spawn(serve_tracks(requests, vec![(tracks[0], served_grid)]))
    })
    .await;
    rig.call(move |rig| {
        rig.until("deck A turns SYNC on", Rig::DEADLINE, Rig::frame, |rig| {
            rig.flag("deck.playback.synced@deck=a")
        });
        let _ = capture(rig, consts::SETTLE);
        revised.send_replace(Some(fixtures::settled_analysis(rhythm_grid())));
        assert_revision_keeps_playback(rig);
        rig.send("deck-a/wave", ControlAction::SetScalar(0.25));
        rig.pump();
        let _ = capture(rig, consts::SETTLE);
        assert_on_host_beats(rig, 124.0, consts::INCOMING_BEATS);
    })
    .await;
    rig.close().await;
    served.abort();
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_late_grid_keeps_the_incoming_track_playing_until_a_seek_aligns_it(
    rhythm_a_wav: String,
    rhythm_b_wav: String,
) {
    let next = watch::channel(Some(fixtures::settled_analysis(grid_a_quarter_beat_late()))).0;
    let served_next = next.clone();
    let urls = vec![rhythm_a_wav, rhythm_b_wav];
    let Synced { rig, served } = synced(urls, 124.0, move |requests, tracks| {
        let current = watch::channel(Some(fixtures::settled_analysis(rhythm_grid()))).0;
        task::spawn(serve_tracks(
            requests,
            vec![(tracks[0], current), (tracks[1], served_next)],
        ))
    })
    .await;
    rig.call(move |rig| {
        let _ = capture(rig, consts::SETTLE);
        rig.send("deck-a/next", ControlAction::Activate);
        rig.pump();
        rig.until(
            "deck A crossfades into its next track",
            Rig::playout(bar(124.0)),
            Rig::frame,
            |rig| rig.queues[0].current_index() == Some(1) && rig.queues[0].is_playing(),
        );
        next.send_replace(Some(fixtures::settled_analysis(rhythm_grid())));
        assert_revision_keeps_playback(rig);
        rig.send("deck-a/wave", ControlAction::SetScalar(0.25));
        rig.pump();
        let _ = capture(rig, consts::SETTLE);
        assert_on_host_beats(rig, 124.0, consts::INCOMING_BEATS);
    })
    .await;
    rig.close().await;
    served.abort();
}

async fn rhythm_ladder(helper: &TestServerHelper) -> Url {
    let init = Arc::new(
        assets::rhythm_fmp4_init_deck_a_120bpm_48k()
            .bytes()
            .to_vec(),
    );
    let media = Arc::new(
        assets::rhythm_fmp4_media_deck_a_120bpm_48k()
            .bytes()
            .to_vec(),
    );
    helper
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(2)
                .segments_per_variant(1)
                .segment_duration_secs(consts::TRACK_SECONDS)
                .segment_size(media.len())
                .codecs("fLaC".to_owned())
                .init_data_per_variant(vec![init; 2])
                .custom_data(media),
        )
        .await
        .expect("register the rhythmic HLS ladder")
        .master_url()
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_synced_hls_deck_switches_quality_on_the_host_beat() {
    let server = PrivateTestServer::start().await;
    let helper = server.helper();
    let adaptive = rhythm_ladder(&helper).await;
    let lossless = helper
        .register_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(assets::rhythm_wav_deck_a_120bpm_48k().bytes().to_vec()),
                content_type: Some("audio/wav"),
            },
            delivery: Delivery::Range,
        })
        .child_url("lossless.wav");
    let mut playable = Playable::new(adaptive.to_string());
    playable.identity = Some("test:synced-quality".to_owned());
    playable.choices = [(adaptive, "Auto", true), (lossless.clone(), "WAV", false)]
        .into_iter()
        .map(|(source, label, adaptive)| PlaybackChoice {
            headers: Headers::default(),
            source,
            label: label.to_owned(),
            adaptive,
        })
        .collect();
    let (analysis, requests) = AnalysisHandle::channel(watch::channel(Arc::default()).1);
    let rig = OffThread::spawn("engine", move || {
        Ok::<_, Infallible>(Rig::playback_with(analysis).on_device())
    })
    .await
    .expect("rig fixture is infallible");
    let track = rig
        .call(move |rig| {
            rig.pump();
            rig.frame();
            rig.send("deck-a/drop", ControlAction::Record(playable.into()));
            assert_eq!(rig.pump().len(), 1, "the drop queues one load");
            rig.until("deck A holds the drop", Rig::DEADLINE, Rig::frame, |rig| {
                rig.queues[0].current().is_some()
            });
            rig.queues[0].current().expect("deck A holds the drop").id
        })
        .await;
    let served = task::spawn(fixtures::serve_grid(requests, track, rhythm_grid()));
    rig.call(move |rig| {
        rig.until(
            "deck A plays the HLS ladder with its grid",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.queues[0].is_playing()
                    && rig.text("deck.playback.bpm@deck=a").as_deref() == Some("120.0")
            },
        );
        let tempo = Tempo::new(consts::SYNC_BPM).expect("fixture tempo is in range");
        mock::host(rig)
            .set_tempo(tempo)
            .expect("the host takes the tempo");
        rig.until(
            "the host confirms the tempo",
            Rig::DEADLINE,
            Rig::frame,
            |rig| mock::host(rig).tempo() == tempo,
        );
        rig.send("deck-a/sync", ControlAction::Activate);
        rig.pump();
        let _ = capture(rig, consts::SETTLE);
        assert_on_host_beats(rig, consts::SYNC_BPM, consts::CHANGE_BEATS);

        rig.send("deck-a/stream/cell", ControlAction::Activate);
        rig.send("deck-a/stream/variant-0/pick", ControlAction::Activate);
        assert_eq!(rig.apply().len(), 1, "the row queues one quality command");
        rig.until(
            "the synced deck takes the selected quality",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                let current = rig.queues[0].current().expect("the track stays current");
                assert!(
                    !current.source_failed,
                    "the deck refused the selected quality"
                );
                current.id == track
                    && !current.source_changing
                    && current.url.as_deref() == Some(lossless.as_str())
            },
        );
        assert!(
            rig.flag("deck.playback.synced@deck=a"),
            "the deck stays synced"
        );
        assert_on_host_beats(rig, consts::SYNC_BPM, consts::INCOMING_BEATS);
    })
    .await;
    rig.close().await;
    served.abort();
}

fn plateau(rig: &mut Rig) -> Option<f32> {
    let Rendered { pcm, .. } = capture(rig, consts::PULSE);
    let (first, rest) = pcm.split_first()?;
    rest.iter()
        .all(|sample| (sample - first).abs() < consts::LEVEL_TOLERANCE)
        .then_some(*first)
}

async fn synced_tracks(urls: Vec<String>) -> Synced<()> {
    synced(urls, consts::TRACK_BPM, |requests, tracks| {
        let answer = |track| {
            (
                track,
                watch::channel(Some(fixtures::settled_analysis(rhythm_grid()))).0,
            )
        };
        task::spawn(serve_tracks(
            requests,
            tracks.into_iter().map(answer).collect(),
        ))
    })
    .await
}

fn until_level(rig: &mut Rig, what: &str, span: Duration, target: f32) {
    let level = Cell::new(None);
    let reached = |level: f32| (level - target).abs() < consts::LEVEL_TOLERANCE;
    rig.until(
        what,
        Rig::playout(span),
        |rig| level.set(plateau(rig)),
        |_| level.get().is_some_and(reached),
    );
}

fn settled_level(rig: &mut Rig, what: &str) -> f32 {
    let level = Cell::new(None);
    let audible = |level: f32| level.abs() > consts::LEVEL_TOLERANCE;
    rig.until(
        what,
        Rig::playout(bar(consts::TRACK_BPM)),
        |rig| level.set(plateau(rig)),
        |_| level.get().is_some_and(audible),
    );
    level.get().expect("the deck settles on an audible level")
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_synced_deck_sounds_a_track_past_a_loaded_one(
    constant_fifth_wav: String,
    constant_tenth_wav: String,
) {
    let urls = vec![
        constant_tenth_wav.clone(),
        constant_tenth_wav,
        constant_fifth_wav,
    ];
    let Synced { rig, served } = synced_tracks(urls).await;
    rig.call(|rig| {
        rig.until(
            "deck A loads every track",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.queues[0]
                    .tracks()
                    .iter()
                    .skip(1)
                    .all(|track| track.status == TrackStatus::Loaded)
            },
        );
        let before = settled_level(rig, "deck A holds an audible level");
        let last = rig.queues[0].tracks()[2].id;
        rig.queues[0]
            .select(last, Transition::Crossfade)
            .expect("deck A takes the selection");
        let span = bar(consts::TRACK_BPM) + consts::CROSSFADE;
        until_level(rig, "deck A sounds the selected track", span, 2.0 * before);
    })
    .await;
    rig.close().await;
    served.abort();
}

fn peak(rig: &mut Rig, length: Duration) -> f32 {
    let Rendered { pcm, .. } = capture(rig, length);
    pcm.iter().fold(0.0, |peak, sample| peak.max(sample.abs()))
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_paused_synced_deck_stays_silent_when_its_selected_track_gets_a_grid(
    constant_fifth_wav: String,
    constant_tenth_wav: String,
) {
    let next = watch::channel(None).0;
    let withheld = next.clone();
    let urls = vec![constant_tenth_wav, constant_fifth_wav];
    let Synced { rig, served } = synced(urls, consts::TRACK_BPM, move |requests, tracks| {
        let current = watch::channel(Some(fixtures::settled_analysis(rhythm_grid()))).0;
        task::spawn(serve_tracks(
            requests,
            vec![(tracks[0], current), (tracks[1], withheld)],
        ))
    })
    .await;
    rig.call(move |rig| {
        rig.until(
            "deck A loads the next track",
            Rig::DEADLINE,
            Rig::frame,
            |rig| rig.queues[0].tracks()[1].status == TrackStatus::Loaded,
        );
        let selected = rig.queues[0].tracks()[1].id;
        rig.queues[0]
            .select(selected, Transition::Crossfade)
            .expect("deck A takes the selection");
        let _ = capture(rig, consts::CROSSFADE);
        assert_eq!(
            rig.queues[0].current_index(),
            Some(0),
            "the selected track waits for its grid"
        );
        let level = plateau(rig).expect("deck A sounds one level until the pause");
        tap_pause(rig);
        next.send_replace(Some(fixtures::settled_analysis(rhythm_grid())));
        let through =
            next_bar(rig, 1.0) + i64::try_from(frames(rig, consts::BEAT)).expect("a beat");
        let Rendered { pcm, .. } = capture_to(rig, through);
        let after = pcm
            .iter()
            .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
        assert!(
            after < consts::LEVEL_TOLERANCE,
            "the grid starts nothing on a paused deck, peak {after}"
        );
        rig.send("deck-a/play", ControlAction::Activate);
        rig.pump();
        let span = bar(consts::TRACK_BPM) + consts::CROSSFADE;
        until_level(rig, "Play sounds the selected track", span, 2.0 * level);
    })
    .await;
    rig.close().await;
    served.abort();
}

#[kithara::test(native, tokio, timeout(Long))]
async fn play_on_a_synced_deck_paused_before_the_first_beat_sounds(rhythm_a_wav: String) {
    let Synced { rig, served } = synced_one(rhythm_a_wav, consts::TRACK_BPM).await;
    rig.call(|rig| {
        rig.until("deck A turns SYNC on", Rig::DEADLINE, Rig::frame, |rig| {
            rig.flag("deck.playback.synced@deck=a")
        });
        rig.send("deck-a/play", ControlAction::Activate);
        rig.pump();
        let _ = capture(rig, consts::PULSE);
        rig.send("deck-a/wave", ControlAction::SetScalar(0.01));
        rig.pump();
        rig.until(
            "the paused deck shows the intro",
            Rig::DEADLINE,
            Rig::frame,
            |rig| rig.scalar("deck.playback.position_secs@deck=a") < consts::TRACK_FIRST_BEAT,
        );
        assert!(rig.flag("deck.playback.sync_requested@deck=a"));
        let paused = peak(rig, consts::PULSE);
        assert!(
            paused < consts::LEVEL_TOLERANCE,
            "the pause silences deck A, peak {paused}"
        );
        rig.send("deck-a/play", ControlAction::Activate);
        rig.pump();
        let Rendered { start, pcm } = capture(rig, consts::PLAY_ANSWER);
        let found = onsets(rig, start, &pcm);
        let first = found.first().expect("Play sounds deck A");
        let beat: i64 = host_beat(&mock::host(rig).snapshot(), first.frame)
            .round()
            .as_();
        assert_eq!(
            beat.rem_euclid(i64::from(SESSION_BEATS_PER_BAR.get())),
            0,
            "the first beat sounds on a host downbeat: {found:?}"
        );
        assert_clicks_on_host_beats(rig, &found);
    })
    .await;
    rig.close().await;
    drop(served);
}

fn tap_pause(rig: &mut Rig) {
    rig.send("deck-a/play", ControlAction::Activate);
    rig.pump();
    let _ = capture(rig, consts::PULSE);
    let paused = peak(rig, consts::PAUSE);
    assert!(
        paused < consts::LEVEL_TOLERANCE,
        "the pause silences deck A, peak {paused}"
    );
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_resume_on_a_synced_deck_sounds_at_once(rhythm_a_wav: String) {
    let Synced { rig, served } = synced_one(rhythm_a_wav, 124.0).await;
    rig.call(|rig| {
        let _ = capture(rig, consts::SETTLE);
        tap_pause(rig);
        let pulse = i64::try_from(frames(rig, consts::PULSE)).expect("a pulse");
        let downbeat = next_bar(rig, 0.0);
        let _ = capture_to(rig, downbeat + pulse);
        let bar = next_bar(rig, 0.0);
        rig.send("deck-a/play", ControlAction::Activate);
        rig.pump();
        let period = Duration::from_secs_f64(60.0 / 124.0);
        let beats = u32::try_from(consts::INCOMING_BEATS).expect("beat count fits u32");
        let Rendered { start, pcm } = capture(rig, period * beats);
        let found = onsets(rig, start, &pcm);
        assert!(
            found.first().is_some_and(|onset| onset.frame < bar),
            "deck A sounds before the host bar at {bar}: {found:?}"
        );
        assert_clicks_on_host_beats(rig, &found);
    })
    .await;
    rig.close().await;
    drop(served);
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_synced_deck_crossfades_into_a_next_track_analysed_before_it_loads(
    rhythm_a_wav: String,
    rhythm_b_wav: String,
) {
    crossfade_into_the_next_track(rhythm_a_wav, rhythm_b_wav, true).await;
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_synced_deck_crossfades_into_a_next_track_analysed_after_it_loads(
    rhythm_a_wav: String,
    rhythm_b_wav: String,
) {
    crossfade_into_the_next_track(rhythm_a_wav, rhythm_b_wav, false).await;
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_synced_deck_shows_the_played_speed_and_keeps_it_when_sync_ends(rhythm_a_wav: String) {
    let Synced { rig, served } = synced(vec![rhythm_a_wav], 126.0, |requests, tracks| {
        task::spawn(fixtures::serve_grid(
            requests,
            tracks[0],
            grid_with_an_early_last_beat(),
        ))
    })
    .await;
    rig.call(|rig| {
        let _ = capture(rig, consts::SETTLE);
        rig.frame();
        assert_eq!(
            (
                rig.text("deck.playback.tempo@deck=a"),
                rig.text("deck.playback.bpm@deck=a"),
                rig.flag("deck.playback.actual_available@deck=a"),
                rig.text("deck.playback.sync_status@deck=a"),
            ),
            (
                Some("+5.0%".to_owned()),
                Some("126.0".to_owned()),
                true,
                Some("SYNC ON".to_owned()),
            ),
            "the deck shows the speed the host plays it at"
        );

        rig.send("deck-a/sync", ControlAction::Activate);
        rig.pump();
        rig.until("deck A turns SYNC off", Rig::DEADLINE, Rig::frame, |rig| {
            !rig.flag("deck.playback.synced@deck=a")
        });
        let _ = capture(rig, consts::SETTLE);
        rig.frame();
        assert_eq!(
            rig.text("deck.playback.tempo@deck=a").as_deref(),
            Some("+5.0%"),
            "the track keeps the speed the host played it at"
        );

        rig.send("deck-a/tempo", ControlAction::StepScalar(1.0));
        rig.pump();
        rig.until("the tempo fader steps", Rig::DEADLINE, Rig::frame, |rig| {
            rig.text("deck.playback.tempo@deck=a").as_deref() != Some("+5.0%")
        });
        assert_eq!(
            rig.text("deck.playback.tempo@deck=a").as_deref(),
            Some("+6.5%"),
            "the fader steps on from the played speed"
        );
    })
    .await;
    rig.close().await;
    drop(served);
}

#[kithara::test(native, tokio)]
async fn master_bpm_steps_add_up_whenever_the_engine_applies_them() {
    let rig = OffThread::spawn("engine", || {
        Ok::<_, Infallible>(Rig::playback().on_device())
    })
    .await
    .expect("rig fixture is infallible");
    rig.call(|rig| {
        rig.frame();
        assert_eq!(
            rig.text("clock.bpm").as_deref(),
            Some("120.00"),
            "the bar draws the host tempo"
        );

        for pending in [2, 1] {
            for _ in 0..pending {
                rig.send("bar/tempo", ControlAction::StepScalar(1.0));
            }
            rig.apply();
            rig.engine.publish();
            rig.frame();
        }
        rig.until(
            "the host confirms three MASTER BPM steps",
            Rig::DEADLINE,
            Rig::frame,
            |rig| (f64::from(mock::host(rig).tempo()) - 120.3).abs() < 1e-9,
        );
        assert_eq!(
            rig.text("clock.bpm").as_deref(),
            Some("120.30"),
            "the bar draws the confirmed tempo"
        );
    })
    .await;
    rig.close().await;
}

fn steepest(pcm: &[f32]) -> f32 {
    pcm.iter()
        .zip(&pcm[usize::from(consts::CHANNELS)..])
        .map(|(before, after)| (after - before).abs())
        .fold(0.0, f32::max)
}

fn pitch(rig: &mut Rig, pcm: &[f32]) -> f64 {
    let rate = f64::from(mock::host(rig).sample_rate().get());
    let left: Vec<f32> = pcm
        .iter()
        .step_by(usize::from(consts::CHANNELS))
        .copied()
        .collect();
    let rising: f64 = left
        .windows(2)
        .filter(|pair| pair[0] < 0.0 && pair[1] >= 0.0)
        .count()
        .as_();
    let seconds: f64 = left.len().as_();
    rising * rate / seconds
}

fn assert_pitch(heard: f64, want: f64, what: &str) {
    assert!(
        (heard - want).abs() <= consts::PITCH_TOLERANCE * want,
        "{what}: heard {heard:.1} Hz, want {want:.1} Hz"
    );
}

fn longest_silence(pcm: &[f32], floor: f32) -> usize {
    pcm.iter()
        .step_by(usize::from(consts::CHANNELS))
        .fold((0, 0), |(longest, run), sample| {
            let run = if sample.abs() <= floor { run + 1 } else { 0 };
            (longest.max(run), run)
        })
        .0
}

fn press_keylock(rig: &mut Rig) -> bool {
    rig.send("deck-a/keylock/chip/toggle", ControlAction::Activate);
    rig.apply();
    rig.engine.publish();
    rig.frame();
    rig.flag("deck.key.locked@deck=a")
}

fn pressed(rig: &mut Rig, locked: bool) -> Rendered {
    let rate = f64::from(mock::host(rig).sample_rate().get());
    let speed = f64::from(consts::KEYLOCK_SPEED);
    rig.queues[0].tick().expect("deck A takes an owner pass");
    let from = rig.queues[0].position_seconds().expect("deck A plays");
    let start = rig.rendered_frames;
    assert_eq!(press_keylock(rig), locked, "the press shows keylock");
    let _ = capture(rig, consts::SETTLE);
    let measure = capture(rig, consts::PITCH_MEASURE);
    rig.queues[0].tick().expect("deck A takes an owner pass");
    let played = rig.queues[0].position_seconds().expect("deck A plays") - from;
    let rendered: f64 = (rig.rendered_frames - start).as_();
    let wanted = speed * rendered / rate;
    assert!(
        (played - wanted).abs() <= speed / rate,
        "deck A advances {wanted:.6} s at {speed}x through the press: {played:.6} s"
    );
    measure
}

#[kithara::test(native, tokio, timeout(Long))]
async fn the_keylock_chip_holds_the_pitch_of_a_playing_deck(long_wav: String) {
    let rig = OffThread::spawn("engine", || {
        Ok::<_, Infallible>(Rig::playback().on_device())
    })
    .await
    .expect("rig fixture is infallible");
    rig.call(move |rig| {
        rig.queues[0]
            .append(long_wav.as_str())
            .expect("deck A takes the tone");
        rig.send("deck-a/play", ControlAction::Activate);
        rig.pump();
        rig.until("deck A plays the tone", Rig::DEADLINE, Rig::frame, |rig| {
            rig.queues[0].is_playing()
        });
        rig.queues[0]
            .configure_track(TrackSettingsChange::Speed(consts::KEYLOCK_SPEED))
            .expect("deck A takes +8%");
        rig.pump();
        let _ = capture(rig, consts::SETTLE);
        let locked = capture(rig, consts::PITCH_MEASURE);
        let heard = pitch(rig, &locked.pcm);
        assert_pitch(heard, consts::TONE_HZ, "the default keylock at +8%");

        let unlocked = pressed(rig, false);
        let heard = pitch(rig, &unlocked.pcm);
        let sharp = consts::TONE_HZ * f64::from(consts::KEYLOCK_SPEED);
        assert_pitch(heard, sharp, "keylock off at +8%");

        let relocked = pressed(rig, true);
        let heard = pitch(rig, &relocked.pcm);
        assert_pitch(heard, consts::TONE_HZ, "keylock on again at +8%");
    })
    .await;
    rig.close().await;
}

#[kithara::test(native, tokio)]
async fn a_deck_starts_with_keylock_on() {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
        .await
        .expect("rig fixture is infallible");
    rig.call(|rig| {
        rig.pump();
        rig.frame();
        for deck in ["a", "b"] {
            assert!(
                rig.flag(&format!("deck.key.locked@deck={deck}")),
                "deck {deck} starts with keylock on"
            );
            assert!(
                !rig.flag(&format!("deck.key.lock_hidden@deck={deck}")),
                "deck {deck} shows its chip"
            );
        }
    })
    .await;
    rig.close().await;
}

struct Played {
    steady: Rendered,
    through: Vec<f32>,
}

fn through_a_step_and_a_toggle(
    rig: &mut Rig,
    mut measure: impl FnMut(&mut Rig, f64) -> Rendered,
) -> Played {
    assert!(!press_keylock(rig), "the press turns keylock off");
    let _ = capture(rig, consts::SETTLE);
    let steady = measure(rig, consts::SYNC_BPM);
    assert!(press_keylock(rig), "the press turns keylock on");
    let on = measure(rig, consts::SYNC_BPM);
    let tempo = Tempo::new(consts::STEPPED_BPM).expect("fixture tempo is in range");
    mock::host(rig)
        .set_tempo(tempo)
        .expect("the host takes the tempo");
    let settle = capture(rig, consts::SETTLE);
    let stepped = measure(rig, consts::STEPPED_BPM);
    assert!(!press_keylock(rig), "the press turns keylock off");
    let off = measure(rig, consts::STEPPED_BPM);
    let through = joined(&[&steady, &on, &settle, &stepped, &off]);
    Played { steady, through }
}

fn joined(parts: &[&Rendered]) -> Vec<f32> {
    parts
        .iter()
        .flat_map(|part| part.pcm.iter().copied())
        .collect()
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_synced_deck_stays_on_the_beat_across_a_tempo_step_and_a_keylock_toggle(
    rhythm_a_wav: String,
) {
    let Synced { rig, served } = synced_one(rhythm_a_wav, consts::SYNC_BPM).await;
    rig.call(|rig| {
        let _ = through_a_step_and_a_toggle(rig, |rig, host_bpm| {
            assert_on_host_beats(rig, host_bpm, consts::CHANGE_BEATS)
        });
    })
    .await;
    rig.close().await;
    drop(served);
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_synced_tone_plays_on_without_a_gap_across_a_tempo_step_and_a_keylock_toggle(
    long_wav: String,
) {
    let Synced { rig, served } = synced_one(long_wav, consts::SYNC_BPM).await;
    rig.call(|rig| {
        let Played { steady, through } =
            through_a_step_and_a_toggle(rig, |rig, _| capture(rig, consts::PITCH_MEASURE));
        let peak = steady
            .pcm
            .iter()
            .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
        let silent = longest_silence(&through, peak * consts::SILENCE_SHARE);
        let allowed = frames(rig, consts::SILENT_RUN);
        assert!(
            u64::try_from(silent).expect("a run fits u64") <= allowed,
            "the tone sounds on: a silent run of {silent} frames"
        );
        let own = steepest(&steady.pcm);
        let heard = steepest(&through);
        assert!(
            heard <= own,
            "no step steeper than the steady tone's {own}: {heard}"
        );
    })
    .await;
    rig.close().await;
    drop(served);
}

#[kithara::test(native, tokio, tracing("info"), timeout(Long))]
#[case::aligned(false)]
#[case::correcting(true)]
async fn master_tempo_gestures_preserve_a_synced_keylocked_tones_level(
    #[case] correcting: bool,
    long_wav: String,
) {
    let grid = if correcting {
        grid_a_quarter_beat_late()
    } else {
        rhythm_grid()
    };
    let Synced { rig, served } = synced(vec![long_wav], consts::SYNC_BPM, |requests, tracks| {
        task::spawn(fixtures::serve_grid(requests, tracks[0], grid))
    })
    .await;
    let analysis = served.await.expect("the analysis fixture serves");
    rig.call(move |rig| {
        let _ = capture(rig, consts::SETTLE);
        rig.frame();
        assert!(rig.flag("deck.key.locked@deck=a"));
        assert!(rig.flag("deck.playback.synced@deck=a"));
        let steady = capture(rig, consts::PITCH_MEASURE);
        let reference = rms(&steady.pcm);
        assert!(reference > 0.1, "the steady synced tone is audible");

        if correcting {
            analysis.send_replace(Some(fixtures::settled_analysis(rhythm_grid())));
            rig.until(
                "the revised grid starts a source phase correction",
                Rig::DEADLINE,
                Rig::frame,
                |rig| (rig.queues[0].rate() - 1.05).abs() > 0.0005,
            );
        }

        let mut through = Vec::new();
        let mut lowest_rate = rig.queues[0].rate();
        let mut highest_rate = lowest_rate;
        for index in 0..100 {
            let target = if index % 2 == 0 {
                132.0
            } else {
                consts::SYNC_BPM
            };
            rig.send("bar/tempo", ControlAction::SetScalar(target));
            assert_eq!(rig.apply().len(), 1, "the MASTER BPM gesture is applied");
            through.extend(capture(rig, Duration::from_millis(20)).pcm);
            let rate = rig.queues[0].rate();
            lowest_rate = lowest_rate.min(rate);
            highest_rate = highest_rate.max(rate);
        }
        assert!(
            highest_rate - lowest_rate > 0.01,
            "the tempo gestures reach the playing source: {lowest_rate}..{highest_rate}"
        );
        let channels = usize::from(consts::CHANNELS);
        let window = usize::try_from(frames(rig, Duration::from_millis(50)))
            .expect("RMS window fits usize")
            * channels;
        let hop = usize::try_from(frames(rig, Duration::from_millis(10)))
            .expect("RMS hop fits usize")
            * channels;
        assert!(
            through.len() >= window,
            "the gesture produces measurable PCM"
        );
        let minimum = through
            .windows(window)
            .step_by(hop)
            .map(rms)
            .fold(f32::INFINITY, f32::min);
        let minimum_db = 20.0 * (minimum / reference).log10();
        tracing::info!(
            reference,
            minimum,
            minimum_db,
            correcting,
            "MASTER BPM keylock level"
        );
        assert!(
            minimum_db >= -1.0,
            "MASTER BPM gestures lose {minimum_db:.2} dB with SYNC and KEYLOCK"
        );
        assert_pitch(
            pitch(rig, &through),
            consts::TONE_HZ,
            "KEYLOCK during MASTER BPM gestures",
        );
    })
    .await;
    rig.close().await;
}

fn step_transpose(rig: &mut Rig, step: &str) {
    rig.send(&format!("deck-a/keylock/{step}"), ControlAction::Activate);
    rig.apply();
    rig.engine.publish();
    rig.frame();
}

#[kithara::test(native, tokio)]
async fn a_double_click_on_the_key_lock_chip_resets_the_transpose_and_keeps_key_lock() {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
        .await
        .expect("rig fixture is infallible");
    rig.call(|rig| {
        rig.pump();
        rig.frame();
        for _ in 0..3 {
            step_transpose(rig, "up");
        }
        assert_eq!(rig.text("deck.key.transpose@deck=a").as_deref(), Some("+3"));
        let locked = rig.flag("deck.key.locked@deck=a");
        for action in [
            ControlAction::Activate,
            ControlAction::Activate,
            ControlAction::DoubleActivate,
        ] {
            rig.send("deck-a/keylock/chip/toggle", action);
        }
        rig.apply();
        rig.engine.publish();
        rig.frame();
        assert_eq!(rig.flag("deck.key.locked@deck=a"), locked, "KEY LOCK");
        assert_eq!(rig.text("deck.key.transpose@deck=a").as_deref(), Some(""));
    })
    .await;
    rig.close().await;
}

fn tone_at(rig: &mut Rig, url: &str, speed: f32) {
    rig.queues[0].append(url).expect("deck A takes the tone");
    rig.send("deck-a/play", ControlAction::Activate);
    rig.pump();
    rig.until("deck A plays the tone", Rig::DEADLINE, Rig::frame, |rig| {
        rig.queues[0].is_playing()
    });
    rig.queues[0]
        .configure_track(TrackSettingsChange::Speed(speed))
        .expect("deck A takes the speed");
    rig.pump();
    let _ = capture(rig, consts::SETTLE);
}

fn stepped_up(rig: &mut Rig) -> f64 {
    step_transpose(rig, "up");
    let _ = capture(rig, consts::SETTLE);
    let measured = capture(rig, consts::PITCH_MEASURE);
    pitch(rig, &measured.pcm)
}

#[kithara::test(native, tokio, timeout(Long))]
#[case::locked(true, 1.0)]
#[case::unlocked(false, consts::KEYLOCK_SPEED)]
async fn the_transpose_steps_raise_a_playing_tone_a_semitone_a_press(
    long_wav: String,
    #[case] locked: bool,
    #[case] speed: f32,
) {
    let rig = OffThread::spawn("engine", || {
        Ok::<_, Infallible>(Rig::playback().on_device())
    })
    .await
    .expect("rig fixture is infallible");
    rig.call(move |rig| {
        tone_at(rig, &long_wav, speed);
        if !locked {
            assert!(!press_keylock(rig), "the press turns keylock off");
        }
        let readout = |rig: &Rig| rig.text("deck.key.transpose@deck=a");
        assert_eq!(readout(rig).as_deref(), Some(""), "no shift reads nothing");
        let followed = consts::TONE_HZ * if locked { 1.0 } else { f64::from(speed) };
        let once = stepped_up(rig);
        assert_pitch(once, followed * consts::SEMITONE, "one press up");
        let twice = stepped_up(rig);
        assert_pitch(
            twice,
            followed * consts::SEMITONE * consts::SEMITONE,
            "two presses up",
        );
        assert_eq!(readout(rig).as_deref(), Some("+2"));
        for _ in 0..3 {
            step_transpose(rig, "down");
        }
        assert_eq!(readout(rig).as_deref(), Some("\u{2212}1"));
        for _ in 0..12 {
            step_transpose(rig, "down");
        }
        assert_eq!(
            readout(rig).as_deref(),
            Some("\u{2212}12"),
            "the steps stop at an octave down"
        );
    })
    .await;
    rig.close().await;
}

#[kithara::test(native, tokio)]
async fn two_sync_presses_before_publication_restore_owner_intent() {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
        .await
        .expect("rig fixture is infallible");
    rig.call(|rig| {
        rig.frame();
        assert!(!rig.flag("deck.playback.sync_requested@deck=a"));
        assert!(!rig.flag("deck.playback.synced@deck=a"));

        rig.send("deck-a/sync", ControlAction::Activate);
        rig.send("deck-a/sync", ControlAction::Activate);
        let applied = rig.apply();
        assert_eq!(applied.len(), 2);
        rig.engine.publish();
        rig.frame();
        assert!(!rig.flag("deck.playback.sync_requested@deck=a"));
        assert!(!rig.flag("deck.playback.synced@deck=a"));

        rig.send("deck-a/sync", ControlAction::Activate);
        rig.pump();
        rig.frame();
        assert!(rig.flag("deck.playback.sync_requested@deck=a"));
        assert!(!rig.flag("deck.playback.synced@deck=a"));
        assert_eq!(
            rig.text("deck.playback.sync_status@deck=a").as_deref(),
            Some("SYNC REQUESTED")
        );

        rig.send("deck-a/sync", ControlAction::Activate);
        rig.send("deck-a/sync", ControlAction::Activate);
        let applied = rig.apply();
        assert_eq!(applied.len(), 2);
        rig.engine.publish();
        rig.frame();
        assert!(rig.flag("deck.playback.sync_requested@deck=a"));
        assert!(!rig.flag("deck.playback.synced@deck=a"));
    })
    .await;
    rig.close().await;
}

#[kithara::test(native, tokio, timeout(Long))]
async fn waiting_for_grid_never_confirms_actual_sync(rhythm_a_wav: String) {
    let (analysis, requests) = AnalysisHandle::channel(watch::channel(Arc::default()).1);
    let rig = OffThread::spawn("engine", move || {
        Ok::<_, Infallible>(Rig::playback_with(analysis).on_device())
    })
    .await
    .expect("rig fixture is infallible");
    let track = rig
        .call(move |rig| {
            rig.queues[0]
                .append(rhythm_a_wav.as_str())
                .expect("deck A takes the track")
        })
        .await;
    let (grid_tx, _) = watch::channel(None);
    let gate = grid_tx.clone();
    let served = task::spawn(serve_tracks(requests, vec![(track, grid_tx)]));
    rig.call(|rig| {
        rig.send("deck-a/play", ControlAction::Activate);
        rig.pump();
        rig.until(
            "deck A plays on the host clock before sync",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.flag("deck.playback.actual_available@deck=a")
                    && rig.scalar("clock.session_frame") > 0.0
            },
        );
        let tempo = Tempo::new(124.0).expect("fixture tempo is in range");
        mock::host(rig)
            .set_tempo(tempo)
            .expect("the host takes the tempo");
        rig.send("deck-a/sync", ControlAction::Activate);
        rig.pump();
        rig.until(
            "deck A waits for its grid without confirming actual SYNC",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.flag("deck.playback.sync_requested@deck=a")
                    && !rig.flag("deck.playback.synced@deck=a")
                    && rig.text("deck.playback.sync_status@deck=a").as_deref()
                        == Some("SYNC WAITING")
            },
        );
        assert!(
            rig.text("deck.track.source_kind@deck=a")
                .is_some_and(|text| text.starts_with("SYNC WAITING")),
            "rendered subtitle reflects waiting status"
        );
    })
    .await;
    gate.send_replace(Some(fixtures::settled_analysis(rhythm_grid())));
    rig.call(|rig| {
        rig.until(
            "deck A reaches actual SYNC after grid arrival and consumption",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.flag("deck.playback.synced@deck=a")
                    && rig.flag("deck.playback.actual_available@deck=a")
            },
        );
        let _ = capture(rig, consts::SETTLE);
        assert_on_host_beats(rig, 124.0, consts::MEASURED_BEATS);
    })
    .await;
    rig.close().await;
    served.abort();
}

#[kithara::test(native, tokio)]
async fn a_loaded_track_has_no_consumed_playhead_before_playback(rhythm_a_wav: String) {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
        .await
        .expect("rig fixture is infallible");
    rig.call(move |rig| {
        let id = rig.queues[0]
            .append(rhythm_a_wav.as_str())
            .expect("deck A takes the track");
        rig.queues[0].pause();
        rig.queues[0]
            .select(id, Transition::None)
            .expect("deck A loads the track");
        rig.queues[0].pause();
        rig.until(
            "deck A loads the track paused without consuming audio",
            Rig::DEADLINE,
            |rig| {
                let _ = rig.queues[0].tick();
                rig.engine.publish();
                rig.frame();
            },
            |rig| rig.queues[0].duration_seconds().is_some() && !rig.queues[0].is_playing(),
        );
        assert!(!rig.flag("deck.playback.actual_available@deck=a"));
        assert!(!rig.flag("deck.playback.synced@deck=a"));
        assert!(rig.scalar("deck.playback.position_secs@deck=a").abs() < f64::EPSILON);
        assert!(rig.scalar("deck.playback.position_normalized@deck=a").abs() < f64::EPSILON);
        assert_eq!(
            rig.text("deck.playback.tempo@deck=a").as_deref(),
            Some("\u{2014}")
        );
        assert_eq!(
            rig.text("deck.playback.bpm@deck=a").as_deref(),
            Some("\u{2014}")
        );
    })
    .await;
    rig.close().await;
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_prepared_deck_joins_a_running_host_without_ui_ticks(
    rhythm_a_wav: String,
    rhythm_b_wav: String,
) {
    let (analysis, requests) = AnalysisHandle::channel(watch::channel(Arc::default()).1);
    let rig = OffThread::spawn("engine", move || {
        Ok::<_, Infallible>(Rig::playback_with(analysis).on_device())
    })
    .await
    .expect("rig fixture is infallible");
    let (track_a, track_b) = rig
        .call(move |rig| {
            let a = rig.queues[0]
                .append(rhythm_a_wav.as_str())
                .expect("deck A takes track A");
            let b = rig.queues[1]
                .append(rhythm_b_wav.as_str())
                .expect("deck B takes track B");
            (a, b)
        })
        .await;
    let (tx_a, _) = watch::channel(Some(fixtures::settled_analysis(rhythm_grid())));
    let (tx_b, _) = watch::channel(Some(fixtures::settled_analysis(rhythm_grid())));
    let served = task::spawn(serve_tracks(
        requests,
        vec![(track_a, tx_a), (track_b, tx_b)],
    ));
    rig.call(|rig| {
        rig.send("deck-a/play", ControlAction::Activate);
        rig.pump();
        rig.until(
            "deck A plays on the host clock",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.flag("deck.playback.actual_available@deck=a")
                    && rig.scalar("clock.session_frame") > 0.0
            },
        );
        let tempo = Tempo::new(126.0).expect("fixture tempo is in range");
        mock::host(rig)
            .set_tempo(tempo)
            .expect("the host takes the tempo");
        rig.send("deck-a/sync", ControlAction::Activate);
        rig.pump();
        rig.until(
            "deck A runs synced on the host",
            Rig::DEADLINE,
            Rig::frame,
            |rig| rig.flag("deck.playback.synced@deck=a"),
        );

        rig.send("deck-b/sync", ControlAction::Activate);
        rig.send("deck-b/play", ControlAction::Activate);
        rig.pump();
        let _ = capture(rig, consts::SETTLE);
        assert_on_host_beats(rig, 126.0, consts::MEASURED_BEATS);
        rig.engine.publish();
        rig.frame();
        assert!(rig.flag("deck.playback.synced@deck=a"));
        assert!(rig.flag("deck.playback.synced@deck=b"));
        assert!(rig.flag("deck.playback.actual_available@deck=b"));
        assert!(rig.scalar("clock.session_frame") > 0.0);
    })
    .await;
    rig.close().await;
    served.abort();
}

#[kithara::test(native, tokio, timeout(Long))]
async fn a_stale_bound_seek_cannot_move_the_new_receiver(
    rhythm_a_wav: String,
    rhythm_b_wav: String,
) {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
        .await
        .expect("rig fixture is infallible");
    rig.call(move |rig| {
        let first = rig.queues[0]
            .append(rhythm_a_wav.as_str())
            .expect("first track");
        let second = rig.queues[0]
            .append(rhythm_b_wav.as_str())
            .expect("second track");
        rig.queues[0]
            .select(first, Transition::None)
            .expect("load first track");
        rig.queues[0].play();
        rig.until(
            "first track plays with duration",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.queues[0].is_playing()
                    && rig.queues[0].duration_seconds().is_some()
                    && rig.flag("deck.playback.actual_available@deck=a")
            },
        );
        let stale = rig.queues[0]
            .snapshot()
            .seek_command(1.5)
            .expect("bound seek on first track");
        let QueueCommand::SeekTrack {
            item,
            signal_origin,
            segment,
            to,
        } = stale
        else {
            panic!("expected bound SeekTrack on active track");
        };
        rig.queues[0]
            .select(second, Transition::Crossfade)
            .expect("crossfade to second track");
        rig.until(
            "second track becomes current during active crossfade overlap",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.queues[0].current().map(|track| track.id) == Some(second)
                    && rig.queues[0].is_crossfading()
            },
        );
        assert!(
            rig.queues[0].is_crossfading(),
            "stale seek is sent during active crossfade overlap"
        );
        let before = rig.scalar("deck.playback.position_secs@deck=a");
        let seek_seq_before = rig
            .snapshots
            .load()
            .lettered("a")
            .expect("deck a")
            .media
            .seek_seq;
        let deck = rig.deck("a");
        rig.engine.apply(Envelope {
            command: Command::Deck {
                deck,
                cmd: DeckCmd::SeekTrack {
                    item,
                    signal_origin,
                    segment,
                    to,
                },
            },
            seq: 999,
        });
        let _ = capture(rig, consts::PULSE);
        rig.engine.publish();
        rig.frame();
        assert_eq!(
            rig.snapshots
                .load()
                .lettered("a")
                .expect("deck a")
                .media
                .seek_seq,
            seek_seq_before,
            "stale overlap seek was rejected by owner"
        );
        assert!(
            !rig.flag("deck.playback.seek_pending@deck=a"),
            "stale overlap seek left no pending target"
        );
        rig.until(
            "second track confirms consumption without jumping",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.queues[0].current().map(|track| track.id) == Some(second)
                    && rig.flag("deck.playback.actual_available@deck=a")
            },
        );
        assert!(
            rig.scalar("deck.playback.position_secs@deck=a") < 1.2,
            "stale seek for first track did not jump second track from {before}"
        );
    })
    .await;
    rig.close().await;
}

#[kithara::test(native, tokio)]
async fn normalized_seek_and_duration_use_published_track_between_refreshes(rhythm_a_wav: String) {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
        .await
        .expect("rig fixture is infallible");
    rig.call(move |rig| {
        let id = rig.queues[0]
            .append(rhythm_a_wav.as_str())
            .expect("deck A takes the track");
        rig.queues[0]
            .select(id, Transition::None)
            .expect("deck A loads the track");
        rig.until(
            "deck A publishes the track duration",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.queues[0]
                    .snapshot()
                    .track
                    .as_ref()
                    .and_then(|track| track.duration)
                    .is_some()
            },
        );
        let published_duration = rig.queues[0]
            .snapshot()
            .track
            .as_ref()
            .and_then(|track| track.duration)
            .expect("published track duration")
            .as_secs_f64();
        rig.shows("a", |state| state.duration = 240.0);
        rig.frame();
        assert!(
            (rig.scalar("deck.playback.duration_secs@deck=a") - published_duration).abs() < 1e-6,
            "duration read follows published track instead of stale UiState"
        );
        let remain = rig
            .text("deck.playback.remain@deck=a")
            .expect("remaining time read is present");
        assert_ne!(
            remain.as_str(),
            "\u{2212}04:00",
            "remaining time follows published track instead of stale 240s UiState"
        );
        rig.send("deck-a/wave", ControlAction::SetScalar(0.5));
        rig.pump();
        rig.until(
            "normalized seek targets half of published duration, not stale 240s UiState",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.queues[0]
                    .snapshot()
                    .requested_position
                    .map(|pos| pos.as_secs_f64())
                    .or_else(|| rig.queues[0].position_seconds())
                    .is_some_and(|pos| (pos - published_duration * 0.5).abs() < 0.25)
            },
        );
    })
    .await;
    rig.close().await;
}
