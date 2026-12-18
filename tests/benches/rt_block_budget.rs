#![forbid(unsafe_code)]

use std::{
    cell::LazyCell,
    fs::OpenOptions,
    io::Write,
    iter,
    num::{NonZeroU32, NonZeroUsize},
    task::{Context, Waker},
};

use criterion::{BenchmarkId, Criterion, SamplingMode};
use firewheel::{
    StreamInfo,
    clock::InstantSamples,
    dsp::{buffer::ConstSequentialBuffer, declick::DeclickValues},
    log::{RealtimeLoggerConfig, realtime_logger},
    mask::{ConnectedMask, ConstantMask, SilenceMask},
    node::{
        AudioNode, AudioNodeProcessor, ConstructProcessorContext, EmptyConfig, NUM_SCRATCH_BUFFERS,
        NodeID, ProcBuffers, ProcExtra, ProcInfo, ProcStore, StreamStatus,
    },
};
use kithara::{
    audio::{
        AudioConfig,
        mock::{TEST_PCM_DEFAULT_VALUE, TestPcmReader},
    },
    effects::{
        Ceiling, GainDb, LimiterConfig, LimiterControls, LookaheadMs, LowestGain,
        eq::{EqConfig, EqLayout, generate_log_spaced_bands},
        node::{LimiterNode, LimiterSession},
    },
    file::{File, FileConfig, FileSrc},
    platform::{
        sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        },
        time::{Duration, Instant},
    },
    play::{CrossfadeLength::Seconds, PlayWorker, PlayWorkerConfig, TrackConfig},
    queue::TrackSource,
    signal::{AudioSpec, OutputContext, SegmentId, SessionEpoch, SessionFrame, TransportRevision},
};
use kithara_command::{
    Batch, ChannelConfig, LevelInbox, Port, ScopeId, ScopedConfig, ScopedInbox, ScopedSender,
    Sender, When, scoped_channel,
};
use kithara_integration_tests::{
    assets_ext::memory_asset_store,
    bufpool_ext::{Pools, TestPools, pools},
    mock::PcmDeck,
};
use kithara_render::{
    CrossfadeCurve, CrossfadeSettings, LaneProtocol, LaneStart, LaneTask,
    bridge::{
        CrossfaderGain, CurveShape, DeckEnds, DeckEqChange, DeckMixSettingsChange, DeckParameter,
        DeckPart, DeckProgram, DeckProtocol, Fade, ParameterKnot, SessionInbox, Slot, SlotState,
    },
    rt::{
        DeckMixer, DeckMixerConfig, MixerInputs, StreamShape, install_render_context,
        publish_render_context,
    },
};
use kithara_test_fixtures::integration_fixtures::benchmark_half;
use kithara_test_utils::wait_until_blocking;

mod consts {
    pub(super) const BLOCK_FRAMES: u32 = 128;
    /// Longer than each warm-up and measured window, at most 22 000 blocks
    /// of 128 frames at 48 kHz (about 58.7 s), so every measured block of
    /// the crossfade lane mixes through the fade law.
    pub(super) const CROSSFADE_SECONDS: f32 = 120.0;
    pub(super) const CROSSFADE_DEPTH: f32 = 0.7;
    pub(super) const CROSSFADE_POSITION: f32 = 0.3;
    /// The highest rate a Host accepts. Its master limiter reserves the
    /// lookahead line for this rate, so the bench limiter does as well.
    pub(super) const HOST_RATE_BOUND: u32 = 768_000;
    /// Each lane and track count is measured at these lookaheads in turn: none,
    /// which builds no delay line, and 5 ms, 240 frames at 48 kHz.
    pub(super) const LOOKAHEAD_MS: [f32; 2] = [0.0, 5.0];
    pub(super) const MEASURED_BLOCKS: usize = 20_000;
    pub(super) const SAMPLE_RATE: u32 = 48_000;
    pub(super) const TRACK_COUNTS: [usize; 3] = [1, 2, 4];
    pub(super) const TRACK_SECONDS: f64 = 600.0;
    pub(super) const WARMUP_BLOCKS: usize = 2_000;
    /// EQ bands of the automation lanes, the deck program capacity.
    pub(super) const EQ_BANDS: usize = 16;
    pub(super) const EQ_GAINS_DB: [f32; 3] = [-12.0, 3.0, -6.0];
    /// Blocks rendered between preparing the automated stages and their programs.
    pub(super) const SETTLE_BLOCKS: usize = 4;
}

/// What the tracks of a lane mix through on every measured block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lane {
    /// A declick that settles before the warm-up ends: a unity mix.
    Settled,
    /// A settled output gain of 0.5.
    Gain,
    /// One equal-power crossfade that spans every warm-up and measured block.
    Crossfade,
    /// An EQ layout, with `filter` deck filter knob programs and `eq` band
    /// gain programs moving on every warm-up and measured frame.
    Automation {
        filter: usize,
        eq: usize,
        bands: usize,
    },
    Eq {
        bands: usize,
        swap_layout: bool,
    },
}

