use std::{
    collections::BTreeMap,
    env,
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

use ::kithara::{
    abr::{AbrHandle, AbrMode},
    assets::{AssetEvent, AssetStore, StorageBackend},
    audio::{AudioEvent, DecoderEvent, SeekLifecycleStage},
    bufpool::HasPool,
    decode::DecoderBackend,
    download::{Downloader, DownloaderEvent},
    events::{BusEvent, Envelope, EventBus, EventReceiver, EventSet, TrackId},
    file::FileReaderEvent,
    hls::{DrmEvent, HlsEvent},
    host::{HostConfig, Tap},
    platform::{
        time::{Duration, sleep, timeout},
        tokio::{
            self,
            sync::broadcast::{
                self,
                error::{RecvError, TryRecvError},
            },
        },
    },
    play::{
        PlayWorker, PlayWorkerConfig, ResourceConfig, ResourcePrep, ResourceSrc, SourceProtocol,
    },
    queue::{Queue, QueueConfig, QueueControl, QueueEvent, TrackSource, TrackStatus, Transition},
    render::bridge::{DeckEvent, RtMetricsSnapshot},
    signal::AudioSpec,
};
use kithara_test_utils::kithara;
use serde_json::{Value, json};
use url::Url;

use crate::{
    audio_artifact::{AudioArtifactSet, artifact_label, audio_artifact_path},
    bufpool_ext::{TestPools, pools},
    event::TestEvent,
    hls_fixture::create_test_downloader,
    offline::{OfflineQueue, QueueTicker, TapProbe},
    usdt_trace,
    user_sim::actions::Action,
};

/// Tolerance window around the seek target. The reader snaps to
/// keyframe / segment boundaries, so an exact match is not realistic.
pub const SEEK_TARGET_TOLERANCE_S: f64 = 1.5;
/// If a track auto-advances within this window of `duration`, treat it as
/// natural EOF, not a false-EOF bug. Larger than seek tolerance so decode
/// can finish residual audio before EOF.
pub const NATURAL_EOF_WINDOW_S: f64 = 3.0;
/// Product render blocks one harness turn takes before it re-reads the
/// playhead and ticks the queue, the way an app update loop would. At
/// 512-frame blocks and 44.1 kHz one turn carries ~0.186 s of audio.
const RENDER_BATCH_BLOCKS: u64 = 16;
/// Render turns one action can spend waiting for the state it asked for - a
/// seek landing, a track handover, the entry warmup, a quality switch. The
/// 8 s wall budget this replaces bought exactly 800 paced 512-frame blocks,
/// which is the 9.29 s of audio 50 turns render.
const ACTION_TURNS: u32 = 50;
/// Consecutive turns with no playhead advance before a stuck playhead is a
/// SILENT HANG. 2.97 s of rendered audio, against the 3.48 s the 3 s wall
/// window allowed at the paced cadence: the detector is tighter, not looser.
const STAGNATION_TURNS: u32 = 16;

pub struct SimHarness {
    queue: OfflineQueue<TestPools>,
    downloader: Downloader,
    store: AssetStore<TestPools>,
    ticker: QueueTicker,
    memory_release: Option<EventReceiver<BusEvent>>,
    track_ids: Vec<TrackId>,
    /// Captured codec of the playing variant. Updated by
    /// `enter_track` and on each successful quality switch; the
    /// `SetQuality` action compares the codec before and after the
    /// switch to catch cross-codec recreate regressions.
    last_known_codec: Option<String>,
    capture: Option<SimCapture>,
    _capture_trace: Option<usdt_trace::Scope>,
}

struct SimCapture {
    root: PathBuf,
    label: String,
    spec: AudioSpec,
    tap: TapProbe,
    underruns: broadcast::Receiver<DeckEvent>,
    events: EventReceiver<TestEvent>,
    source_topics: EventReceiver<CaptureSourceEvent>,
    pcm: Vec<f32>,
    batches: Vec<Value>,
    markers: Vec<Value>,
    underrun_edges: Vec<DeckEvent>,
    source_events: Vec<String>,
    metrics_start: RtMetricsSnapshot,
    delivered: u64,
}

#[derive(Clone, Debug, EventSet)]
enum CaptureSourceEvent {
    Drm(DrmEvent),
    FileReader(FileReaderEvent),
}

fn drain_source_topics(
    receiver: &mut EventReceiver<CaptureSourceEvent>,
    envelopes: &mut Vec<String>,
    closed: bool,
) -> Result<(), TryRecvError> {
    loop {
        match receiver.try_recv() {
            Ok(envelope) => envelopes.push(format!("{envelope:?}")),
            Err(TryRecvError::Empty) => return Ok(()),
            Err(TryRecvError::Closed) if closed => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

fn metrics_value(metrics: RtMetricsSnapshot) -> Value {
    json!({
        "decode_errors": metrics.decode_errors(), "evicted_playing": metrics.evicted_playing(),
        "event_overflows": metrics.event_overflows(), "underruns": metrics.underruns(),
    })
}

impl SimCapture {
    fn drain(&mut self, rendered: u64, cursor: u64, metrics: RtMetricsSnapshot, closed: bool) {
        self.tap
            .drain_exact_into(&mut self.pcm, rendered, self.spec.channels())
            .expect("complete Output PCM");
        self.delivered = self
            .delivered
            .checked_add(rendered)
            .expect("capture frame count");
        assert_eq!(
            self.tap.writer_alive(),
            !closed,
            "Output tap writer lifetime"
        );
        assert_eq!(
            u64::try_from(self.pcm.len() / usize::from(self.spec.channels()))
                .expect("capture frames"),
            self.delivered
        );
        assert_eq!(
            metrics.event_overflows(),
            self.metrics_start.event_overflows(),
            "mixer event overflow invalidates observation"
        );
        loop {
            match self.underruns.try_recv() {
                Ok(event) => self.underrun_edges.push(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) if closed => break,
                Err(error) => panic!("incomplete mixer underrun observation: {error}"),
            }
        }
        loop {
            match self.events.try_recv() {
                Ok(event) => {
                    assert!(
                        !matches!(event.event, TestEvent::Bus(BusEvent::Overflow { .. })),
                        "source event bus overflow"
                    );
                    if matches!(event.event, TestEvent::Drm(_)) {
                        continue;
                    }
                    self.source_events.push(format!("{event:?}"));
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) if closed => break,
                Err(error) => panic!("incomplete source event observation: {error}"),
            }
        }
        drain_source_topics(&mut self.source_topics, &mut self.source_events, closed)
            .unwrap_or_else(|error| panic!("incomplete DRM/file-reader observation: {error}"));
        self.batches.push(json!({
            "delivered_frames": rendered, "session_cursor": cursor,
            "capture_frames": self.delivered, "metrics": metrics_value(metrics),
        }));
    }

    fn persist(
        self,
        metrics_end: RtMetricsSnapshot,
        probes: Vec<usdt_trace::ProbeEvent>,
        truncated: bool,
        wait_counts: [usize; 2],
    ) {
        let set = AudioArtifactSet::new(
            &self.root,
            &self.label,
            self.spec.sample_rate.get(),
            self.spec.channels(),
        )
        .expect("user simulation artifact set");
        let mut recording = set
            .recording("output", Some(self.delivered))
            .expect("complete Output recording");
        recording
            .push(&self.pcm)
            .expect("record every captured sample");
        let output =
            AudioArtifactSet::finish(recording).expect("publish complete Output recording");
        let output = audio_artifact_path(&output).expect("Output artifact path");
        let probe_epoch = probes.iter().map(|event| event.wall_time).min();
        let probes = probes
            .into_iter()
            .map(|event| {
                json!({
                    "probe": event.probe, "target": event.target,
                    "file": event.file, "line": event.line, "thread": format!("{:?}", event.thread),
                    "fields": event.fields().collect::<BTreeMap<_, _>>(),
                    "wall_ns": u64::try_from(event.wall_time.duration_since(
                        probe_epoch.expect("a retained event has an epoch"),
                    ).as_nanos()).expect("probe observation fits nanoseconds"),
                })
            })
            .collect::<Vec<_>>();
        let mut open_underruns = BTreeMap::new();
        let mut starts = 0_u64;
        let underruns = self.underrun_edges.iter().map(|event| match event {
            DeckEvent::UnderrunStarted { slot, item, at, position } => {
                assert!(open_underruns.insert((*slot, *item), *at).is_none(), "duplicate underrun start");
                starts += 1;
                json!({
                "kind": "UnderrunStarted", "slot": slot.get(), "item": u64::from(*item),
                "session_frame": i64::from(*at), "position": position.map(|value| value.as_secs_f64()),
                })
            }
            DeckEvent::UnderrunEnded { slot, item, at, position, frames, recovered } => {
                let start = open_underruns.remove(&(*slot, *item)).expect("underrun end has its observed start");
                json!({
                "kind": "UnderrunEnded", "slot": slot.get(), "item": u64::from(*item),
                "session_frame": i64::from(*at), "position": position.map(|value| value.as_secs_f64()),
                "frames": frames, "recovered": recovered, "start_session_frame": i64::from(start),
                })
            }
            _ => unreachable!("only underrun edges are subscribed"),
        }).collect::<Vec<_>>();
        let underruns_delta = metrics_end
            .underruns()
            .checked_sub(self.metrics_start.underruns())
            .expect("the same mixer's underrun count is monotonic");
        assert_eq!(
            starts, underruns_delta,
            "current underrun edges agree with the owner counter"
        );
        let open_underruns = open_underruns.into_iter().map(|((slot, item), at)| json!({
            "slot": slot.get(), "item": u64::from(item), "start_session_frame": i64::from(at),
        })).collect::<Vec<_>>();
        let manifest = json!({
            "case": self.label, "frames": self.delivered, "channels": self.spec.channels(),
            "sample_rate": self.spec.sample_rate.get(), "output": output,
            "render_observation_complete": true, "teardown_complete": true,
            "persistence": "after render observation and original teardown",
            "batches": self.batches, "markers": self.markers, "source_events": self.source_events,
            "source_topics": ["TestEvent members", "DrmEvent", "FileReaderEvent"],
            "source_event_order": "per-topic order; envelope seq retains publication order across topics",
            "metrics_start": metrics_value(self.metrics_start), "metrics_at_render_end": metrics_value(metrics_end),
            "metrics_boundary": "last completed render, before original teardown; not post-destruction live metrics",
            "underruns_delta": underruns_delta,
            "event_overflows_delta": metrics_end.event_overflows().checked_sub(self.metrics_start.event_overflows()),
            "current_underrun_edges": underruns, "probes": probes, "probes_truncated": truncated,
            "underrun_intervals_complete": open_underruns.is_empty(), "open_underruns": open_underruns,
            "producer_wait_evidence": {
                "schema_version": 1, "status": "recorded_unvalidated",
                "clock": "kithara_platform::time::WallInstant",
                "epoch": "earliest retained probe; timestamps are relative nanoseconds",
                "entry_count": wait_counts[0], "exit_count": wait_counts[1],
            },
            "legacy_pcm_underrun_ledger": "not used: no current emitter",
        });
        let manifest = set
            .write_manifest(&manifest)
            .expect("publish UserSim capture manifest");
        let manifest = audio_artifact_path(&manifest).expect("UserSim manifest path");
        set.append_index(&manifest, Some(&output), None)
            .expect("index UserSim capture");
    }
}

/// Single owned URL+backend descriptor used to populate the queue.
///
/// `abr_mode` defaults to `Auto(None)`, matching prod `kithara-app`. Tests
/// also parametrise `Manual(idx)` to exercise ABR-on and ABR-off paths.
#[derive(Clone, Debug)]
pub struct TrackSpec {
    pub url: Url,
    pub backend: DecoderBackend,
    pub abr_mode: AbrMode,
}

impl TrackSpec {
    pub const fn new(url: Url, backend: DecoderBackend) -> Self {
        Self {
            url,
            backend,
            abr_mode: AbrMode::Auto(None),
        }
    }

    delegate::delegate! {
        to self {
            #[field(abr_mode)]
            #[expr({ $ = mode; self })]
            pub const fn with_abr_mode(mut self, mode: AbrMode) -> Self;
            #[field(backend)]
            #[expr({ $ = backend; self })]
            pub const fn with_backend(mut self, backend: DecoderBackend) -> Self;
        }
    }
}

fn scenario_store(
    cache_path: &Path,
    specs: &[TrackSpec],
) -> (AssetStore<TestPools>, Option<EventReceiver<BusEvent>>) {
    let builder = AssetStore::builder(pools());
    if !specs.is_empty()
        && specs.iter().all(|track| {
            SourceProtocol::initial(&ResourceSrc::Url(track.url.clone()))
                == Some(SourceProtocol::Hls)
        })
    {
        let events = EventBus::new(1);
        let released = events.subscribe::<BusEvent>();
        let capacity = 128usize.saturating_mul(specs.len());
        let store = builder
            .backend(StorageBackend::Memory)
            .cache_capacity(NonZeroUsize::new(capacity).expect("nonzero HLS cache capacity"))
            .event_bus(events)
            .build();
        (store, Some(released))
    } else {
        let store = builder
            .backend(StorageBackend::Disk {
                root: cache_path.to_path_buf(),
            })
            .segment_reservation(0)
            .build();
        (store, None)
    }
}

impl SimHarness {
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    pub async fn new(cache_path: &Path, specs: &[TrackSpec]) -> Self {
        let (store, memory_release) = scenario_store(cache_path, specs);
        let downloader = create_test_downloader();
        let pools = pools();
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(
                PlayWorkerConfig::builder(pools.clone()).build(),
            ))
            .block_on_underrun(true)
            .build();
        let config = QueueConfig::builder()
            .prep(prep)
            .store(store.clone())
            .downloader(downloader.clone())
            .build();
        let queue = OfflineQueue::new(HostConfig::offline(pools).build(), Queue::new(config))
            .await
            .expect("create offline queue");
        let ticker = QueueTicker::spawn(queue.control(), Duration::from_millis(50));
        let capture = if let Some(root) = env::var_os("KITHARA_AUDIO_ARTIFACT_DIR") {
            let root = PathBuf::from(root);
            assert!(
                root.is_absolute(),
                "audio artifact directory must be absolute"
            );
            let spec = queue.host().spec().await;
            let batch = usize::try_from(
                u64::from(queue.host().max_block_frames().get()) * RENDER_BATCH_BLOCKS,
            )
            .expect("render batch frames fit usize");
            let capacity = batch
                .checked_mul(usize::from(spec.channels()))
                .expect("tap capacity");
            let tap = queue
                .host()
                .attach_tap(Tap::Output, capacity)
                .await
                .expect("observe all Output PCM before warmup");
            Some(SimCapture {
                root,
                label: artifact_label(),
                spec,
                tap,
                underruns: queue.subscribe_underruns(),
                events: queue.subscribe(),
                source_topics: queue.subscribe(),
                pcm: Vec::new(),
                batches: Vec::new(),
                markers: Vec::new(),
                underrun_edges: Vec::new(),
                source_events: Vec::new(),
                metrics_start: queue.metrics(),
                delivered: 0,
            })
        } else {
            None
        };
        let capture_trace = capture.as_ref().map(|_| usdt_trace::scope());

        let mut track_ids = Vec::with_capacity(specs.len());
        for spec in specs {
            hang_tick!(format!("appending simulated track {}", spec.url));
            let cfg = ResourceConfig::for_src(
                ResourceSrc::parse(spec.url.as_str()).expect("valid track URL"),
            )
            .downloader(downloader.clone())
            .store(store.clone())
            .decoder(
                ::kithara::audio::AudioDecoderConfig::builder()
                    .backend(spec.backend)
                    .build(),
            )
            .initial_abr_mode(spec.abr_mode)
            .build();
            let id = {
                let _real_io = ::kithara::platform::flash::real_io();
                queue
                    .run(move |control| control.append(TrackSource::Config(Box::new(cfg))))
                    .await
                    .expect("queue is open while the harness is being built")
            };
            track_ids.push(id);
            hang_reset!();
        }

        Self {
            queue,
            downloader,
            store,
            ticker,
            memory_release,
            track_ids,
            last_known_codec: None,
            capture,
            _capture_trace: capture_trace,
        }
    }

    /// Apply one user-simulation action and assert the four invariants
    /// from the plan. Panics on hang, on out-of-tolerance seek landing,
    /// on spurious auto-advance, and on quality-switch cross-codec
    /// recreate - that is what gives the bug repros their teeth.
    pub async fn apply(&mut self, action: Action) {
        let label = action.label();
        self.mark_capture(&format!("{label} started"));
        tracing::debug!(action = %action.label(), "user simulation action started");
        match action {
            Action::SeekRatio(r) => self.do_seek(r, false).await,
            Action::SeekNearEnd(r) => self.do_seek(r, true).await,
            Action::SelectAt(i) => self.do_select_at(i).await,
            Action::SetQuality(idx) => self.do_set_quality(idx).await,
            Action::QualityAuto => self.do_quality_auto().await,
            Action::Pause => self.do_pause().await,
            Action::Resume => self.do_resume().await,
            Action::RenderFor(d) => self.do_render_for(d).await,
        }
        self.mark_capture(&format!("{label} completed"));
    }

    /// True when the current track has reached natural EOF and the
    /// player has stopped - there is no more audio to advance through.
    ///
    /// After natural EOF, no further `PlaybackProgress` arrives. Waiters for
    /// position progress must treat this as terminal, not a hang. Both checks
    /// avoid false positives: position within `NATURAL_EOF_WINDOW_S` of
    /// `duration`, and engine stopped. A playable tail still reports
    /// `is_playing() == true`, so the advance rule stays active.
    fn at_natural_eof(&self) -> bool {
        let duration = self.duration();
        duration > 0.0 && (duration - self.position()) <= NATURAL_EOF_WINDOW_S && !self.is_playing()
    }

    /// Wait for any in-flight seek to settle, then assert the queue is
    /// at a sane terminal state for the scenario. Used as the final
    /// step in scripted scenarios.
    pub async fn close(mut self) {
        self.mark_capture("render observation ended; original teardown begins");
        let metrics_end = self.queue.metrics();
        let cursor = self.queue.host().position();
        let Self {
            queue,
            downloader,
            store,
            mut ticker,
            memory_release,
            mut capture,
            _capture_trace: capture_trace,
            ..
        } = self;
        ticker.stop().await;
        queue.close().await;
        drop(downloader);
        let mut released = tokio::task::spawn_sync(move || store.close())
            .await
            .expect("cache close task");
        assert!(released.changed().await.is_err(), "cache backend release");
        if let Some(mut events) = memory_release {
            assert!(
                matches!(events.recv().await, Err(RecvError::Closed)),
                "memory cache release"
            );
        }
        if let Some(mut capture) = capture.take() {
            capture.drain(0, cursor, metrics_end, true);
            let (probes, truncated) = usdt_trace::recorded();
            assert!(!truncated, "probe history overflow invalidates observation");
            let wait_counts = [
                usdt_trace::count("pcm_wait_started"),
                usdt_trace::count("pcm_wait_finished"),
            ];
            drop(capture_trace);
            tokio::task::spawn_blocking(move || {
                capture.persist(metrics_end, probes, truncated, wait_counts);
            })
            .await
            .expect("UserSim artifact persistence completes");
        }
    }

    fn current_codec(&self) -> Option<String> {
        let variant = self.queue.current_variant()?;
        variant.codecs.or(variant.container)
    }

    async fn do_pause(&mut self) {
        self.queue.run(QueueControl::pause).await;
    }

    async fn do_quality_auto(&mut self) {
        let Some(handle) = self.current_abr_handle() else {
            return;
        };
        let _ = handle.set_mode(AbrMode::Auto(None));
        // One turn of work for the mode to apply, rather than a fixed sleep
        // that can fire before the engine reacts.
        self.render_step().await;
    }

    /// Advance the playhead by rendering through the product offline renderer
    /// instead of waiting out `at_least` of paced playback.
    ///
    /// Sessions block on ring underruns, so each turn advances by rendered
    /// frames. Costs match decode work on virtual and real clocks. A stopped
    /// decode parks inside `recv_outcome_blocking`'s watchdog. This keeps
    /// work-axis checks: stalling across [`STAGNATION_TURNS`], ending short,
    /// or flipping early.
    #[kithara::flash(io)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
    async fn do_render_for(&mut self, at_least: Duration) {
        /// Audio past the request a `RenderFor` can render before stopping.
        /// A live engine reaches the target well inside this bound.
        const RENDER_OVERRUN: u64 = 2;

        let target = at_least.as_secs_f64();
        let budget = self
            .queue
            .host()
            .spec()
            .await
            .frame_at(at_least)
            .expect("render target fits the offline timeline")
            .saturating_mul(RENDER_OVERRUN);

        let mut pre_pos = self.position();
        let pre_track = self.current_track_id();
        let duration = self.duration();
        let mut rendered: u64 = 0;
        let mut last_pos = pre_pos;
        let mut stagnant_turns: u32 = 0;

        while rendered < budget {
            hang_tick!(format!(
                "render for {target}: position={last_pos}, rendered={rendered}"
            ));
            if let Some(id) = pre_track
                && let Some(entry) = self.queue.track(id)
                && let TrackStatus::Failed(err) = &entry.status
            {
                panic!(
                    "[RenderFor({}ms)] track Failed mid-render: {err}",
                    at_least.as_millis()
                );
            }
            let cur = self.position();
            // Position can drop after a track switch (the new track reports
            // from 0 once it starts producing), so rebase the baseline rather
            // than compare against the previous track's high-water mark.
            if cur + 1.0 < pre_pos {
                hang_reset!();
                pre_pos = cur;
                last_pos = cur;
                stagnant_turns = 0;
            }
            if cur > last_pos + 0.05 {
                hang_reset!();
                last_pos = cur;
                stagnant_turns = 0;
            }
            if self.is_playing() {
                if cur - pre_pos >= target * 0.9 {
                    return;
                }
                if duration > 0.0 && (duration - cur).abs() < 0.5 {
                    return;
                }
                if stagnant_turns >= STAGNATION_TURNS
                    && cur < pre_pos + 0.1
                    && (duration <= 0.0 || (duration - cur).abs() >= NATURAL_EOF_WINDOW_S)
                {
                    panic!(
                        "[RenderFor({}ms)] SILENT HANG: position stuck at {cur:.3}s across \
                         {STAGNATION_TURNS} render turns (pre={pre_pos:.3}s, \
                         target_advance={target:.3}s, dur={duration:.3}s, \
                         rendered={rendered} frames)",
                        at_least.as_millis()
                    );
                }
            }
            rendered = rendered.saturating_add(self.render_step().await);
            stagnant_turns = stagnant_turns.saturating_add(1);
        }

        let post = self.position();
        let advance = post - pre_pos;
        let reached_eof = duration > 0.0 && (duration - post).abs() < 0.5;
        if !reached_eof && advance < target * 0.5 {
            panic!(
                "[RenderFor({}ms)] PARTIAL HANG: only advanced {advance:.3}s across {rendered} \
                 rendered frames (target={target:.3}s, pre={pre_pos:.3}s, post={post:.3}s, \
                 dur={duration:.3}s, playing={playing}, \
                 player_status={player_status:?}, track_status={track_status:?}, \
                 engine_load={engine_load:?})",
                at_least.as_millis(),
                playing = self.is_playing(),
                player_status = self.queue.status(),
                track_status = pre_track
                    .and_then(|id| self.queue.track(id))
                    .map(|entry| entry.status),
                engine_load = self.queue.engine_load(),
            );
        }

        if let Some(pre_id) = pre_track
            && self.current_track_id() != Some(pre_id)
            && advance < target - NATURAL_EOF_WINDOW_S
        {
            panic!(
                "[RenderFor({}ms)] SPURIOUS AUTO-ADVANCE: track flipped from {pre_id:?} to \
                 {:?} at position {post:.2}s after only {advance:.2}s of playback \
                 (requested {target:.2}s). pre_status={:?}",
                at_least.as_millis(),
                self.current_track_id(),
                self.queue.track(pre_id).map(|entry| entry.status),
            );
        }
    }

    async fn do_resume(&mut self) {
        self.queue.run(QueueControl::play).await;
    }

    async fn do_seek(&mut self, ratio: f64, near_end: bool) {
        let action_label = if near_end {
            format!("SeekNearEnd({ratio:.3})")
        } else {
            format!("SeekRatio({ratio:.3})")
        };
        let duration = self.duration();
        assert!(
            duration > 0.0,
            "[{action_label}] duration unknown — track did not load before seek"
        );
        let target = (duration * ratio).clamp(0.0, duration);
        let pre_track = self.current_track_id();
        let pre_pos = self.position();

        self.queue
            .run(move |queue| queue.seek(target))
            .await
            .unwrap_or_else(|e| panic!("[{action_label}] queue.seek returned Err: {e}"));

        // Settle on the seek by driving the product renderer forward: each
        // turn renders a batch and ticks the queue, so the playhead the queue
        // publishes is the audio the sink consumed. `ACTION_TURNS`
        // bounds the work one settle can cost and still fails a real hang
        // loudly. Per turn we re-check the Failed + track-flip invariants so a
        // false-EOF auto-advance is surfaced as the SPURIOUS AUTO-ADVANCE
        // panic below rather than as a misleading settle timeout.
        //
        // `last_old_pos` is the highest position observed while still on the
        // pre-seek track. On a flip this is the seek's landing point on the
        // *old* track - for a legitimate near-end EOF that is ≈`duration`, so
        // the carve-out below classifies it correctly instead of mis-reading
        // the new track's reset-to-0 position.
        let mut last_old_pos = pre_pos;
        let settled = self
            .render_until(ACTION_TURNS, |harness| {
                if let Some(entry) = pre_track.and_then(|id| harness.queue.track(id))
                    && let TrackStatus::Failed(err) = &entry.status
                {
                    panic!("[{action_label}] track entered Failed during seek: {err}");
                }
                // A flip OFF a live pre-seek track stops the settle and is
                // handed to the SPURIOUS AUTO-ADVANCE logic below. But when the
                // queue had already ended before this seek (`pre_track == None`,
                // last track played to natural EOF), the seek is a
                // Superpowered-style revive: the cursor flips None->the revived
                // track by design. Keep waiting for the seek target instead, so
                // the revive is validated by reaching it.
                if pre_track.is_some() && harness.current_track_id() != pre_track {
                    return true;
                }
                let cur = harness.position();
                last_old_pos = cur;
                (cur - target).abs() <= SEEK_TARGET_TOLERANCE_S
            })
            .await;
        assert!(
            settled,
            "[{action_label}] HANG: seek to {target:.2}s never settled across \
             {ACTION_TURNS} render turns (pre={pre_pos:.2}s, post={post:.2}s, \
             dur={duration:.2}s)",
            post = self.position()
        );
        let landed = last_old_pos;

        // Only a flip OFF a live pre-seek track can be a spurious auto-advance
        // (Bug #5). A revive from an already-ended queue (`pre_track == None`,
        // last track at natural EOF) legitimately flips None->the revived track
        // and is validated by the settle above reaching the seek target, so it
        // is not treated as an auto-advance.
        if pre_track.is_some() && self.current_track_id() != pre_track {
            // Two cases:
            //   (a) `near_end == true` and the seek landed inside the
            // NATURAL_EOF_WINDOW - legitimate natural EOF after a
            //       deliberately-tail-targeted seek. NOT a bug, return.
            // (b) anything else - false-EOF auto-advance (Bug #5).
            //
            // The legitimacy carve-out is only for `SeekNearEnd`; a
            // regular `SeekRatio` must never legitimately land close
            // enough to natural EOF to auto-advance, because seek
            // tolerance is well below NATURAL_EOF_WINDOW. Folding both
            // into the same branch was a mistake - it masked the bug.
            if near_end && (duration - landed).abs() <= NATURAL_EOF_WINDOW_S {
                return;
            }
            panic!(
                "[{action_label}] SPURIOUS AUTO-ADVANCE: track flipped \
                 from {pre_track:?} to {:?} during seek (target={target:.2}s, \
                 landed={landed:.2}s, dur={duration:.2}s)",
                self.current_track_id()
            );
        }
    }

    async fn do_select_at(&mut self, idx: usize) {
        let bounded = idx % self.track_ids.len();
        let id = self.track_ids[bounded];
        let mut rx = self.queue.subscribe();
        self.queue
            .run(move |queue| queue.select(id, Transition::None))
            .await
            .unwrap_or_else(|e| panic!("[SelectAt({bounded})] select failed: {e}"));
        wait_for_loaded_from(
            &self.queue,
            id,
            Duration::from_secs(20),
            Duration::from_secs(1),
            &mut rx,
        )
        .await
        .unwrap_or_else(|e| panic!("[SelectAt({bounded})] load: {e}"));
        // Drive turns until the player becomes this track - the
        // engine handover happens after `Loaded` and reaches the queue cursor
        // on a later tick. Without this step `do_render_for` captures
        // `pre_pos` from the *previous* track, racing the handover. A handover
        // that never arrives is left to the next action's own oracle, the way
        // the wall-clock wait it replaces was.
        let _ = self
            .render_until(ACTION_TURNS, |harness| {
                harness.current_track_id() == Some(id)
            })
            .await;
        // Refresh codec snapshot - picking a different track legitimately
        // changes the codec, so this is a reset, not an assertion.
        self.last_known_codec = self.current_codec();
    }

    #[kithara::flash(io)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
    async fn do_set_quality(&mut self, idx: usize) {
        let Some(handle) = self.current_abr_handle() else {
            return;
        };
        let pre_track = self.current_track_id();
        let pre_pos = self.position();
        // Captured while the track is still current (duration known) so the
        // natural-EOF carve-out below does not depend on the live
        // `position()`/`is_playing()`, which race the queue cursor at EOF.
        let pre_dur = self.duration();
        let bounded = idx % 4;
        // Subscribe BEFORE the mode change so no seek-lifecycle event can
        // slip through between the switch and the first drain: the switch
        // re-anchors the decoder with a seek, and the new anchor is what
        // keeps a legitimate backward rebase from reading as a stuck
        // playhead.
        let mut rx = self.queue.subscribe();
        if let Err(e) = handle.set_mode(AbrMode::manual(bounded)) {
            // Out-of-bounds is acceptable - fixtures with fewer
            // variants reject the request; this is expected user
            // input on a track that does not expose that quality.
            tracing::debug!(?e, idx = bounded, "set_mode out of range (expected)");
            return;
        }
        let mut baseline_pos = pre_pos;
        let mut last_pos = pre_pos;
        let mut stagnant_turns: u32 = 0;
        let mut turns: u32 = 0;
        let mut seek_rebase_allowed = false;

        while turns < ACTION_TURNS {
            hang_tick!(format!(
                "quality {bounded}: position={last_pos}, turns={turns}"
            ));
            if pre_track.is_some() && self.current_track_id() != pre_track {
                if self.current_track_id().is_none()
                    && pre_dur > 0.0
                    && (pre_dur - pre_pos) <= NATURAL_EOF_WINDOW_S
                {
                    self.last_known_codec = self.current_codec();
                    return;
                }
                panic!(
                    "[SetQuality({bounded})] TRACK FLIPPED across quality switch \
                     (pre={pre_track:?}, post={:?}, pre_pos={pre_pos:.2}s)",
                    self.current_track_id()
                );
            }
            if let Some(id) = pre_track
                && let Some(entry) = self.queue.track(id)
                && let TrackStatus::Failed(err) = &entry.status
            {
                panic!("[SetQuality({bounded})] track Failed mid-switch: {err}");
            }

            loop {
                hang_tick!(format!("quality {bounded}: draining seek receipts"));
                match rx.try_recv() {
                    Ok(envelope) => match &envelope.event {
                        TestEvent::Audio(AudioEvent::SeekLifecycle {
                            stage: SeekLifecycleStage::SeekApplied,
                            ..
                        }) => {
                            seek_rebase_allowed = true;
                        }
                        TestEvent::Audio(AudioEvent::SeekComplete { position, .. }) => {
                            seek_rebase_allowed = true;
                            baseline_pos = position.as_secs_f64();
                            last_pos = baseline_pos;
                            stagnant_turns = 0;
                        }
                        _ => {}
                    },
                    Err(TryRecvError::Lagged(_)) => {}
                    Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                }
            }

            let cur = self.position();
            if seek_rebase_allowed && cur + 1.0 < baseline_pos {
                baseline_pos = cur;
            }
            if cur + 1.0 < last_pos || cur > last_pos + 0.05 {
                hang_reset!();
                last_pos = cur;
                stagnant_turns = 0;
            }
            if cur > baseline_pos + 0.1 || self.at_natural_eof() {
                self.last_known_codec = self.current_codec();
                return;
            }
            if stagnant_turns >= STAGNATION_TURNS {
                panic!(
                    "[SetQuality({bounded})] HANG: position stuck after switch \
                     (pre_pos={pre_pos:.2}s, baseline={baseline_pos:.2}s, \
                      last={last_pos:.2}s, post={cur:.2}s, observed_turns={turns})"
                );
            }

            self.render_step().await;
            turns = turns.saturating_add(1);
            stagnant_turns = stagnant_turns.saturating_add(1);
        }

        if !self.at_natural_eof() {
            if pre_track.is_some() && self.current_track_id() != pre_track {
                panic!(
                    "[SetQuality({bounded})] TRACK FLIPPED across quality switch \
                     (pre={pre_track:?}, post={:?}, pre_pos={pre_pos:.2}s)",
                    self.current_track_id()
                );
            }
            if let Some(id) = pre_track
                && let Some(entry) = self.queue.track(id)
                && let TrackStatus::Failed(err) = &entry.status
            {
                panic!("[SetQuality({bounded})] track Failed mid-switch: {err}");
            }
            panic!(
                "[SetQuality({bounded})] HANG: position did not clear pre-switch point \
                 (pre_pos={pre_pos:.2}s, baseline={baseline_pos:.2}s, post={:.2}s, \
                  last={last_pos:.2}s, turns={turns})",
                self.position()
            );
        }
        self.last_known_codec = self.current_codec();
    }

    /// Start track `idx`: select it, wait for Loaded, and play `warmup` past
    /// pre-roll. Then snapshot the codec as a `SetQuality` baseline.
    pub async fn enter_track(&mut self, idx: usize, warmup: Duration) {
        self.mark_capture(&format!(
            "enter_track({idx}) before select; warmup={warmup:?}"
        ));
        let id = self.track_ids[idx];
        let mut rx = self.queue.subscribe();
        self.queue
            .run(move |queue| queue.select(id, Transition::None))
            .await
            .unwrap_or_else(|e| panic!("select track {idx}: {e}"));

        wait_for_loaded_from(
            &self.queue,
            id,
            Duration::from_secs(30),
            Duration::from_secs(1),
            &mut rx,
        )
        .await
        .unwrap_or_else(|e| panic!("enter_track[{idx}] load: {e}"));

        let warmup_secs = warmup.as_secs_f64();
        let warmed = self
            .render_until(ACTION_TURNS, |harness| harness.position() >= warmup_secs)
            .await;
        assert!(
            warmed,
            "enter_track[{idx}] warmup: position stayed at {:.2}s below {warmup_secs:.2}s \
             across {ACTION_TURNS} render turns",
            self.position()
        );

        self.last_known_codec = self.current_codec();
        self.mark_capture(&format!("enter_track({idx}) warmup complete"));
    }

    fn mark_capture(&mut self, label: &str) {
        if let Some(capture) = self.capture.as_mut() {
            capture.markers.push(json!({
                "label": label, "frame": capture.delivered,
                "session_cursor": self.queue.host().position(),
                "track": self.queue.current().map(|track| u64::from(track.id)),
                "position_seconds": self.queue.position_seconds(),
            }));
        }
    }

    pub fn queue(&self) -> &QueueControl<TestPools> {
        &self.queue
    }

    /// One app update turn: render a batch offline, then tick the queue to
    /// publish sink progress. Returns frames rendered; cached position moves
    /// only inside `tick`.
    #[kithara::flash(io)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
    async fn render_step(&mut self) -> u64 {
        let batch = u64::from(self.queue.host().max_block_frames().get())
            .saturating_mul(RENDER_BATCH_BLOCKS);
        if let Some(capture) = self.capture.as_mut() {
            let samples = usize::try_from(batch)
                .expect("render batch frames")
                .checked_mul(usize::from(capture.spec.channels()))
                .expect("render batch samples");
            capture.pcm.reserve(samples);
        }
        let mut rx = self.queue.subscribe();
        let mut observed_frames = self.queue.host().rendered_frames();
        let rendered = {
            let step = async {
                tracing::debug!(
                    batch,
                    cursor = self.queue.host().position(),
                    "user simulation render batch submitted"
                );
                let rendered = self.queue.host().render_forward(batch).await;
                tracing::debug!(
                    rendered,
                    "user simulation render batch complete; queue tick submitted"
                );
                let _ = self.queue.run(QueueControl::tick).await;
                tracing::debug!("user simulation queue tick complete");
                rendered
            };
            tokio::pin!(step);
            loop {
                hang_tick!(format!(
                    "user simulation renders track {:?}",
                    self.current_track_id()
                ));
                tokio::select! {
                    rendered = &mut step => {
                        hang_reset!();
                        break rendered;
                    }
                    () = sleep(Duration::from_millis(100).min(__hang_detector.remaining())) => {
                        let rendered_frames = self.queue.host().rendered_frames();
                        if rendered_frames > observed_frames {
                            observed_frames = rendered_frames;
                            hang_reset!();
                        }
                        let active_track = self.current_track_id();
                        loop {
                            match rx.try_recv() {
                                Ok(ev) => {
                                    if let Some(current) = active_track {
                                        let source_progress = is_track_source_progress(&ev, current);
                                        let status_progress = matches!(
                                            &ev.event,
                                            TestEvent::Queue(QueueEvent::TrackStatusChanged {
                                                id,
                                                ..
                                            }) if *id == current
                                        );
                                        if source_progress || status_progress {
                                            hang_reset!();
                                        }
                                    }
                                }
                                Err(TryRecvError::Lagged(_)) => {}
                                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                            }
                        }
                    }
                }
            }
        };
        if let Some(capture) = self.capture.as_mut() {
            capture.drain(
                rendered,
                self.queue.host().position(),
                self.queue.metrics(),
                false,
            );
        }
        rendered
    }

    /// Render turns until `done` sees the state it waits for, at most `turns`
    /// of them. Returns whether it landed.
    #[kithara::flash(io)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
    async fn render_until(&mut self, turns: u32, mut done: impl FnMut(&Self) -> bool) -> bool {
        let mut observed = (self.current_track_id(), self.position(), self.is_playing());
        for _ in 0..turns {
            hang_tick!(format!("user simulation awaits state after {observed:?}"));
            if done(self) {
                hang_reset!();
                return true;
            }
            self.render_step().await;
            let progress = (self.current_track_id(), self.position(), self.is_playing());
            if progress != observed {
                observed = progress;
                hang_reset!();
            }
        }
        done(self)
    }

    pub fn track_id(&self, idx: usize) -> TrackId {
        self.track_ids[idx]
    }

    delegate::delegate! {
        to self.queue {
            pub fn subscribe(&self) -> EventReceiver<TestEvent>;
            fn current_abr_handle(&self) -> Option<AbrHandle>;
            #[expr($.unwrap_or(0.0))]
            #[call(position_seconds)]
            fn position(&self) -> f64;
            #[expr($.unwrap_or(0.0))]
            #[call(duration_seconds)]
            fn duration(&self) -> f64;
            fn is_playing(&self) -> bool;
            #[expr($.map(|e| e.id))]
            #[call(current)]
            fn current_track_id(&self) -> Option<TrackId>;
        }
    }
}

/// Drain `recv()` once, mapping the broadcast lag/closed errors to a
/// flow-control signal. `Ok(Some(ev))` retains the delivered envelope,
/// `Ok(None)` is a recoverable lag (caller must keep waiting), and
/// `Err` is a closed bus (terminal). `recv()` parks on the virtual clock.
/// Awaiting it advances time until real state changes.
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
async fn recv_event(
    rx: &mut EventReceiver<TestEvent>,
) -> Result<Option<Envelope<TestEvent>>, String> {
    hang_tick!("user simulation awaits a player event".to_owned());
    let answer = timeout(__hang_detector.remaining(), rx.recv()).await;
    hang_tick!("user simulation awaits a player event".to_owned());
    hang_reset!();
    match answer.map_err(|_| "player event wait stopped progressing".to_owned())? {
        Ok(env) => Ok(Some(env)),
        Err(RecvError::Lagged(_)) => Ok(None),
        Err(RecvError::Closed) => Err("event bus closed".to_string()),
    }
}

/// Convert an `AudioEvent::PlaybackProgress` position into seconds.
/// `position_ms as f64` mirrors the established sibling tests
/// (`local_track_plays`, `hls_seek_near_end_stress`): playback
/// positions stay far below `2^53` ms, so the cast is exact.
fn progress_secs(ev: &TestEvent) -> Option<f64> {
    if let TestEvent::Audio(AudioEvent::PlaybackProgress { position_ms, .. }) = ev {
        Some(*position_ms as f64 / 1000.0)
    } else {
        None
    }
}

/// Await until the player publishes a `PlaybackProgress` whose reported
/// position satisfies `done`, OR `deadline` (a virtual deadline under
/// flash) elapses. Returns the satisfying position on success.
///
/// Waiting on `PlaybackProgress` commits instead of polling
/// `position_seconds()` keeps the harness flash-correct. `recv()` parks on
/// the virtual clock so the engine advances, ticks, and decodes the next
/// block.
#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
async fn await_progress<S>(
    rx: &mut EventReceiver<TestEvent>,
    queue: &QueueControl<S>,
    mut done: impl FnMut(f64) -> bool,
    deadline: Duration,
) -> Result<f64, String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    // The current cached position can already satisfy the predicate
    // (the tick driver updated it before we subscribed) - check before
    // blocking so a no-op wait returns immediately.
    if let Some(p) = queue.position_seconds()
        && done(p)
    {
        return Ok(p);
    }
    let mut previous = queue.position_seconds();
    let wait = async {
        loop {
            hang_tick!(format!("awaiting playback progress: {previous:?}"));
            let Some(ev) = recv_event(rx).await? else {
                continue;
            };
            if let Some(position) = progress_secs(&ev.event) {
                if previous != Some(position) {
                    previous = Some(position);
                    hang_reset!();
                }
                if done(position) {
                    return Ok(position);
                }
            }
        }
    };
    match timeout(deadline, wait).await {
        Ok(res) => res,
        Err(_) => Err(format!(
            "no PlaybackProgress satisfied predicate within {deadline:?} \
             (last cached={:?})",
            queue.position_seconds()
        )),
    }
}

/// Waits for `id` to load while source responses keep arriving within the
/// ordinary one-second idle budget.
pub async fn wait_for_loaded<S>(
    queue: &QueueControl<S>,
    id: TrackId,
    deadline: Duration,
) -> Result<(), String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    /// Longest a loading track can go without progress before the watchdog fires.
    const LOAD_IDLE_BUDGET: Duration = Duration::from_secs(1);

    wait_for_loaded_within_idle(queue, id, deadline, LOAD_IDLE_BUDGET).await
}

/// [`wait_for_loaded`] with an explicit idle budget: the longest the awaited
/// track can go without a status change or source-loading progress.
pub async fn wait_for_loaded_within_idle<S>(
    queue: &QueueControl<S>,
    id: TrackId,
    deadline: Duration,
    idle: Duration,
) -> Result<(), String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let mut rx = queue.subscribe();
    wait_for_loaded_from(queue, id, deadline, idle, &mut rx).await
}

