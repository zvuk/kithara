#![cfg(not(target_arch = "wasm32"))]

use std::{convert::Infallible, num::NonZeroU32};

use firewheel::{
    channel_config::{ChannelConfig, ChannelCount},
    node::{
        AudioNode, AudioNodeInfo, AudioNodeProcessor, ConstructProcessorContext, EmptyConfig,
        NodeError, ProcBuffers, ProcExtra, ProcInfo, ProcessStatus,
    },
};
use kithara_assets::{AssetStore, StorageBackend};
use kithara_command::When;
use kithara_events::EventBus;
#[cfg(feature = "no-block")]
use kithara_platform::no_block::force_panic_mode;
use kithara_platform::sync::Arc;
use kithara_play::{
    DeckMixSettings, DeckPass, DeckSnapshot, HostedDeck, Outbox, PlayWorker, PlayWorkerConfig,
    Player, ResourcePrep, mock::DeckRig,
};
use kithara_queue::{Queue, QueueCommand, QueueConfig, TrackId, Transition};
use kithara_signal::{FrameCount, SessionFrame};
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
    hang::with_expected_panic_dump_suppressed,
    kithara,
    off_thread::OffThread,
};
use kithara_warp::BeatGridId;

use super::ring::{
    CountingNode, CountingProbe, DeterministicToneNode, ManualRingConfig, ManualRingSession,
    RingRenderError, RingSessionError, fixtures::install_stereo_source,
};
use crate::consts;

fn session_rate() -> NonZeroU32 {
    NonZeroU32::new(consts::RING_ADMISSION_SAMPLE_RATE).expect("test sample rate is non-zero")
}

fn config(capacity_blocks: usize) -> ManualRingConfig {
    ManualRingConfig::new(
        session_rate(),
        consts::RING_ADMISSION_BLOCK_FRAMES,
        capacity_blocks,
    )
}

fn tone_session(capacity_blocks: usize) -> ManualRingSession {
    ManualRingSession::start_with(config(capacity_blocks), |ctx| {
        install_stereo_source(ctx, DeterministicToneNode::default())
            .map(|_| ())
            .map_err(RingSessionError::Setup)
    })
    .expect("start manual tone session")
}

fn start_deck(session: &ManualRingSession) -> BeatGridId {
    let grid_id = BeatGridId::allocate().expect("fixture grid id");
    if let Err(error) = session
        .install(grid_id, EventBus::default())
        .expect("install graph deck")
    {
        panic!("the graph failed to install the deck: {error}");
    }
    grid_id
}

fn remove_deck(session: &ManualRingSession, grid_id: BeatGridId) {
    if let Err(error) = session.remove(grid_id).expect("detach deck command") {
        panic!("the session failed to remove the deck: {error}");
    }
}

fn seated_queue(
    session: &ManualRingSession,
) -> (Queue<TestPools>, DeckRig<TestPools>, TestTempDir) {
    start_deck(session);
    let directory = TestTempDir::new();
    let path = directory.path().join("ring-clock.wav");
    std::fs::write(
        &path,
        kithara_test_fixtures::assets::fixed_constant_wav_render_half_4096().bytes(),
    )
    .expect("write seated queue fixture");
    let prep = ResourcePrep::builder()
        .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
        .build();
    let mut queue = Queue::new(
        QueueConfig::builder()
            .prep(prep)
            .store(
                AssetStore::builder(pools())
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .build(),
    );
    let mut rig = DeckRig::new(kithara_play::DeckMixerConfig::default()).expect("queue scope");
    let id = TrackId::allocate();
    apply_queue(
        session,
        &mut queue,
        &mut rig,
        QueueCommand::Append {
            position: kithara_play::Position::ZERO,
            id,
            source: format!("file://{}", path.display()).into(),
        },
    );
    apply_queue(
        session,
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id,
            transition: Transition::None,
        },
    );
    (queue, rig, directory)
}

fn apply_queue(
    session: &ManualRingSession,
    queue: &mut Queue<TestPools>,
    rig: &mut DeckRig<TestPools>,
    command: QueueCommand<TestPools>,
) {
    let output = session.binding().get();
    let mixer_config = kithara_play::DeckMixerConfig::default();
    let deck = DeckSnapshot::new(mixer_config.slots(), mixer_config.eq_bands());
    let pass = DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: SessionFrame::new(0),
        delivery: FrameCount::new(128),
        deck_delivery: FrameCount::new(128),
        output: &output,
        deck: &deck,
        planned_tempo: &kithara_play::mock::planned_tempo(),
    };
    let mut scope = rig.ring.scope(rig.scope).expect("queue scope");
    let mut out = Outbox::new(&mut scope, &mut rig.dispatcher).in_pass(pass);
    HostedDeck::tick(queue, pass, &mut out);
    Player::apply(queue, command, &mut out).expect("seated queue command");
}