impl Lane {
    fn fade(self) -> Fade {
        match self {
            Self::Settled | Self::Gain | Self::Automation { .. } | Self::Eq { .. } => Fade::Declick,
            Self::Crossfade => Fade::Crossfade(kithara_render::mock::envelope(
                CrossfadeSettings::new(
                    Seconds(consts::CROSSFADE_SECONDS),
                    CrossfadeCurve::EqualPower,
                    consts::CROSSFADE_DEPTH,
                    consts::CROSSFADE_POSITION,
                )
                .expect("bench crossfade settings"),
            )),
        }
    }

    fn label(self) -> String {
        match self {
            Self::Settled => "settled".to_owned(),
            Self::Gain => "settled_gain".to_owned(),
            Self::Crossfade => "active_crossfade".to_owned(),
            Self::Automation {
                filter,
                eq,
                bands: consts::EQ_BANDS,
            } => {
                format!("filter_{filter}_eq_{eq}")
            }
            Self::Automation { filter, eq, bands } => {
                format!("{bands}bands_filter_{filter}_eq_{eq}")
            }
            Self::Eq {
                bands,
                swap_layout: false,
            } => format!("nonflat_eq_{bands}bands"),
            Self::Eq {
                bands,
                swap_layout: true,
            } => format!("eq_layout_updates_{bands}_10bands"),
        }
    }
}

fn non_zero(value: u32, label: &str) -> NonZeroU32 {
    NonZeroU32::new(value).unwrap_or_else(|| panic!("bench {label} must be non-zero"))
}

fn block_frames(frames: u32) -> usize {
    usize::try_from(frames).unwrap_or_else(|_| panic!("bench block frames exceed usize"))
}

fn spec() -> AudioSpec {
    AudioSpec::stereo(non_zero(consts::SAMPLE_RATE, "sample rate"))
}

struct BenchInbox(ScopedInbox<DeckProtocol, DeckProtocol>);

impl SessionInbox for BenchInbox {
    fn scope(&mut self, id: ScopeId) -> Option<LevelInbox<'_, DeckProtocol>> {
        self.0.scope(id)
    }
}

/// A session limiter as a Host runs one with no change scheduled: the controls
/// in force from each block's first frame, and each report into the cell a read
/// takes it from.
#[derive(Clone, Debug)]
struct SteadyLimiter {
    ceiling: Ceiling,
    reduction: Arc<AtomicU32>,
}

impl LimiterSession for SteadyLimiter {
    fn controls(
        &self,
        _store: &ProcStore,
        _frames: usize,
    ) -> impl Iterator<Item = LimiterControls> + Clone {
        iter::once(LimiterControls {
            from: 0,
            ceiling: self.ceiling,
            enabled: true,
        })
    }

    fn report(&mut self, gain: LowestGain) {
        match gain {
            LowestGain::Continued(gain) => {
                self.reduction.fetch_min(gain.to_bits(), Ordering::Relaxed);
            }
            LowestGain::Restarted(gain) => self.reduction.store(gain.to_bits(), Ordering::Relaxed),
        }
    }
}

struct BenchMixer {
    processor: DeckMixer<BenchInbox>,
    limiter: Box<dyn AudioNodeProcessor>,
    pools: Pools,
    limited: [Vec<f32>; 2],
    extra: ProcExtra,
    control: ScopedSender<DeckProtocol, DeckProtocol>,
    deck: DeckEnds,
    lanes: Vec<Box<dyn LaneTask + Send>>,
    _lane_senders: Vec<Sender<LaneProtocol>>,
    frame: i64,
}