#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = idle, ctx = String)]
async fn wait_for_loaded_from<S>(
    queue: &QueueControl<S>,
    id: TrackId,
    deadline: Duration,
    idle: Duration,
    rx: &mut EventReceiver<TestEvent>,
) -> Result<(), String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    if let Some(entry) = queue.track(id) {
        match &entry.status {
            TrackStatus::Loaded | TrackStatus::Consumed => return Ok(()),
            TrackStatus::Failed(err) => return Err(format!("Failed: {err}")),
            TrackStatus::Pending
            | TrackStatus::Loading
            | TrackStatus::Slow
            | TrackStatus::Cancelled => {}
        }
    }
    let mut previous = queue.track(id).map(|entry| entry.status);
    let wait = async {
        loop {
            hang_tick!(format!("track {id:?} awaits loading: {previous:?}"));
            if let Some(entry) = queue.track(id) {
                if previous.as_ref() != Some(&entry.status) {
                    previous = Some(entry.status.clone());
                    hang_reset!();
                }
                match &entry.status {
                    TrackStatus::Loaded | TrackStatus::Consumed => return Ok(()),
                    TrackStatus::Failed(err) => return Err(format!("Failed: {err}")),
                    TrackStatus::Pending
                    | TrackStatus::Loading
                    | TrackStatus::Slow
                    | TrackStatus::Cancelled => {}
                }
            }
            let budget = __hang_detector.remaining();
            let answer = timeout(budget, rx.recv()).await;
            hang_tick!(format!("track {id:?} awaits loading: {previous:?}"));
            let ev = match answer {
                Ok(Ok(env)) => env,
                Ok(Err(RecvError::Lagged(_))) | Err(_) => continue,
                Ok(Err(RecvError::Closed)) => return Err("event bus closed".to_string()),
            };
            if is_track_source_progress(&ev, id) {
                hang_reset!();
            }
            if let TestEvent::Queue(QueueEvent::TrackStatusChanged { id: tid, status }) = &ev.event
                && *tid == id
            {
                match status {
                    TrackStatus::Loaded | TrackStatus::Consumed => return Ok(()),
                    TrackStatus::Failed(err) => return Err(format!("Failed: {err}")),
                    TrackStatus::Pending
                    | TrackStatus::Loading
                    | TrackStatus::Slow
                    | TrackStatus::Cancelled => {}
                }
            }
        }
    };
    match timeout(deadline, wait).await {
        Ok(res) => res,
        Err(_) => Err(format!(
            "timeout {deadline:?} (last={:?})",
            queue.track(id).map(|e| e.status)
        )),
    }
}

