use std::{
    io::{ErrorKind, Write},
    num::{NonZeroU32, NonZeroUsize},
    path::Path,
};

use kithara::{
    analysis::BeatGridModel,
    audio::AudioDecoderConfig,
    command::Seq,
    decode::{DecoderBackend, GaplessMode},
    events::{EventReceiver, TrackId},
    host::{HostConfig, HostSettings, Tap, api::Tempo},
    link::{
        GridAnswer, LinkedConfig, LinkedFactory, LinkedHost, LinkedHostCommand, LinkedHostConfig,
        SyncStatus,
    },
    platform::{
        sync::{Arc, Mutex},
        time::Duration,
        tokio::sync::broadcast::error::TryRecvError,
    },
    play::{
        CrossfaderGain, CurveShape, DeckMixSettings, DeckMixerConfig, ParameterKnot, PlayWorker,
        PlayWorkerConfig, ResourceConfig, ResourcePrep, ResourceSrc, SlotGainProgram,
    },
    queue::{
        AdvanceReason, CrossfadeLength, CrossfadeSettings, Queue, QueueConfig, QueueError,
        QueueEvent, QueueSettings, TrackSource, TrackStatus, Transition,
    },
    render::bridge::{SlotSnapshot, SlotState},
    signal::{AudioSpec, SessionFrame},
    stretch::StretchKind,
    warp::WarpConfig,
};
use kithara_integration_tests::{
    bufpool_ext::{TestPools, pools},
    event::TestEvent,
    memory_asset_store,
    offline::{
        OfflineHostHarness, TapProbe,
        linked::{
            LinkCapture, LinkObservation, LinkVerdict, LinkedOwner, LinkedQueueHandle,
            ObservedFactory,
        },
    },
    waits::wait_for_loader_done_event,
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use super::phase::{self, Trace};

const BLOCK: usize = 512;
const DECODER: DecoderBackend = DecoderBackend::Symphonia;
pub(super) const RATE: u32 = 48_000;
const TARGET_BPM: f64 = 120.0;
const FADE_S: f32 = 10.0;

type Host = OfflineHostHarness<TestPools, LinkedOwner<TestPools>>;
type Deck = LinkedQueueHandle<TestPools>;

#[derive(Clone, Copy, Serialize)]
struct Boundary {
    session_frame: i64,
    lane_frame: u64,
    segment: u64,
    raw_s: f64,
    media_origin_s: f64,
    media_s: f64,
}

fn boundary(slot: &SlotSnapshot) -> Option<Boundary> {
    let mark = slot.mark?;
    let source = slot.source?;
    let origin = source.media_origin?;
    if slot.state != SlotState::Playing
        || !slot.gain.is_finite()
        || slot.gain <= 0.0
        || mark.lane.frame == 0
        || mark.lane.segment != source.segment
    {
        return None;
    }
    let span = source.source_span?;
    let offset = mark.lane.frame.checked_sub(source.lane_frame)?;
    if offset > span.output_frames()
        || span.position_at(offset) != Some(mark.position)
        || span.render_revision() != source.render_revision
        || span.mapping_revision() != source.mapping_revision
    {
        return None;
    }
    Some(Boundary {
        session_frame: i64::from(mark.session),
        lane_frame: mark.lane.frame,
        segment: mark.lane.segment.get(),
        raw_s: mark.position.as_secs_f64(),
        media_origin_s: origin.as_secs_f64(),
        media_s: source
            .spec
            .elapsed_since(origin, mark.position)
            .as_secs_f64(),
    })
}

#[derive(Default)]
struct Voice {
    first: Option<Boundary>,
    last: Option<Boundary>,
    min_speed: Option<f32>,
    max_speed: Option<f32>,
    unsynced: bool,
}

impl Voice {
    fn observe(&mut self, speed: f32, sync: SyncStatus) {
        self.min_speed = Some(self.min_speed.map_or(speed, |s| s.min(speed)));
        self.max_speed = Some(self.max_speed.map_or(speed, |s| s.max(speed)));
        self.unsynced |= !matches!(sync, SyncStatus::On | SyncStatus::Correcting { .. });
    }
}

fn failure(stage: &str) -> Value {
    json!({"status":"failed", "stage":stage})
}

fn queue_error(error: &QueueError) -> Value {
    let kind = match error {
        QueueError::NotReady(_) => "QueueError::NotReady",
        QueueError::Play(_) => "QueueError::Play",
        _ => "QueueError",
    };
    json!({"status":"failed","stage":"queue","kind":kind,"detail":error.to_string()})
}

#[kithara::test]
fn queue_errors_are_capture_failures() {
    for error in [
        QueueError::NotReady(TrackId::allocate()),
        QueueError::Play(kithara::play::PlayError::NotReady),
        QueueError::NoRuntime,
    ] {
        let report = queue_error(&error);
        assert_eq!(report["status"], "failed");
        assert_eq!(report["stage"], "queue");
    }
}

pub(super) async fn capture(
    paths: [&Path; 2],
    models: [&BeatGridModel; 2],
    manual: bool,
    destination: &Path,
) -> Value {
    let mut master = MasterCapture::new(destination, false);
    let mut report = match render(paths, models, manual, &mut master).await {
        Ok(report) => report,
        Err(error) => return error,
    };
    let mut solo = MasterCapture::new(destination, true);
    let replay = render(paths, models, manual, &mut solo).await;
    report["phase"] = match (replay, solo.muted_since) {
        (Ok(replay), Some(muted))
            if replay == report
                && report["limiter_reduction_db"] == 0.0
                && master.trace == solo.trace
                && muted <= phase::overlap(&report).start =>
        {
            phase::save(destination, &master.trace, solo.file.path(), &report, muted)
        }
        (Ok(_), _) => json!({"status":"unavailable","reason":"unverified isolated replay"}),
        (Err(error), _) => json!({"status":"unavailable","replay":error}),
    };
    report["pcm_sha256"] = json!(master.finish());
    report
}

async fn render(
    paths: [&Path; 2],
    models: [&BeatGridModel; 2],
    manual: bool,
    pcm: &mut MasterCapture,
) -> Result<Value, Value> {
    let pools = pools();
    let rate = NonZeroU32::new(RATE).expect("positive sample rate");
    let settings = HostSettings::builder()
        .sample_rate(rate)
        .tempo(Tempo::new(TARGET_BPM).expect("fixed session tempo"))
        .build();
    let trajectory = settings.trajectory();
    let block = u32::try_from(BLOCK).expect("block fits u32");
    let config = HostConfig::offline(pools.clone())
        .max_block_frames(NonZeroU32::new(block).expect("positive block size"))
        .settings(settings)
        .build();
    let host = Host::layered(config, None, |core| {
        LinkedHost::new(LinkedHostConfig::builder().inner(core).build())
    })
    .await
    .expect("offline Host");
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
    let observation = Arc::new(Mutex::new(LinkObservation {
        capture: Some(LinkCapture::default()),
        ..LinkObservation::default()
    }));
    let mixer = DeckMixerConfig::builder()
        .eq_bands(0)
        .sample_rate(rate)
        .slots(NonZeroUsize::new(2).expect("pair"))
        .mix(
            DeckMixSettings::builder()
                .crossfader(CrossfaderGain::checked(0.25).expect("headroom"))
                .build(),
        )
        .build();
    let warp = WarpConfig::builder()
        .backend(StretchKind::Signalsmith)
        .render_quantum_frames(NonZeroUsize::new(BLOCK).expect("render quantum"))
        .build();
    let crossfade = CrossfadeSettings {
        duration: CrossfadeLength::Seconds(FADE_S),
        ..CrossfadeSettings::default()
    };
    let queue = Queue::new(
        QueueConfig::with_factory(LinkedFactory::new(
            LinkedConfig::builder()
                .inner(ObservedFactory::new(observation.clone()))
                .trajectory(trajectory)
                .build(),
        ))
        .mixer(mixer)
        .settings(QueueSettings::builder().crossfade(crossfade).build())
        .preload_lead(Duration::from_secs(14))
        .prep(
            ResourcePrep::builder()
                .worker(worker)
                .gapless_mode(GaplessMode::Disabled)
                .block_on_underrun(true)
                .warp(warp)
                .build(),
        )
        .store(memory_asset_store())
        .should_autoplay(false)
        .build(),
    );
    let deck = host
        .insert_linked(queue, observation.clone())
        .await
        .expect("linked deck");
    let result = drive(&host, &deck, paths, models, manual, pcm, &observation).await;
    host.close().await;
    result
}

async fn append(host: &Host, deck: &Deck, path: &Path) -> Result<TrackId, Value> {
    let source = ResourceConfig::for_src(ResourceSrc::Path(path.to_path_buf()))
        .decoder(AudioDecoderConfig::builder().backend(DECODER).build())
        .store(memory_asset_store())
        .build();
    let control = deck.control().clone();
    host.run(move || control.append(TrackSource::Config(Box::new(source))))
        .await
        .map_err(|error| queue_error(&error))
}

async fn deliver(
    host: &Host,
    deck: &Deck,
    items: [TrackId; 2],
    models: [&BeatGridModel; 2],
    answered: &mut Vec<(TrackId, Seq)>,
) -> Result<(), Value> {
    let loads = deck.observe(|observation| {
        observation
            .loads
            .iter()
            .copied()
            .filter(|(item, seq)| {
                observation
                    .dispatcher
                    .contains(&(*seq, LinkVerdict::Applied))
                    && !answered.contains(&(*item, *seq))
            })
            .collect::<Vec<_>>()
    });
    for (item, seq) in loads {
        let index = items
            .iter()
            .position(|&id| id == item)
            .expect("loaded pair member");
        host.send(LinkedHostCommand::Grid {
            deck: deck.id(),
            answer: GridAnswer {
                item,
                model: Ok(models[index].clone()),
            },
        })
        .await
        .map_err(|_| failure("grid delivery"))?;
        answered.push((item, seq));
    }
    Ok(())
}

async fn observe_voices(
    deck: &Deck,
    items: [TrackId; 2],
    voices: &mut [Voice; 2],
) -> Result<[bool; 2], Value> {
    let snapshot = deck.read_snapshot().await;
    let mut playing = [false; 2];
    for (track, slot) in snapshot {
        let Some(i) = items.iter().position(|&id| id == track.track.item) else {
            continue;
        };
        if track.sync == SyncStatus::Unsyncable {
            return Err(
                json!({"status":"failed","stage":"sync","kind":"SyncStatus::Unsyncable","side":i}),
            );
        }
        if boundary(&slot).is_some() {
            if !track.track.speed.is_finite() || track.track.speed <= 0.0 {
                return Err(failure("invalid playback speed"));
            }
            playing[i] = true;
            voices[i].observe(track.track.speed, track.sync);
        }
    }
    Ok(playing)
}

fn consume(
    observed: &mut LinkObservation,
    items: [TrackId; 2],
    voices: &mut [Voice; 2],
    pcm: &mut MasterCapture,
) -> Result<Option<i64>, Value> {
    let capture = observed.capture.as_mut().expect("native queue capture");
    for (_, owner, _, slot) in capture.consumed.drain(..) {
        if let Some(point) = boundary(&slot) {
            let index = items
                .iter()
                .position(|&id| id == owner)
                .expect("pair owner");
            voices[index].first.get_or_insert(point);
            voices[index].last = Some(point);
            pcm.trace[index].record(&slot);
            if index == 0 && pcm.isolate {
                if slot.output.gain() == 0.0 && slot.output.program().is_some() {
                    pcm.muted_since.get_or_insert(point.session_frame);
                } else {
                    pcm.muted_since = None;
                }
            }
        }
    }
    if !capture.faults.is_empty() {
        return Err(failure("deck fault or underrun"));
    }
    Ok(capture
        .faded
        .iter()
        .chain(&capture.ended)
        .find(|(id, ..)| *id == items[0])
        .map(|(_, _, frame)| i64::from(*frame)))
}

fn read_advance(
    events: &mut EventReceiver<TestEvent>,
    incoming: TrackId,
    advance: &mut Option<AdvanceReason>,
) -> Result<(), Value> {
    loop {
        match events.try_recv() {
            Ok(envelope) => {
                if let TestEvent::Queue(QueueEvent::CurrentTrackAdvance {
                    id: Some(id),
                    reason,
                }) = envelope.event
                    && id == incoming
                    && advance.replace(reason).is_some()
                {
                    return Err(failure("duplicate incoming advance"));
                }
            }
            Err(TryRecvError::Empty) => return Ok(()),
            Err(_) => return Err(failure("queue event stream lost")),
        }
    }
}

struct MasterCapture {
    file: NamedTempFile,
    digest: Sha256,
    bytes: Vec<u8>,
    signal: bool,
    isolate: bool,
    muted_since: Option<i64>,
    trace: [Trace; 2],
}

impl MasterCapture {
    fn new(destination: &Path, isolate: bool) -> Self {
        Self {
            file: NamedTempFile::new_in(destination).expect("Master PCM"),
            digest: Sha256::new(),
            bytes: Vec::with_capacity(BLOCK * 8),
            signal: false,
            isolate,
            muted_since: None,
            trace: [Trace::default(), Trace::default()],
        }
    }

    fn record(&mut self, master: &mut TapProbe) -> Result<(), Value> {
        let samples = master.drain();
        if master.drops() != 0 || samples.len() != BLOCK * 2 {
            return Err(failure("Master tap dropped frames"));
        }
        self.bytes.clear();
        for sample in samples {
            if !sample.is_finite() {
                return Err(failure("nonfinite PCM"));
            }
            self.signal |= sample != 0.0;
            self.bytes.extend_from_slice(&sample.to_le_bytes());
        }
        self.digest.update(&self.bytes);
        self.file.write_all(&self.bytes).expect("write Master PCM");
        Ok(())
    }

    fn finish(self) -> String {
        let hash = hex::encode(self.digest.finalize());
        let target = self.file.path().with_file_name(format!("{hash}.f32le"));
        if let Err(error) = self.file.persist_noclobber(&target) {
            assert_eq!(error.error.kind(), ErrorKind::AlreadyExists);
            assert_eq!(super::file_digest(&target).expect("existing PCM"), hash);
        }
        hash
    }
}

async fn mute(host: &Host, deck: &Deck, item: TrackId) -> Result<(), Value> {
    let at = SessionFrame::new(i64::try_from(host.position() + 8192).expect("future frame"));
    let knot = ParameterKnot::new(at, 0.0, CurveShape::HOLD).expect("mute");
    let program = SlotGainProgram::new(vec![knot]).expect("held gain");
    let control = deck.control().clone();
    host.run(move || control.gain_program(item, program))
        .await
        .map_err(|error| queue_error(&error))
}

async fn drive(
    host: &Host,
    deck: &Deck,
    paths: [&Path; 2],
    models: [&BeatGridModel; 2],
    manual: bool,
    pcm: &mut MasterCapture,
    observation: &Mutex<LinkObservation>,
) -> Result<Value, Value> {
    let mut master = host
        .attach_tap(Tap::Master, BLOCK * 8)
        .await
        .expect("Master tap");
    host.send(LinkedHostCommand::Sync {
        deck: deck.id(),
        on: true,
    })
    .await
    .map_err(|_| failure("enable sync"))?;
    let items = [
        append(host, deck, paths[0]).await?,
        append(host, deck, paths[1]).await?,
    ];
    let mut events = deck.control().subscribe();
    let mut mute_sent = false;
    let mut voices = [Voice::default(), Voice::default()];
    let mut answered = Vec::new();
    let mut play_sent = false;
    let mut next_frame = None;
    let mut advance = None;
    let mut overlap_blocks = 0_u32;
    let mut terminal = None;
    let mut settled = false;
    let duration = models[0].as_raw().duration.unwrap_or(600.0);
    let limit = duration * (models[0].as_raw().bpm / TARGET_BPM).max(1.0) + 32.0;
    let spec = AudioSpec::stereo(NonZeroU32::new(RATE).expect("positive sample rate"));
    let block_frames = u64::try_from(BLOCK).expect("block frames");
    let limit_frames = spec
        .frame_at(Duration::from_secs_f64(limit))
        .expect("render limit");
    while host.position() < limit_frames {
        let control = deck.control().clone();
        let (_, _, tick) = host.render_timed(BLOCK, move |_| control.tick()).await;
        tick.map_err(|error| queue_error(&error))?;
        pcm.record(&mut master)?;
        if host.position() == block_frames {
            wait_for_loader_done_event(
                &mut events,
                deck.control(),
                items[0],
                Duration::from_secs(15),
            )
            .await
            .map_err(|_| failure("outgoing load"))?;
        }
        deliver(host, deck, items, models, &mut answered).await?;
        if !play_sent && answered.iter().any(|&(item, _)| item == items[0]) {
            let control = deck.control().clone();
            host.run(move || control.play()).await;
            play_sent = true;
        }
        let playing = observe_voices(deck, items, &mut voices).await?;
        terminal = consume(&mut observation.lock(), items, &mut voices, pcm)?;
        if pcm.isolate && !mute_sent && playing[0] {
            mute(host, deck, items[0]).await?;
            mute_sent = true;
        }
        read_advance(&mut events, items[1], &mut advance)?;
        for item in items {
            if let Some(TrackStatus::Failed(reason)) = deck.track(item).map(|t| t.status) {
                return Err(
                    json!({"status":"failed","stage":"load","kind":format!("{:?}", reason.kind)}),
                );
            }
        }
        if manual
            && next_frame.is_none()
            && playing[0]
            && voices[0].last.is_some_and(|point| point.media_s >= 2.0)
            && deck.current().is_some_and(|t| t.id == items[0])
        {
            let control = deck.control().clone();
            host.run(move || control.next(Transition::Crossfade))
                .await
                .map_err(|error| queue_error(&error))?;
            next_frame = Some(host.position());
        }
        if playing == [true, true] {
            overlap_blocks += 1;
        }
        if terminal.is_some() && playing == [false, true] && !deck.is_crossfading() {
            settled = true;
            break;
        }
    }
    let starts = deck.observe(|o| {
        let capture = o.capture.as_ref().expect("native starts");
        items.map(|id| {
            capture
                .starts
                .iter()
                .find(|(owner, ..)| *owner == id)
                .map(|(_, _, at, _)| i64::from(*at))
        })
    });
    let expected = if manual {
        AdvanceReason::UserNext
    } else {
        AdvanceReason::NaturalEof
    };
    if advance != Some(expected) {
        return Err(
            json!({"status":"failed","stage":"incoming advance","reason":format!("{advance:?}")}),
        );
    }
    if !settled
        || !pcm.signal
        || manual != next_frame.is_some()
        || !matches!((starts, terminal), ([Some(a), Some(b)], Some(end)) if 0 <= a && a < b && b < end)
        || voices
            .iter()
            .any(|v| v.first.is_none() || v.min_speed.is_none() || v.unsynced)
        || !items
            .iter()
            .all(|id| answered.iter().any(|(item, _)| item == id))
    {
        return Err(failure("incomplete synchronized handover"));
    }
    let overlap = spec
        .duration_for(u64::from(overlap_blocks) * block_frames)
        .expect("overlap");
    let reduction = host.with(|h| h.take_limiter_reduction()).await;
    Ok(json!({
        "status":"captured", "sample_rate": RATE, "channels":2,
        "limiter_reduction_db":reduction, "crossfader_gain":0.25,
        "decoder_backend": DECODER.to_string(),
        "advance_reason": format!("{expected:?}"),
        "target_bpm":TARGET_BPM, "requested_crossfade_s":FADE_S, "next_frame":next_frame,
        "start_frames":starts, "outgoing_end_frame":terminal, "frames":host.position(),
        "measurement_block_frames":BLOCK,
        "incoming_first":voices[1].first, "outgoing_last":voices[0].last,
        "skipped_intro_s":null, "skipped_outro_s":null,
        "skipped_audio_unavailable":"consumed marks describe block boundaries",
        "overlap_s":overlap.as_secs_f64(),
        "speed_bounds":voices.map(|v| [v.min_speed, v.max_speed]),
        "target_speed_ratios":models.map(|model| TARGET_BPM / model.as_raw().bpm),
    }))
}

#[kithara::test]
fn consumed_mark_uses_the_matching_source_clock() {
    use std::num::NonZeroU64;

    use kithara::{
        render::{LaneFrame, bridge::SlotMark},
        signal::{AudioChunkInfo, SegmentId, SourceSpan},
    };

    let lane = LaneFrame {
        segment: SegmentId::FIRST,
        frame: 48_000,
    };
    let offset = 137;
    let start = 49_200 - 2 * offset;
    let mut source = AudioChunkInfo {
        segment: lane.segment,
        lane_frame: lane.frame - offset,
        frames: 512,
        media_origin: Some(Duration::from_millis(25)),
        ..AudioChunkInfo::default()
    };
    let span = SourceSpan::new(start, start + 1_024, source.spec.sample_rate, 512)
        .expect("two source frames per lane frame");
    source.source_span = Some(span);
    let slot = SlotSnapshot {
        state: SlotState::Playing,
        gain: 1.0,
        mark: Some(SlotMark {
            session: SessionFrame::new(72_000),
            lane,
            position: Duration::from_millis(1_025),
        }),
        source: Some(source),
        ..SlotSnapshot::default()
    };
    let consumed = boundary(&slot).expect("matched mark");
    assert_eq!(consumed.session_frame, 72_000);
    assert_eq!(consumed.media_s, 1.0);
    for gain in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        assert!(boundary(&SlotSnapshot { gain, ..slot }).is_none());
    }
    let mut end = slot;
    let mark = end.mark.as_mut().expect("mark");
    mark.lane.frame = source.lane_frame + 512;
    mark.position = span.position_at(512).expect("chunk end");
    assert!(boundary(&end).is_some());
    for invalid in [
        AudioChunkInfo {
            lane_frame: source.lane_frame + 1,
            ..source
        },
        AudioChunkInfo {
            lane_frame: lane.frame + 1,
            ..source
        },
        AudioChunkInfo {
            lane_frame: lane.frame - 513,
            ..source
        },
        AudioChunkInfo {
            segment: SegmentId::FIRST.next(),
            ..source
        },
        AudioChunkInfo {
            render_revision: 1,
            ..source
        },
        AudioChunkInfo {
            mapping_revision: NonZeroU64::new(1),
            ..source
        },
        AudioChunkInfo {
            source_span: None,
            ..source
        },
    ] {
        let mismatched = SlotSnapshot {
            source: Some(invalid),
            ..slot
        };
        assert!(boundary(&mismatched).is_none());
    }
}