#[kithara::test]
fn credit_partition_is_equivalent() {
    let split = tone_session(2);
    let combined = tone_session(2);

    split.credit(1).expect("first split credit");
    split.credit(1).expect("second split credit");
    combined.credit(2).expect("combined credits");

    let total_frames = (consts::RING_ADMISSION_BLOCK_FRAMES as usize) * 2;
    assert_eq!(
        split.drain(total_frames).expect("drain split session"),
        combined
            .drain(total_frames)
            .expect("drain combined session")
    );
    assert_eq!(
        split.clock_samples().expect("split clock"),
        combined.clock_samples().expect("combined clock")
    );
}

#[kithara::test]
fn commit_ledger_matches_firewheel_clock() {
    const CREDITS: usize = 5;
    let session = tone_session(CREDITS);
    let initial_clock = session.clock_samples().expect("initial clock");

    session.credit(CREDITS).expect("render credited blocks");

    let expected = (CREDITS as u64) * u64::from(consts::RING_ADMISSION_BLOCK_FRAMES);
    assert_eq!(
        session.committed_frames().expect("committed ledger"),
        expected
    );
    assert_eq!(
        session.clock_samples().expect("firewheel clock") - initial_clock,
        expected
    );
}

#[kithara::test]
fn constructor_sees_session_rate_and_new_stream_never_fires() {
    let probe = CountingProbe::default();
    let node_probe = probe.clone();
    let session = ManualRingSession::start_with(config(4), move |ctx| {
        install_stereo_source(ctx, CountingNode::new(node_probe))
            .map(|_| ())
            .map_err(RingSessionError::Setup)
    })
    .expect("start counting session");

    session.credit(1).expect("construct counting node");
    let unrelated = start_deck(&session);
    session.credit(1).expect("render after graph addition");
    remove_deck(&session, unrelated);
    session.credit(1).expect("render after graph removal");

    assert_eq!(probe.construction_count(), 1);
    assert_eq!(probe.construction_sample_rate(), Some(session_rate()));
    assert_eq!(probe.new_stream_count(), 0);
}

#[kithara::test]
fn backend_starts_exactly_once() {
    let session = ManualRingSession::start(config(3)).expect("start manual ring session");
    let unrelated = start_deck(&session);
    session.credit(2).expect("render across graph edit");
    remove_deck(&session, unrelated);
    session.credit(1).expect("render after graph removal");

    assert_eq!(session.start_count().expect("backend start ledger"), 1);
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog]
async fn clock_is_monotone_across_pause_and_graph_edits() {
    let owner = OffThread::spawn("ring-clock", || {
        let session = Arc::new(
            ManualRingSession::start(config(6)).expect("start manual ring session for player"),
        );
        let (mut queue, mut rig, _directory) = seated_queue(&session);
        apply_queue(
            &session,
            &mut queue,
            &mut rig,
            QueueCommand::Play { at: When::Next },
        );

        let initial = session.clock_samples().expect("initial clock");
        session.credit(1).expect("credit playing block");
        assert_eq!(
            session.clock_samples().expect("playing clock"),
            initial + u64::from(consts::RING_ADMISSION_BLOCK_FRAMES)
        );

        apply_queue(
            &session,
            &mut queue,
            &mut rig,
            QueueCommand::Pause { at: When::Next },
        );
        session.credit(1).expect("credit paused block");
        assert_eq!(
            session.clock_samples().expect("paused clock"),
            initial + 2 * u64::from(consts::RING_ADMISSION_BLOCK_FRAMES)
        );

        apply_queue(
            &session,
            &mut queue,
            &mut rig,
            QueueCommand::Play { at: When::Next },
        );
        session.credit(1).expect("credit resumed block");
        let before_edit = session.clock_samples().expect("resumed clock");
        assert_eq!(
            before_edit,
            initial + 3 * u64::from(consts::RING_ADMISSION_BLOCK_FRAMES)
        );

        let unrelated = start_deck(&session);
        assert_eq!(
            session.clock_samples().expect("clock after add"),
            before_edit
        );
        session.credit(1).expect("credit after graph addition");
        let after_add = session
            .clock_samples()
            .expect("clock after added-node credit");
        assert_eq!(
            after_add,
            before_edit + u64::from(consts::RING_ADMISSION_BLOCK_FRAMES)
        );
        remove_deck(&session, unrelated);
        assert_eq!(
            session.clock_samples().expect("clock after remove"),
            after_add
        );
        session.credit(1).expect("credit after graph removal");
        assert_eq!(
            session
                .clock_samples()
                .expect("clock after removed-node credit"),
            after_add + u64::from(consts::RING_ADMISSION_BLOCK_FRAMES)
        );
        Ok::<_, Infallible>(())
    })
    .await
    .expect("clock scenario owner");
    owner.close().await;
}