/// Whether attributed source work advances the awaited track's load.
///
/// Every variant counted here proves the awaited track's load moved. Fetch
/// edges are the obvious ones, but a load spends most of its wall time after
/// the last fetch edge. It is waiting for a downloader slot, transferring a
/// body that reports no per-chunk event, committing assets, and opening the
/// decoder. A predicate that counts only fetch edges reads those stretches as
/// a stall. Variants that report a stall or a failure stay excluded.
pub fn is_track_source_progress(event: &Envelope<TestEvent>, id: TrackId) -> bool {
    event.meta.track == Some(id)
        && matches!(
            &event.event,
            TestEvent::Hls(
                HlsEvent::PlaylistsLoaded { .. }
                    | HlsEvent::SegmentReadStart { .. }
                    | HlsEvent::SegmentReadComplete {
                        bytes_read: 1..,
                        ..
                    }
                    | HlsEvent::ReadProgress { .. }
                    | HlsEvent::ReaderSeek { .. }
                    | HlsEvent::CacheComplete { .. }
            ) | TestEvent::Downloader(
                DownloaderEvent::RequestEnqueued { .. }
                    | DownloaderEvent::RequestStarted { .. }
                    | DownloaderEvent::FirstByte {
                        status: 200..=299,
                        ..
                    }
                    | DownloaderEvent::BodyResumed { .. }
                    | DownloaderEvent::RequestCompleted {
                        bytes_transferred: 1..,
                        ..
                    }
            ) | TestEvent::Asset(AssetEvent::Committed { .. })
                | TestEvent::Decoder(
                    DecoderEvent::DecoderChanged { .. }
                        | DecoderEvent::GaplessResolved { .. }
                        | DecoderEvent::ResamplerConfigured { .. }
                )
                | TestEvent::Audio(
                    AudioEvent::FormatDetected { .. }
                        | AudioEvent::PlaybackResamplerConfigured { .. }
                )
                | TestEvent::Drm(DrmEvent::KeyAcquired { .. })
        )
}