#[kithara_test_utils::kithara::hang_watchdog]
async fn processor(
    sources: &[PcmDeck],
    lane: Lane,
    limiter: LimiterConfig,
    frames: u32,
) -> BenchMixer {
    let config = match lane {
        Lane::Automation { bands, .. } => DeckMixerConfig::builder().eq_bands(bands).build(),
        Lane::Eq { .. } => DeckMixerConfig::builder()
            .eq_bands(consts::EQ_BANDS)
            .build(),
        _ => DeckMixerConfig::default(),
    };
    let (mut control, inbox) = scoped_channel(
        ScopedConfig::builder()
            .scope(
                ChannelConfig::builder()
                    .targets(config.slots().get())
                    .build(),
            )
            .build(),
    );
    let scope = control
        .open(config.slots().get())
        .expect("bench deck scope");
    let (deck, inputs) = MixerInputs::new(scope, config, Vec::new());
    let pools = pools();
    let shape = StreamShape {
        sample_rate: non_zero(consts::SAMPLE_RATE, "sample rate"),
        max_block_frames: non_zero(frames, "block frames"),
    };
    let processor = DeckMixer::new(inputs, shape, &pools).expect("bench mixer pools");
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools.clone()).build());
    let mut lanes = Vec::new();
    let mut senders = Vec::new();
    let mut commands = Vec::new();
    if lane == Lane::Gain {
        commands.push(DeckPart::Mix(DeckMixSettingsChange::Crossfader(
            CrossfaderGain::checked(0.5).expect("half is a crossfader gain"),
        )));
    }
    for (index, source) in sources.iter().enumerate() {
        hang_tick!();
        let TrackSource::Uri(path) = source.source() else {
            panic!("PCM deck must be a URI")
        };
        let audio = AudioConfig::<File<TestPools>>::for_stream(
            FileConfig::for_src(FileSrc::Local(path.into()))
                .store(memory_asset_store())
                .build(),
        )
        .hint("wav".to_owned())
        .build();
        let config = (
            audio,
            TrackConfig::builder()
                .preload_chunks(NonZeroUsize::new(16).expect("preload chunks"))
                .audio_buffer_chunks(NonZeroUsize::new(32).expect("ring chunks"))
                .build(),
        );
        let (sender, inbox) = worker.lane_channel();
        let start = LaneStart::default();
        let (pcm, task, _) = {
            let _real_io = kithara::platform::flash::real_io();
            kithara::platform::time::timeout(
                __hang_detector.remaining(),
                worker.load(config.0, config.1, Duration::ZERO, start, inbox),
            )
            .await
            .unwrap_or_else(|_| {
                hang_tick!();
                panic!("bench PCM lane load exceeded its watchdog budget")
            })
            .expect("bench PCM lane")
        };
        hang_reset!();
        let slot = Slot::new(u16::try_from(index).expect("bench slot"));
        commands.push(DeckPart::Attach {
            item_id: kithara_events::TrackId::allocate(),
            slot,
            pcm: Box::new(pcm.receiver),
            segment: SegmentId::FIRST,
        });
        commands.push(DeckPart::Start {
            slot,
            fade: lane.fade(),
        });
        lanes.push(Box::new(task) as Box<dyn LaneTask + Send>);
        senders.push(sender);
    }
    control
        .scope(scope)
        .expect("bench scope")
        .send(
            When::Next,
            Batch {
                commands,
                basis: Vec::new(),
            },
        )
        .expect("bench deck channel capacity");
    control.publish().expect("publish bench commands");
    let mut store = ProcStore::with_capacity(2);
    assert!(
        store.insert(BenchInbox(inbox)).is_ok(),
        "install bench inbox"
    );
    install_render_context(&mut store, 65).expect("install bench render context");
    let (logger, _logger_rx) = realtime_logger(RealtimeLoggerConfig::default());
    let stream = StreamInfo {
        sample_rate: shape.sample_rate,
        sample_rate_recip: f64::from(shape.sample_rate.get()).recip(),
        prev_sample_rate: shape.sample_rate,
        max_block_frames: shape.max_block_frames,
        ..StreamInfo::default()
    };
    let mut state = None;
    let limiter = LimiterNode::new(
        limiter,
        true,
        non_zero(consts::HOST_RATE_BOUND, "Host rate bound"),
        pools.clone(),
        SteadyLimiter {
            ceiling: limiter.ceiling(),
            reduction: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
        },
    )
    .construct_processor(
        &EmptyConfig,
        ConstructProcessorContext::new(NodeID::DANGLING, &stream, &mut state),
    )
    .expect("bench master limiter");
    BenchMixer {
        processor,
        limiter: Box::new(limiter),
        pools,
        limited: std::array::from_fn(|_| vec![0.0; block_frames(frames)]),
        extra: ProcExtra {
            logger,
            store,
            scratch_buffers: ConstSequentialBuffer::<f32, NUM_SCRATCH_BUFFERS>::new(block_frames(
                frames,
            )),
            declick_values: DeclickValues::new(non_zero(16, "declick frames")),
        },
        control,
        deck,
        lanes,
        _lane_senders: senders,
        frame: 0,
    }
}

fn prepare_sources(mixer: &mut BenchMixer, frames: usize) {
    if mixer.frame == 0 {
        for lane in &mut mixer.lanes {
            lane.warm_up();
        }
    }
    let required = f64::from(u32::try_from(frames).expect("bench frames fit u32"))
        / f64::from(consts::SAMPLE_RATE);
    let _real_io = kithara::platform::flash::real_io();
    wait_until_blocking(Duration::from_secs(5), "bench source not ready", || {
        let mut context = Context::from_waker(Waker::noop());
        for lane in &mut mixer.lanes {
            let _ = lane.poll_commands(&mut context);
            lane.recycle();
            let _ = lane.tick();
        }
        if mixer.frame == 0 {
            mixer.lanes.iter_mut().all(|lane| {
                lane.preload_status()
                    .unwrap_or_else(|error| panic!("source not ready: {error:?}"))
            })
        } else {
            (0..mixer.lanes.len()).all(|index| {
                let slot = Slot::new(u16::try_from(index).expect("bench slot"));
                mixer.processor.track(slot).is_some_and(|track| {
                    track.state() == SlotState::Playing
                        && track.decoded_frontier() - track.position() >= required
                })
            })
        }
    })
    .unwrap_or_else(|error| {
        let sources: Vec<_> = (0..mixer.lanes.len())
            .map(|index| {
                let slot = Slot::new(u16::try_from(index).expect("bench slot"));
                mixer
                    .processor
                    .track(slot)
                    .map(|track| (track.position(), track.decoded_frontier()))
            })
            .collect();
        panic!("source not ready for {frames} frames: {error}; (position, frontier)={sources:?}");
    });
}