#[kithara::test]
fn graph_edits_compile_without_tick() {
    let session = tone_session(1);
    assert!(
        session
            .drain(consts::RING_ADMISSION_BLOCK_FRAMES as usize)
            .expect("drain before first credit")
            .is_empty()
    );

    session
        .credit(1)
        .expect("credit compiles pending tone graph");

    let rendered = session
        .drain(consts::RING_ADMISSION_BLOCK_FRAMES as usize)
        .expect("drain compiled tone graph");
    assert!(rendered.iter().any(|sample| *sample != 0.0));
}

#[kithara::test]
fn render_before_arming_is_refused_typed() {
    let session = ManualRingSession::start(config(1)).expect("start probed ring session");

    assert_eq!(
        session.pre_arm_error().expect("pre-arm probe result"),
        Some(RingRenderError::NotArmed)
    );
    assert_eq!(session.committed_frames().expect("pre-arm ledger"), 0);
    assert_eq!(session.clock_samples().expect("pre-arm clock"), 0);
    assert!(
        session
            .drain(consts::RING_ADMISSION_BLOCK_FRAMES as usize)
            .expect("pre-arm ring")
            .is_empty()
    );
}

#[kithara::test]
fn full_ring_backpressures_typed() {
    let session = tone_session(1);
    session.credit(1).expect("fill one-block ring");
    let clock_at_full = session.clock_samples().expect("clock at full ring");
    let committed_at_full = session.committed_frames().expect("ledger at full ring");

    let error = session.credit(1).expect_err("full ring must refuse credit");
    assert!(matches!(
        error,
        RingSessionError::Render(RingRenderError::Full)
    ));
    assert_eq!(
        session.clock_samples().expect("clock after refusal"),
        clock_at_full
    );
    assert_eq!(
        session.committed_frames().expect("ledger after refusal"),
        committed_at_full
    );

    let drained = session
        .drain(consts::RING_ADMISSION_BLOCK_FRAMES as usize)
        .expect("drain full ring");
    assert_eq!(
        drained.len(),
        (consts::RING_ADMISSION_BLOCK_FRAMES as usize) * 2
    );
    session.credit(1).expect("credit after draining ring");
    assert_eq!(
        session.clock_samples().expect("clock after retry"),
        clock_at_full + u64::from(consts::RING_ADMISSION_BLOCK_FRAMES)
    );
}

#[kithara::test]
fn shutdown_joins_and_panics_propagate() {
    let normal = ManualRingSession::start(config(1)).expect("start normal session");
    normal.shutdown().expect("normal shutdown joins");

    let panicking = ManualRingSession::start_with(config(1), |ctx| {
        install_stereo_source(ctx, PanickingNode)
            .map(|_| ())
            .map_err(RingSessionError::Setup)
    })
    .expect("start panicking session");
    let error = panicking
        .credit(1)
        .expect_err("worker panic must surface from credit");
    assert!(matches!(
        &error,
        RingSessionError::WorkerPanicked { message } if message == "ring fixture panic"
    ));
    let shutdown_error = panicking
        .shutdown()
        .expect_err("shutdown retains worker panic");
    assert!(matches!(
        shutdown_error,
        RingSessionError::WorkerPanicked { message } if message == "ring fixture panic"
    ));
}

#[derive(Clone, Copy)]
struct PanickingNode;

impl AudioNode for PanickingNode {
    type Configuration = EmptyConfig;

    fn construct_processor(
        &self,
        _configuration: &Self::Configuration,
        _cx: ConstructProcessorContext,
    ) -> Result<impl AudioNodeProcessor, NodeError> {
        Ok(PanickingProcessor)
    }

    fn info(&self, _configuration: &Self::Configuration) -> Result<AudioNodeInfo, NodeError> {
        Ok(AudioNodeInfo::new()
            .debug_name("ring_panicking")
            .channel_config(ChannelConfig {
                num_inputs: ChannelCount::ZERO,
                num_outputs: ChannelCount::STEREO,
            }))
    }
}

struct PanickingProcessor;

impl AudioNodeProcessor for PanickingProcessor {
    fn process(
        &mut self,
        _info: &ProcInfo,
        _buffers: ProcBuffers,
        _extra: &mut ProcExtra,
    ) -> ProcessStatus {
        with_expected_panic_dump_suppressed(&["ring fixture panic"], || {
            panic!("ring fixture panic")
        })
    }
}

#[cfg(feature = "no-block")]
#[kithara::test(tokio, flash(false))]
#[should_panic(expected = "[no_block]")]
async fn session_command_bridge_does_not_suppress_runtime_blocking() {
    let _mode = force_panic_mode();
    let session = ManualRingSession::start(config(1)).expect("ring session");
    let _ = session.tick();
}