pub async fn wait_for_position_at_least<S>(
    queue: &QueueControl<S>,
    min_secs: f64,
    deadline: Duration,
) -> Result<(), String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let mut rx = queue.subscribe();
    await_progress(&mut rx, queue, |p| p >= min_secs, deadline)
        .await
        .map(|_| ())
        .map_err(|_| {
            format!(
                "position never reached {min_secs:.2}s in {deadline:?} (last={:?})",
                queue.position_seconds()
            )
        })
}

#[cfg(test)]
mod capture_tests {
    use std::num::NonZeroU64;

    use ::kithara::{
        assets::{AssetResource, AssetSource},
        download::{CancelReason, RequestId},
        events::ScopeLabel,
        hls::{DrmEvent, Hls, KeyFailureStage, KeySource},
        net::NetError,
    };
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(native)]
    fn single_hls_cache_release_waits_for_the_last_resource() {
        let temp = kithara_test_utils::temp_dir();
        let url = Url::parse("https://fixture.test/master.m3u8").expect("fixture URL");
        let track = TrackSpec::new(url.clone(), DecoderBackend::default());
        let (store, release) = scenario_store(temp.path(), &[track]);
        let mut release = release.expect("single HLS fixture tracks cache release");
        assert!(store.ephemeral_cache_capacity().is_some());
        let key = store
            .scope::<Hls<TestPools>>(&AssetSource::Remote {
                url: url.clone(),
                discriminator: None,
            })
            .expect("fixture scope")
            .key(&AssetResource::Url(url))
            .expect("playlist key");
        let resource = store.acquire_resource(&key, None).expect("playlist lease");
        drop(store.close());
        assert!(matches!(release.try_recv(), Err(TryRecvError::Empty)));
        drop(resource);
        assert!(matches!(release.try_recv(), Err(TryRecvError::Closed)));
    }

    #[kithara::test(native)]
    fn all_hls_scenarios_use_memory_store_and_mixed_scenarios_keep_disk() {
        let temp = kithara_test_utils::temp_dir();
        let hls = TrackSpec::new(
            Url::parse("https://fixture.test/master.m3u8").expect("fixture URL"),
            DecoderBackend::default(),
        );
        let file = TrackSpec::new(
            Url::parse("https://fixture.test/track.mp3").expect("fixture URL"),
            DecoderBackend::default(),
        );
        let (multi, release) = scenario_store(temp.path(), &[hls.clone(), hls.clone()]);
        let release = release.expect("all-HLS fixture tracks cache release");
        assert_eq!(
            multi.ephemeral_cache_capacity().map(NonZeroUsize::get),
            Some(256)
        );
        drop(release);
        let (mixed, release) = scenario_store(temp.path(), &[hls, file]);
        assert!(release.is_none());
        assert!(mixed.ephemeral_cache_capacity().is_none());
        let (empty, release) = scenario_store(temp.path(), &[]);
        assert!(release.is_none());
        assert!(empty.ephemeral_cache_capacity().is_none());
    }

    #[kithara::test(native)]
    fn source_progress_requires_nonempty_completion_for_awaited_track() {
        let id = TrackId(7);
        for (track, bytes_transferred, expected) in [
            (Some(id), 1, true),
            (Some(id), 0, false),
            (Some(TrackId(8)), 1, false),
            (None, 1, false),
        ] {
            let bus = EventBus::new(1).scoped_labeled(ScopeLabel {
                track,
                ..ScopeLabel::default()
            });
            let mut receiver = bus.subscribe::<TestEvent>();
            bus.publish(DownloaderEvent::RequestCompleted {
                bytes_transferred,
                request_id: RequestId::new(NonZeroU64::MIN),
                duration: Duration::ZERO,
                bandwidth_bps: 0,
            });
            let envelope = receiver.try_recv().expect("completion envelope");
            assert_eq!(
                is_track_source_progress(&envelope, id),
                expected,
                "track={track:?}, bytes={bytes_transferred}"
            );
        }
    }

    #[kithara::test(native)]
    fn source_progress_accepts_live_download_edges_for_awaited_track() {
        let id = TrackId(7);
        let request_id = RequestId::new(NonZeroU64::MIN);
        let bus = EventBus::new(1).scoped_labeled(ScopeLabel {
            track: Some(id),
            ..ScopeLabel::default()
        });
        let mut receiver = bus.subscribe::<TestEvent>();
        for event in [
            DownloaderEvent::RequestStarted {
                request_id,
                wait_in_queue: Duration::ZERO,
            },
            DownloaderEvent::FirstByte {
                request_id,
                ttfb: Duration::ZERO,
                status: 200,
                partial: false,
            },
            DownloaderEvent::BodyResumed {
                request_id,
                resume_number: 1,
                from_offset: 0,
                honoured_range: true,
            },
        ] {
            bus.publish(event);
            let envelope = receiver.try_recv().expect("source envelope");
            assert!(is_track_source_progress(&envelope, id), "{envelope:?}");
        }
    }

    /// A load spends most of its wall time after the last fetch edge. It is
    /// waiting for a downloader slot, transferring a body that reports no
    /// per-chunk event, committing assets, and opening the decoder. Those
    /// events prove the awaited track's load moved and must reset the idle
    /// watchdog.
    #[kithara::test(native)]
    fn source_progress_accepts_post_fetch_load_work_for_awaited_track() {
        let id = TrackId(7);
        for (track, expected) in [(Some(id), true), (Some(TrackId(8)), false), (None, false)] {
            let bus = EventBus::new(1).scoped_labeled(ScopeLabel {
                track,
                ..ScopeLabel::default()
            });
            let mut receiver = bus.subscribe::<TestEvent>();
            for event in [
                HlsEvent::SegmentReadStart {
                    variant: 0,
                    segment_index: 0,
                    byte_offset: 0,
                },
                HlsEvent::ReadProgress {
                    position: 0,
                    total: None,
                },
                HlsEvent::CacheComplete { total_bytes: None },
            ] {
                bus.publish(event);
                let envelope = receiver.try_recv().expect("source envelope");
                assert_eq!(
                    is_track_source_progress(&envelope, id),
                    expected,
                    "track={track:?}"
                );
            }
            bus.publish(AssetEvent::Committed {
                asset_root: String::new(),
                rel_path: String::new(),
                final_len: None,
            });
            let envelope = receiver.try_recv().expect("source envelope");
            assert_eq!(
                is_track_source_progress(&envelope, id),
                expected,
                "track={track:?}"
            );
            bus.publish(DrmEvent::KeyAcquired {
                key_host: None,
                source: KeySource::Network,
                bytes: 16,
                latency_ms: Some(1),
            });
            let envelope = receiver.try_recv().expect("source envelope");
            assert_eq!(
                is_track_source_progress(&envelope, id),
                expected,
                "track={track:?}"
            );
        }
    }

    #[kithara::test(native)]
    fn source_progress_rejects_terminal_failures_and_retries() {
        let id = TrackId(7);
        let request_id = RequestId::new(NonZeroU64::MIN);
        let bus = EventBus::new(1).scoped_labeled(ScopeLabel {
            track: Some(id),
            ..ScopeLabel::default()
        });
        let mut receiver = bus.subscribe::<TestEvent>();
        for event in [
            DownloaderEvent::RequestRetrying {
                request_id,
                attempt: 1,
                max_retries: 2,
                error: NetError::Timeout,
                backoff: Duration::ZERO,
            },
            DownloaderEvent::RequestFailed {
                request_id,
                error: NetError::Timeout,
                retryable: false,
            },
            DownloaderEvent::RequestCancelled {
                request_id,
                reason: CancelReason::PeerCancel,
                bytes_transferred: 1,
            },
            DownloaderEvent::FirstByte {
                request_id,
                ttfb: Duration::ZERO,
                status: 503,
                partial: false,
            },
            DownloaderEvent::LoadSlow {
                request_id,
                elapsed: Duration::ZERO,
            },
        ] {
            bus.publish(event);
            let envelope = receiver.try_recv().expect("source envelope");
            assert!(!is_track_source_progress(&envelope, id), "{envelope:?}");
        }
        bus.publish(DrmEvent::KeyFetchFailed {
            key_host: None,
            stage: KeyFailureStage::Network,
            detail: "key fetch failed".to_owned(),
        });
        let envelope = receiver.try_recv().expect("source envelope");
        assert!(!is_track_source_progress(&envelope, id), "{envelope:?}");
    }

    #[kithara::test(native)]
    fn source_capture_subscribes_to_drm_and_reader_topics_with_envelopes() {
        let bus = EventBus::new(4);
        let mut receiver = bus.subscribe::<CaptureSourceEvent>();
        let mut test_events = bus.subscribe::<TestEvent>();
        bus.publish(DrmEvent::KeyAcquired {
            key_host: Some("fixture.test".to_owned()),
            source: KeySource::MemCache,
            bytes: 16,
            latency_ms: None,
        });
        bus.publish(FileReaderEvent::ReaderSeek {
            from_offset: 7,
            to_offset: 11,
        });
        let drm = test_events.try_recv().expect("drm test event");
        assert!(matches!(
            drm.event,
            TestEvent::Drm(DrmEvent::KeyAcquired { .. })
        ));
        assert!(matches!(test_events.try_recv(), Err(TryRecvError::Empty)));
        let mut envelopes = Vec::new();
        drain_source_topics(&mut receiver, &mut envelopes, false).expect("complete source topics");
        assert_eq!(
            envelopes.len(),
            2,
            "neither source topic may be silently unsubscribed"
        );
        assert!(
            envelopes
                .iter()
                .any(|event| event.contains("Drm(KeyAcquired") && event.contains("seq: 0"))
        );
        assert!(
            envelopes
                .iter()
                .any(|event| event.contains("FileReader(ReaderSeek") && event.contains("seq: 1"))
        );
        assert!(
            envelopes
                .iter()
                .all(|event| event.contains(&format!("origin: {}", bus.id()))
                    && event.contains("ts_micros:"))
        );
        let captured = envelopes
            .iter()
            .filter(|event| event.contains("Drm(KeyAcquired"))
            .count();
        assert_eq!(captured, 1);
    }

    #[kithara::test(native)]
    fn source_capture_rejects_loss_on_each_additional_topic() {
        for drm in [true, false] {
            let bus = EventBus::new(1);
            let mut receiver = bus.subscribe::<CaptureSourceEvent>();
            for _ in 0..3 {
                if drm {
                    bus.publish(DrmEvent::KeyAcquired {
                        key_host: None,
                        source: KeySource::MemCache,
                        bytes: 16,
                        latency_ms: None,
                    });
                } else {
                    bus.publish(FileReaderEvent::ReadProgress {
                        position: 7,
                        total: Some(11),
                    });
                }
            }
            assert!(
                matches!(
                    drain_source_topics(&mut receiver, &mut Vec::new(), false),
                    Err(TryRecvError::Lagged(lost)) if lost > 0
                ),
                "a lost source topic must reject the witness"
            );
        }
    }
}