fn render_block(mixer: &mut BenchMixer, out_l: &mut [f32], out_r: &mut [f32]) -> Duration {
    prepare_sources(mixer, out_l.len());
    mixer
        .extra
        .store
        .try_get_mut::<BenchInbox>()
        .expect("bench inbox")
        .0
        .drain();
    let frames = out_l.len();
    let end = mixer.frame + i64::try_from(frames).expect("bench frames fit i64");
    publish_render_context(
        &mut mixer.extra.store,
        OutputContext::new(
            SessionFrame::new(mixer.frame)..SessionFrame::new(end),
            non_zero(consts::SAMPLE_RATE, "sample rate"),
            SessionEpoch::new(0),
            Some(TransportRevision::first()),
        )
        .expect("bench output range"),
        &[],
    )
    .expect("bench context slot");
    let info = ProcInfo {
        sample_rate: non_zero(consts::SAMPLE_RATE, "sample rate"),
        frames,
        in_silence_mask: SilenceMask::default(),
        out_silence_mask: SilenceMask::default(),
        in_constant_mask: ConstantMask::default(),
        out_constant_mask: ConstantMask::default(),
        in_connected_mask: ConnectedMask::default(),
        out_connected_mask: ConnectedMask::default(),
        total_cpu_seconds_recip: 1.0,
        process_to_playback_delay: None,
        did_just_unbypass: false,
        last_marker_instant: InstantSamples(mixer.frame),
        sample_rate_recip: f64::from(consts::SAMPLE_RATE).recip(),
        clock_samples: InstantSamples(mixer.frame),
        duration_since_stream_start: Duration::ZERO,
        stream_status: StreamStatus::empty(),
        dropped_frames: 0,
    };
    let inputs: [&[f32]; 0] = [];
    let mut outputs = [&mut *out_l, &mut *out_r];
    let buffers = ProcBuffers {
        inputs: &inputs,
        outputs: &mut outputs,
    };
    let start = Instant::now();
    let outcome = mixer.processor.process(&info, buffers, &mut mixer.extra);
    let inputs = [&*out_l, &*out_r];
    let mut outputs = mixer.limited.each_mut().map(Vec::as_mut_slice);
    let limited = mixer.limiter.process(
        &info,
        ProcBuffers {
            inputs: &inputs,
            outputs: &mut outputs,
        },
        &mut mixer.extra,
    );
    let elapsed = start.elapsed();
    std::hint::black_box((outcome, limited));
    out_l.copy_from_slice(&mixer.limited[0]);
    out_r.copy_from_slice(&mixer.limited[1]);
    mixer.frame = end;
    while mixer.control.receipt().is_some() {}
    elapsed
}

fn send_parts(mixer: &mut BenchMixer, at: When<SessionFrame>, commands: Vec<DeckPart>) {
    let scope = mixer.deck.scope;
    mixer
        .control
        .scope(scope)
        .expect("bench scope")
        .send(
            at,
            Batch {
                commands,
                basis: Vec::new(),
            },
        )
        .expect("bench deck channel capacity");
    mixer.control.publish().expect("publish bench commands");
}

fn linear(start: i64, end: i64, from: f64, to: f64) -> Vec<ParameterKnot> {
    vec![
        ParameterKnot::new(SessionFrame::new(start), from, CurveShape::LINEAR)
            .expect("bench first knot"),
        ParameterKnot::new(SessionFrame::new(end), to, CurveShape::HOLD).expect("bench last knot"),
    ]
}

/// Installs an EQ layout, then programs that keep moving through every
/// warm-up and measured frame. The knob program stays in the low-pass half,
/// so the deck filter runs on every frame.
fn automate(
    mixer: &mut BenchMixer,
    filter: usize,
    eq: usize,
    bands: usize,
    out_l: &mut [f32],
    out_r: &mut [f32],
) {
    for _ in 0..consts::SETTLE_BLOCKS {
        render_block(mixer, out_l, out_r);
    }
    let rate = non_zero(consts::SAMPLE_RATE, "sample rate");
    let layout = EqLayout::new(
        &EqConfig::builder(pools()).build(),
        &generate_log_spaced_bands(bands),
        rate,
    )
    .expect("bench EQ layout");
    send_parts(
        mixer,
        When::Next,
        vec![DeckPart::Eq(DeckEqChange::Layout(Box::new(layout)))],
    );
    for _ in 0..consts::SETTLE_BLOCKS {
        render_block(mixer, out_l, out_r);
    }
    let block = i64::try_from(out_l.len()).expect("bench block frames");
    let start = mixer.frame + 2 * block;
    let blocks = consts::WARMUP_BLOCKS + consts::MEASURED_BLOCKS + consts::SETTLE_BLOCKS;
    let end = start + block * i64::try_from(blocks).expect("bench blocks fit i64");
    let snapshot = mixer.deck.snapshot.read();
    let epoch = snapshot.epoch.expect("observed output stream");
    let layout = snapshot.eq.layout().expect("installed EQ layout");
    let mut parts: Vec<DeckPart> = (0..filter)
        .map(|_| DeckPart::Program {
            epoch,
            authority: snapshot.filter.authority(),
            program: DeckProgram::new(DeckParameter::Filter, linear(start, end, -1.0, -0.1))
                .expect("bench filter program"),
        })
        .collect();
    for band in 0..eq {
        parts.push(DeckPart::Program {
            epoch,
            authority: snapshot.eq.authority(band),
            program: DeckProgram::new(
                DeckParameter::EqBand { band, layout },
                linear(start, end, -24.0, 6.0),
            )
            .expect("bench EQ program"),
        });
    }
    // A program's batch is due on its first knot.
    send_parts(mixer, When::At(SessionFrame::new(start)), parts);
    for _ in 0..consts::SETTLE_BLOCKS {
        render_block(mixer, out_l, out_r);
    }
    let snapshot = mixer.deck.snapshot.read();
    let running = usize::from(snapshot.filter.program().is_some())
        + (0..bands)
            .filter(|band| snapshot.eq.program(*band).is_some())
            .count();
    assert_eq!(running, filter + eq, "every bench program must be admitted");
}

fn peak_of(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0_f32, |acc, s| acc.max(s.abs()))
}

fn install_nonflat_eq(mixer: &mut BenchMixer, bands: usize) {
    let mut layout = generate_log_spaced_bands(bands);
    for (index, band) in layout.iter_mut().enumerate() {
        band.set_gain_db(
            GainDb::checked(consts::EQ_GAINS_DB[index % consts::EQ_GAINS_DB.len()])
                .expect("bench band gain"),
        );
    }
    let layout = EqLayout::new(
        &EqConfig::builder(mixer.pools.clone()).build(),
        &layout,
        non_zero(consts::SAMPLE_RATE, "sample rate"),
    )
    .expect("non-flat bench layout");
    send_parts(
        mixer,
        When::Next,
        vec![DeckPart::Eq(DeckEqChange::Layout(Box::new(layout)))],
    );
}

fn prepare_eq_window(
    mixer: &mut BenchMixer,
    lane: Lane,
    label: &str,
    out_l: &mut [f32],
    out_r: &mut [f32],
) {
    let Lane::Eq { bands, swap_layout } = lane else {
        return;
    };
    let gains_db: Vec<f32> = {
        let snapshot = mixer.deck.snapshot.read();
        assert_eq!(snapshot.eq.bands(), bands);
        (0..bands)
            .map(|band| {
                let gain = snapshot.eq.gain(band);
                assert_eq!(
                    gain,
                    GainDb::checked(consts::EQ_GAINS_DB[band % consts::EQ_GAINS_DB.len()])
                );
                assert!(snapshot.eq.program(band).is_none());
                f32::from(gain.expect("observed bench band gain"))
            })
            .collect()
    };
    let gain_db = GainDb::checked(consts::EQ_GAINS_DB[0]).expect("low-band bench gain");
    let expected = TEST_PCM_DEFAULT_VALUE * 10.0_f32.powf(f32::from(gain_db) / 20.0);
    for _ in 0..2 {
        render_block(mixer, out_l, out_r);
        assert!(
            out_l
                .iter()
                .chain(out_r.iter())
                .all(|sample| (*sample / expected - 1.0).abs() < 0.05),
            "the settled DC signal must carry the low band's nonzero cut"
        );
    }
    let metrics = mixer.deck.snapshot.read().metrics;
    observe_eq_baseline(label, &gains_db, expected, out_l, out_r, metrics);
    if swap_layout {
        install_nonflat_eq(mixer, 10);
    }
}

/// Appends what the public deck API reported for an EQ lane's settled window:
/// the active gains of every band and the settled block the measured window
/// starts from, with the counters that would invalidate its timing. Only a run
/// that reads its baseline reads this; the lane itself never reads it back.
fn observe_eq_baseline(
    label: &str,
    gains_db: &[f32],
    expected: f32,
    out_l: &[f32],
    out_r: &[f32],
    metrics: kithara_render::bridge::RtMetricsSnapshot,
) {
    let Some(path) = std::env::var_os("KITHARA_BENCH_OBSERVATIONS") else {
        return;
    };
    let mut min = f32::MAX;
    let mut max = f32::MIN;
    let mut error = 0.0_f32;
    for sample in out_l.iter().chain(out_r.iter()) {
        min = min.min(*sample);
        max = max.max(*sample);
        error = error.max((*sample / expected - 1.0).abs());
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open benchmark observations");
    serde_json::to_writer(
        &mut file,
        &serde_json::json!({
            "identity": format!("rt_block_budget/block/{label}"),
            "observation": {
                "eq": {
                    "bands": gains_db.len(),
                    "gains_db": gains_db,
                },
                "settled": {
                    "expected": expected,
                    "min": min,
                    "max": max,
                    "max_relative_error": error,
                },
                "metrics": {
                    "underruns": metrics.underruns(),
                    "decode_errors": metrics.decode_errors(),
                    "event_overflows": metrics.event_overflows(),
                    "evicted_playing": metrics.evicted_playing(),
                },
            }
        }),
    )
    .expect("write EQ baseline observation");
    file.write_all(b"\n")
        .expect("terminate EQ baseline observation");
}

/// Whether every live slot's envelope sits strictly between silence and
/// unity, so its last mixed frame went through the fade law.
fn every_slot_fading(mixer: &mut BenchMixer) -> bool {
    mixer
        .deck
        .snapshot
        .read()
        .slots
        .iter()
        .filter(|slot| slot.state != SlotState::Empty)
        .all(|slot| slot.gain > 0.0 && slot.gain < 1.0)
}

fn measure(
    sources: &[PcmDeck],
    lane: Lane,
    limiter: LimiterConfig,
    frames: u32,
    blocks: usize,
    label: &str,
) -> Duration {
    assert!((1..=consts::MEASURED_BLOCKS).contains(&blocks));
    let runtime = tokio::runtime::Runtime::new().expect("bench runtime");
    let mut processor = runtime.block_on(processor(sources, lane, limiter, frames));
    let _runtime = runtime.enter();

    let frames = block_frames(frames);
    let mut out_l = vec![0.0_f32; frames];
    let mut out_r = vec![0.0_f32; frames];
    if let Lane::Automation { filter, eq, bands } = lane {
        automate(&mut processor, filter, eq, bands, &mut out_l, &mut out_r);
    }
    if let Lane::Eq { bands, .. } = lane {
        install_nonflat_eq(&mut processor, bands);
    }

    for _ in 0..consts::WARMUP_BLOCKS {
        render_block(&mut processor, &mut out_l, &mut out_r);
    }
    prepare_eq_window(&mut processor, lane, label, &mut out_l, &mut out_r);

    let fading_before = every_slot_fading(&mut processor);
    let before = processor.deck.snapshot.read().metrics;
    let mut elapsed = Duration::ZERO;
    let mut peak = 0.0_f32;
    for block in 0..blocks {
        if block > 0
            && matches!(
                lane,
                Lane::Eq {
                    swap_layout: true,
                    ..
                }
            )
        {
            install_nonflat_eq(&mut processor, if block % 2 == 0 { 10 } else { 3 });
        }
        elapsed += render_block(&mut processor, &mut out_l, &mut out_r);
        peak = peak.max(peak_of(&out_l));
        std::hint::black_box(&out_l);
    }
    let after = processor.deck.snapshot.read().metrics;
    if lane == Lane::Crossfade {
        assert!(
            fading_before && every_slot_fading(&mut processor),
            "the crossfade must span every measured block"
        );
    }

    let live = processor
        .deck
        .snapshot
        .read()
        .slots
        .iter()
        .filter(|slot| slot.state != SlotState::Empty)
        .count();
    let tracks = sources.len();
    assert_eq!(
        live, tracks,
        "bench measured {live} track(s), not the {tracks} it loaded"
    );
    assert_eq!(
        after.underruns(),
        before.underruns(),
        "an underrun renders zero-fill, so the timing would be of silence"
    );
    assert_eq!(
        after.decode_errors(),
        before.decode_errors(),
        "a decode error skips the mix, so the timing would not be of a mix"
    );
    assert!(peak > 0.0, "measured blocks must carry audio, not silence");
    assert!(
        peak <= f32::from(LimiterConfig::default().ceiling()),
        "master limiter must bound the audible mix"
    );

    std::hint::black_box(peak);
    elapsed
}

fn bench_blocks(c: &mut Criterion) {
    let mut group = c.benchmark_group("rt_block_budget");
    group.sampling_mode(SamplingMode::Flat);
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(4));
    let automation = [(0, 0), (1, 0), (0, 16), (1, 15)]
        .map(|(filter, eq)| Lane::Automation {
            filter,
            eq,
            bands: consts::EQ_BANDS,
        })
        .into_iter()
        .flat_map(|lane| consts::LOOKAHEAD_MS.map(|ms| ((lane, 1), ms)));
    let three_band = [128, 512].into_iter().flat_map(|frames| {
        consts::LOOKAHEAD_MS.map(|ms| {
            (
                (
                    (
                        Lane::Automation {
                            filter: 0,
                            eq: 3,
                            bands: 3,
                        },
                        1,
                    ),
                    ms,
                ),
                frames,
            )
        })
    });
    let eq_cases = [
        Lane::Eq {
            bands: 3,
            swap_layout: false,
        },
        Lane::Eq {
            bands: 10,
            swap_layout: false,
        },
        Lane::Eq {
            bands: 3,
            swap_layout: true,
        },
    ]
    .into_iter()
    .flat_map(|lane| {
        [128, 512].into_iter().flat_map(move |frames| {
            consts::LOOKAHEAD_MS.map(|lookahead| (((lane, 1), lookahead), frames))
        })
    });
    for (case_index, (((lane, count), lookahead), frames)) in
        [Lane::Settled, Lane::Gain, Lane::Crossfade]
            .into_iter()
            .flat_map(|lane| consts::TRACK_COUNTS.map(|count| (lane, count)))
            .flat_map(|row| consts::LOOKAHEAD_MS.map(|ms| (row, ms)))
            .chain(automation)
            .map(|row| (row, consts::BLOCK_FRAMES))
            .chain(three_band)
            .chain(eq_cases)
            .enumerate()
    {
        let limiter = LimiterConfig::builder()
            .lookahead_ms(LookaheadMs::try_from(lookahead).expect("bench lookahead in range"))
            .build();
        let latency = limiter.latency_frames(non_zero(consts::SAMPLE_RATE, "sample rate"));
        let sources = LazyCell::new(|| {
            (0..count)
                .map(|_| {
                    PcmDeck::new(Box::new(TestPcmReader::with_pcm(
                        spec(),
                        consts::TRACK_SECONDS,
                        benchmark_half(),
                    )))
                })
                .collect::<Vec<_>>()
        });
        let _ = latency;
        let label = native_id(case_index);
        let identity = label.clone();
        group.bench_function(BenchmarkId::new("block", label), |b| {
            b.iter_custom(|mut blocks| {
                let mut elapsed = Duration::ZERO;
                let limit = u64::try_from(consts::MEASURED_BLOCKS).expect("window blocks fit u64");
                // Reset before the crossfade or automation can finish.
                while blocks > 0 {
                    let batch = blocks.min(limit);
                    elapsed += measure(
                        &sources,
                        lane,
                        limiter,
                        frames,
                        usize::try_from(batch).expect("bounded window fits usize"),
                        &identity,
                    );
                    blocks -= batch;
                }
                elapsed
            });
        });
    }
    group.finish();
}

struct NativePrepared {
    runtime: tokio::runtime::Runtime,
    processor: BenchMixer,
    out_l: Vec<f32>,
    out_r: Vec<f32>,
    lane: Lane,
    tracks: usize,
    fading_before: bool,
    before: kithara_render::bridge::RtMetricsSnapshot,
}

fn native_case(index: usize) -> (Lane, usize, f32, u32) {
    if index < 18 {
        let lane = [Lane::Settled, Lane::Gain, Lane::Crossfade][index / 6];
        let count = consts::TRACK_COUNTS[(index % 6) / 2];
        let lookahead = consts::LOOKAHEAD_MS[index % 2];
        return (lane, count, lookahead, consts::BLOCK_FRAMES);
    }
    if index < 26 {
        let (filter, eq) = [(0, 0), (1, 0), (0, 16), (1, 15)][(index - 18) / 2];
        let lane = Lane::Automation {
            filter,
            eq,
            bands: consts::EQ_BANDS,
        };
        return (
            lane,
            1,
            consts::LOOKAHEAD_MS[index % 2],
            consts::BLOCK_FRAMES,
        );
    }
    if index >= 30 {
        let (bands, swap_layout, frames) = if index < 38 {
            (
                [3, 10][(index - 30) / 4],
                false,
                [128, 512][((index - 30) % 4) / 2],
            )
        } else {
            (3, true, [128, 512][(index - 38) / 2])
        };
        return (
            Lane::Eq { bands, swap_layout },
            1,
            consts::LOOKAHEAD_MS[index % 2],
            frames,
        );
    }
    let lane = Lane::Automation {
        filter: 0,
        eq: 3,
        bands: 3,
    };
    let frames = [consts::BLOCK_FRAMES, 512][(index - 26) / 2];
    (lane, 1, consts::LOOKAHEAD_MS[index % 2], frames)
}

fn native_id(index: usize) -> String {
    let (lane, count, lookahead, frames) = native_case(index);
    format!(
        "case_{}_{}tracks_l{}_{}frames",
        lane.label(),
        count,
        lookahead,
        frames
    )
}

fn native_prepare(index: usize) -> NativePrepared {
    let (lane, count, lookahead, frames) = native_case(index);
    let limiter = LimiterConfig::builder()
        .lookahead_ms(LookaheadMs::try_from(lookahead).expect("bench lookahead in range"))
        .build();
    let sources: Vec<_> = (0..count)
        .map(|_| {
            PcmDeck::new(Box::new(TestPcmReader::with_pcm(
                spec(),
                consts::TRACK_SECONDS,
                benchmark_half(),
            )))
        })
        .collect();
    let runtime = tokio::runtime::Runtime::new().expect("bench runtime");
    let mut processor = runtime.block_on(processor(&sources, lane, limiter, frames));
    let frames = block_frames(frames);
    let mut out_l = vec![0.0_f32; frames];
    let mut out_r = vec![0.0_f32; frames];
    {
        let _runtime = runtime.enter();
        if let Lane::Automation { filter, eq, bands } = lane {
            automate(&mut processor, filter, eq, bands, &mut out_l, &mut out_r);
        }
        if let Lane::Eq { bands, .. } = lane {
            install_nonflat_eq(&mut processor, bands);
        }
        for _ in 0..consts::WARMUP_BLOCKS {
            render_block(&mut processor, &mut out_l, &mut out_r);
        }
        prepare_eq_window(
            &mut processor,
            lane,
            &native_id(index),
            &mut out_l,
            &mut out_r,
        );
    }
    let fading_before = every_slot_fading(&mut processor);
    let before = processor.deck.snapshot.read().metrics;
    NativePrepared {
        runtime,
        processor,
        out_l,
        out_r,
        lane,
        tracks: count,
        fading_before,
        before,
    }
}

fn native_action(mut prepared: NativePrepared) -> NativePrepared {
    let _runtime = prepared.runtime.enter();
    render_block(
        &mut prepared.processor,
        &mut prepared.out_l,
        &mut prepared.out_r,
    );
    let peak = peak_of(&prepared.out_l);
    std::hint::black_box(&prepared.out_l);
    let after = prepared.processor.deck.snapshot.read().metrics;
    if prepared.lane == Lane::Crossfade {
        assert!(prepared.fading_before && every_slot_fading(&mut prepared.processor));
    }
    let live = prepared
        .processor
        .deck
        .snapshot
        .read()
        .slots
        .iter()
        .filter(|slot| slot.state != SlotState::Empty)
        .count();
    assert_eq!(live, prepared.tracks);
    assert_eq!(after.underruns(), prepared.before.underruns());
    assert_eq!(after.decode_errors(), prepared.before.decode_errors());
    assert!(peak > 0.0);
    assert!(peak <= f32::from(LimiterConfig::default().ceiling()));
    std::hint::black_box(peak);
    prepared
}

#[metabench::benchmark(RT_BLOCK_BUDGET, "rt_block_budget", "block", gungraun_setup = native_prepare)]
#[bench::case_settled_1tracks_l0_128frames(0_usize)]
#[bench::case_settled_1tracks_l5_128frames(1_usize)]
#[bench::case_settled_2tracks_l0_128frames(2_usize)]
#[bench::case_settled_2tracks_l5_128frames(3_usize)]
#[bench::case_settled_4tracks_l0_128frames(4_usize)]
#[bench::case_settled_4tracks_l5_128frames(5_usize)]
#[bench::case_settled_gain_1tracks_l0_128frames(6_usize)]
#[bench::case_settled_gain_1tracks_l5_128frames(7_usize)]
#[bench::case_settled_gain_2tracks_l0_128frames(8_usize)]
#[bench::case_settled_gain_2tracks_l5_128frames(9_usize)]
#[bench::case_settled_gain_4tracks_l0_128frames(10_usize)]
#[bench::case_settled_gain_4tracks_l5_128frames(11_usize)]
#[bench::case_active_crossfade_1tracks_l0_128frames(12_usize)]
#[bench::case_active_crossfade_1tracks_l5_128frames(13_usize)]
#[bench::case_active_crossfade_2tracks_l0_128frames(14_usize)]
#[bench::case_active_crossfade_2tracks_l5_128frames(15_usize)]
#[bench::case_active_crossfade_4tracks_l0_128frames(16_usize)]
#[bench::case_active_crossfade_4tracks_l5_128frames(17_usize)]
#[bench::case_filter_0_eq_0_1tracks_l0_128frames(18_usize)]
#[bench::case_filter_0_eq_0_1tracks_l5_128frames(19_usize)]
#[bench::case_filter_1_eq_0_1tracks_l0_128frames(20_usize)]
#[bench::case_filter_1_eq_0_1tracks_l5_128frames(21_usize)]
#[bench::case_filter_0_eq_16_1tracks_l0_128frames(22_usize)]
#[bench::case_filter_0_eq_16_1tracks_l5_128frames(23_usize)]
#[bench::case_filter_1_eq_15_1tracks_l0_128frames(24_usize)]
#[bench::case_filter_1_eq_15_1tracks_l5_128frames(25_usize)]
#[bench::case_3bands_filter_0_eq_3_1tracks_l0_128frames(26_usize)]
#[bench::case_3bands_filter_0_eq_3_1tracks_l5_128frames(27_usize)]
#[bench::case_3bands_filter_0_eq_3_1tracks_l0_512frames(28_usize)]
#[bench::case_3bands_filter_0_eq_3_1tracks_l5_512frames(29_usize)]
#[bench::case_nonflat_eq_3bands_1tracks_l0_128frames(30_usize)]
#[bench::case_nonflat_eq_3bands_1tracks_l5_128frames(31_usize)]
#[bench::case_nonflat_eq_3bands_1tracks_l0_512frames(32_usize)]
#[bench::case_nonflat_eq_3bands_1tracks_l5_512frames(33_usize)]
#[bench::case_nonflat_eq_10bands_1tracks_l0_128frames(34_usize)]
#[bench::case_nonflat_eq_10bands_1tracks_l5_128frames(35_usize)]
#[bench::case_nonflat_eq_10bands_1tracks_l0_512frames(36_usize)]
#[bench::case_nonflat_eq_10bands_1tracks_l5_512frames(37_usize)]
#[bench::case_eq_layout_updates_3_10bands_1tracks_l0_128frames(38_usize)]
#[bench::case_eq_layout_updates_3_10bands_1tracks_l5_128frames(39_usize)]
#[bench::case_eq_layout_updates_3_10bands_1tracks_l0_512frames(40_usize)]
#[bench::case_eq_layout_updates_3_10bands_1tracks_l5_512frames(41_usize)]
fn native_rt_block(prepared: NativePrepared) -> NativePrepared {
    native_action(prepared)
}

metabench::main!(
    criterion = bench_blocks,
    benchmarks = [RT_BLOCK_BUDGET],
    allocator = std::alloc::System,
);
