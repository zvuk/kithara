use kithara_command::ScopedSender;
use kithara_config::ConfigOwner;
use kithara_signal::SessionFrame;

use super::{
    state::{OutputPhase, SessionState, SessionStream},
    transport::OutputActivity,
};
use crate::consts::IDLE_QUIESCENT_BLOCKS;

/// Controls whether an active realtime hardware stream pauses while idle.
pub(crate) trait StreamControl {
    fn set_paused(&mut self, paused: bool) -> Result<(), String> {
        let _ = paused;
        Ok(())
    }
}

impl<T: StreamControl> StreamControl for Box<T> {
    fn set_paused(&mut self, paused: bool) -> Result<(), String> {
        (**self).set_paused(paused)
    }
}

impl StreamControl for () {}

/// Tracks realtime quiescence hysteresis and pending owner work for stream pause/resume.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct StreamActivity {
    paused: bool,
    pending_work: bool,
    quiescent_blocks: u8,
    last_completed_frame: Option<SessionFrame>,
}

impl StreamActivity {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn mark_pending(&mut self) {
        self.pending_work = true;
        self.quiescent_blocks = 0;
    }

    pub(crate) fn update(
        &mut self,
        owner_busy: bool,
        observed: Option<OutputActivity>,
    ) -> Option<bool> {
        let busy = owner_busy || self.pending_work;
        let fresh = match (observed, self.last_completed_frame) {
            (Some(activity), Some(prev)) if activity.completed_frame() > prev => {
                self.last_completed_frame = Some(activity.completed_frame());
                Some(activity)
            }
            (Some(activity), None) => {
                self.last_completed_frame = Some(activity.completed_frame());
                Some(activity)
            }
            _ => None,
        };
        let desired_paused = if busy {
            self.quiescent_blocks = 0;
            false
        } else if let Some(activity) = fresh {
            if activity.quiescent() {
                self.quiescent_blocks = self.quiescent_blocks.saturating_add(1);
                self.quiescent_blocks >= IDLE_QUIESCENT_BLOCKS
            } else {
                self.quiescent_blocks = 0;
                false
            }
        } else {
            self.paused
        };
        if desired_paused == self.paused {
            self.pending_work = false;
            None
        } else {
            Some(desired_paused)
        }
    }

    pub(crate) fn confirm_paused(&mut self, paused: bool) {
        self.paused = paused;
        if !paused {
            self.pending_work = false;
        }
    }
}

/// Synchronizes the realtime output stream's paused state with session activity.
pub(crate) fn sync_stream_activity<T: StreamControl, S>(
    state: &mut SessionState<T, S>,
) -> Result<(), String> {
    if !matches!(state.stream, Some(SessionStream::Realtime { .. })) {
        state.stream_activity.reset();
        return Ok(());
    }
    let owner_busy = state.output_phase == OutputPhase::Starting
        || state.session_output_node_id.is_none()
        || state.reserved_session_grid.is_some()
        || !state.retired_decks.is_empty()
        || state.taps.has_any()
        || state.settings.config().metronome().enabled()
        || state
            .channel
            .as_ref()
            .is_some_and(ScopedSender::has_pending_delivery)
        || state.ctx.as_mut().is_some_and(|ctx| !ctx.quiescent());
    let observed = state
        .transport_observation
        .as_mut()
        .and_then(|observation| observation.read().activity());
    let Some(desired_paused) = state.stream_activity.update(owner_busy, observed) else {
        return Ok(());
    };
    if let Some(SessionStream::Realtime { backend }) = &mut state.stream {
        backend.set_paused(desired_paused)?;
        state.stream_activity.confirm_paused(desired_paused);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    fn frame(samples: i64) -> SessionFrame {
        SessionFrame::new(samples)
    }

    #[kithara::test]
    fn stream_activity_requires_two_quiescent_blocks_and_resets_on_pending_work() {
        let mut activity = StreamActivity::default();
        assert_eq!(activity.update(true, None), None);
        assert_eq!(activity.update(false, None), None);

        let first = Some(OutputActivity::new(frame(128), true));
        assert_eq!(activity.update(false, first), None);
        assert_eq!(activity.update(false, first), None);

        let second = Some(OutputActivity::new(frame(256), true));
        assert_eq!(activity.update(false, second), Some(true));
        activity.confirm_paused(true);

        assert_eq!(activity.update(false, second), None);
        let third = Some(OutputActivity::new(frame(384), true));
        assert_eq!(activity.update(false, third), None);

        activity.mark_pending();
        assert_eq!(activity.update(false, third), Some(false));
        assert_eq!(activity.update(false, third), Some(false));
        activity.confirm_paused(false);

        assert_eq!(
            activity.update(false, Some(OutputActivity::new(frame(512), true))),
            None
        );
        assert_eq!(activity.update(true, None), None);
        assert_eq!(
            activity.update(false, Some(OutputActivity::new(frame(640), true))),
            None
        );
        assert_eq!(
            activity.update(false, Some(OutputActivity::new(frame(768), true))),
            Some(true)
        );
        activity.confirm_paused(true);

        assert_eq!(
            activity.update(true, Some(OutputActivity::new(frame(768), true))),
            Some(false)
        );
        activity.confirm_paused(false);
        assert_eq!(
            activity.update(false, Some(OutputActivity::new(frame(896), false))),
            None
        );
        assert_eq!(
            activity.update(false, Some(OutputActivity::new(frame(1024), true))),
            None
        );
        assert_eq!(
            activity.update(false, Some(OutputActivity::new(frame(1152), true))),
            Some(true)
        );
        activity.confirm_paused(true);

        activity.reset();
        assert_eq!(
            activity.update(false, Some(OutputActivity::new(frame(1152), true))),
            None
        );
        assert_eq!(
            activity.update(false, Some(OutputActivity::new(frame(1280), true))),
            Some(true)
        );
    }

    #[cfg(all(feature = "offline", feature = "mock", not(target_arch = "wasm32")))]
    mod graph_tests {
        use std::num::NonZeroU32;

        use bevy_platform::time::Instant;
        use firewheel::{ActivateInfo, backend::BackendProcessInfo, node::StreamStatus};
        use kithara_command::{
            Batch, ChannelConfig, Live, Outcome, ScopedReceipt, Sender, Seq, When, channel,
        };
        use kithara_config::ConfigOwner;
        use kithara_effects::LimiterConfig;
        use kithara_events::TrackId;
        use kithara_output::OutputGroup;
        use kithara_platform::time::{Duration, WallInstant};
        use kithara_play::{
            DeckPass, HostedDeck, Outbox, PlayWorker, PlayWorkerConfig, Player, Position,
            ResourceLoad, ResourcePrep, TrackReceipt,
        };
        use kithara_queue::{Queue, QueueCommand, QueueConfig, TrackSource, Transition};
        use kithara_render::{DispatcherProtocol, LaneId};
        use kithara_signal::AudioSpec;
        use kithara_test_utils::{
            TestTempDir,
            bufpool::{TestPools, pools},
            kithara,
        };
        use kithara_warp::BeatGridId;

        use super::*;
        use crate::{
            DeckId, HostConfig, HostSettings, HostSettingsChange, HostSettingsExec,
            MetronomeConfigChange, PassClock,
            api::{Tap, Tempo},
            rt::SessionOutput,
            session::{
                context::SessionGraph,
                decks::{Deck, Decks},
                dispatch::tick_session,
                graph::{drop_idle_context, install_deck, remove_deck, tap},
                processor::SessionProcessor,
                queue::{place_moved, settle_receipt},
                state::{DeckNode, HostRoot, RootView, SessionBufferConfig, ensure_ctx},
            },
        };

        const TEST_SAMPLE_RATE: u32 = 44_100;
        const BLOCK_FRAMES: usize = 128;

        struct PausableStream {
            processor: SessionProcessor,
            paused: bool,
            transitions: Vec<bool>,
            sample_rate: u32,
            block_frames: usize,
            rendered_frames: u64,
        }

        impl PausableStream {
            fn start(
                ctx: &mut SessionGraph,
                sample_rate: u32,
                _decks: &mut [DeckNode],
            ) -> Result<Self, String> {
                let rate = NonZeroU32::new(sample_rate)
                    .ok_or_else(|| "test sample rate must be non-zero".to_owned())?;
                let block_frames =
                    NonZeroU32::new(u32::try_from(BLOCK_FRAMES).expect("block frames fit u32"))
                        .expect("non-zero test block frames");
                let processor = ctx
                    .activate(ActivateInfo {
                        sample_rate: rate,
                        max_block_frames: block_frames,
                        num_stream_in_channels: 0,
                        num_stream_out_channels: 2,
                        input_to_output_latency_seconds: 0.0,
                    })
                    .map_err(|error| error.to_string())?;
                Ok(Self {
                    processor,
                    paused: false,
                    transitions: Vec::new(),
                    sample_rate,
                    block_frames: BLOCK_FRAMES,
                    rendered_frames: 0,
                })
            }

            fn render_if_running(&mut self) -> Option<Vec<f32>> {
                if self.paused {
                    return None;
                }
                let mut output = vec![0.0_f32; self.block_frames * 2];
                let nanos = u128::from(self.rendered_frames).saturating_mul(1_000_000_000)
                    / u128::from(self.sample_rate);
                let elapsed = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
                self.processor.render(
                    &mut output,
                    BackendProcessInfo {
                        frames: self.block_frames,
                        process_timestamp: Some(Instant::now()),
                        duration_since_stream_start: elapsed,
                        input_stream_status: StreamStatus::empty(),
                        output_stream_status: StreamStatus::empty(),
                        dropped_frames: 0,
                        process_to_playback_delay: Some(Duration::ZERO),
                    },
                );
                self.rendered_frames = self
                    .rendered_frames
                    .saturating_add(self.block_frames as u64);
                Some(output)
            }
        }

        impl StreamControl for PausableStream {
            fn set_paused(&mut self, paused: bool) -> Result<(), String> {
                if self.paused != paused {
                    self.paused = paused;
                    self.transitions.push(paused);
                }
                Ok(())
            }
        }

        struct ActivityRig {
            state: SessionState<PausableStream, TestPools>,
            decks: Decks<TestPools, Queue<TestPools>>,
            dispatcher: Sender<DispatcherProtocol<ResourceLoad>>,
            worker: PlayWorker<TestPools>,
            _dispatcher_task: kithara_worker::TaskHandle,
            retired_dispatches: Vec<Seq>,
            retired_lanes: Vec<LaneId>,
        }

        impl ActivityRig {
            fn new() -> Self {
                let rate = NonZeroU32::new(TEST_SAMPLE_RATE).expect("valid sample rate");
                let root = HostRoot::new(BeatGridId::allocate().expect("fixture grid id"), rate);
                let settings = HostSettings::builder().sample_rate(rate).build();
                let root_view = RootView::new(&root, settings);
                let state = SessionState::new(
                    root,
                    root_view,
                    SessionBufferConfig::default(),
                    SessionOutput::new(LimiterConfig::default(), pools()),
                    Live::new(settings).expect("fixture live settings"),
                    HostConfig::builder(pools())
                        .settings(settings)
                        .build()
                        .channel_config(),
                    |ctx, rate, decks, _prev| {
                        PausableStream::start(ctx, rate, decks)
                            .map(|backend| SessionStream::Realtime { backend })
                    },
                );
                let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
                let (dispatcher, dispatcher_inbox) = channel(ChannelConfig::builder().build());
                let dispatcher_task = worker
                    .start_dispatcher(dispatcher_inbox)
                    .expect("start test dispatcher");
                Self {
                    state,
                    decks: Decks::default(),
                    dispatcher,
                    worker,
                    _dispatcher_task: dispatcher_task,
                    retired_dispatches: Vec::new(),
                    retired_lanes: Vec::new(),
                }
            }

            fn stream(&self) -> &PausableStream {
                match self.state.stream.as_ref().expect("active realtime stream") {
                    SessionStream::Realtime { backend } => backend,
                    #[cfg(feature = "offline")]
                    SessionStream::Offline(_) => panic!("expected realtime PausableStream"),
                }
            }

            fn stream_mut(&mut self) -> &mut PausableStream {
                match self.state.stream.as_mut().expect("active realtime stream") {
                    SessionStream::Realtime { backend } => backend,
                    #[cfg(feature = "offline")]
                    SessionStream::Offline(_) => panic!("expected realtime PausableStream"),
                }
            }

            delegate::delegate! {
                to self {
                    #[expr($.paused)]
                    #[call(stream)]
                    fn is_paused(&self) -> bool;
                    #[expr(std::mem::take(&mut $.transitions))]
                    #[call(stream_mut)]
                    fn take_transitions(&mut self) -> Vec<bool>;
                }
            }

            fn register_deck(&mut self) -> DeckId {
                ensure_ctx(&mut self.state).expect("ensure session context");
                let id = BeatGridId::allocate().expect("deck id");
                let prep = ResourcePrep::builder().worker(self.worker.clone()).build();
                let queue = Queue::new(QueueConfig::builder().prep(prep).build());
                let scope = self
                    .state
                    .channel
                    .as_mut()
                    .expect("session channel")
                    .open(queue.mixer_config().slots().get())
                    .expect("open deck scope");
                let (record, inputs) = Deck::new(Box::new(queue), scope);
                let bus = record.session_bus.clone();
                install_deck(&mut self.state, id, inputs, pools(), Some(bus))
                    .expect("install deck node");
                self.decks.0.push((id, record));
                id
            }

            fn with_deck<F>(&mut self, index: usize, clock: Option<PassClock>, visit: F)
            where
                F: FnOnce(&mut Queue<TestPools>, DeckPass<'_>, &mut Outbox<'_>),
            {
                let output = self.state.root_view.output.get();
                let planned_tempo = self.state.timeline.trajectory();
                let record = &mut self.decks.0[index].1;
                let Some(mut port) = self
                    .state
                    .channel
                    .as_mut()
                    .and_then(|channel| channel.scope(record.scope))
                else {
                    return;
                };
                let snapshot = record.snapshot.read();
                let pass = DeckPass {
                    mix: *record.mix.config(),
                    suspended: false,
                    now: clock.map_or_default(|c| c.now),
                    delivery: clock.map_or_default(|c| c.delivery),
                    deck_delivery: clock.map_or_default(|c| c.deck_delivery),
                    output: &output,
                    deck: snapshot,
                    planned_tempo,
                };
                let mut out = Outbox::new(&mut port, &mut self.dispatcher)
                    .lend_mix(&mut record.mix)
                    .lend_session(
                        &mut record.suspended_at,
                        &record.session_bus,
                        snapshot.blocks,
                    )
                    .track_dispatches(&mut record.dispatches);
                if clock.is_some() {
                    out = out.in_pass(pass);
                }
                visit(&mut record.deck, pass, &mut out);
            }

            fn apply_queue(&mut self, id: DeckId, command: QueueCommand<TestPools>) {
                self.state.begin_iteration();
                let clock = self.state.iteration_clock;
                let index = self.decks.index(id).expect("registered deck");
                self.with_deck(index, clock, |deck, _pass, out| {
                    Player::apply(deck, command, out).expect("apply queue command");
                });
            }

            fn configure(&mut self, change: HostSettingsChange, at: When<SessionFrame>) {
                self.state.begin_iteration();
                self.state
                    .exec(change, at, &mut ())
                    .expect("apply host setting change");
            }

            fn close_deck(&mut self, id: DeckId) {
                let index = self.decks.index(id).expect("registered deck");
                self.state.begin_iteration();
                let clock = self.state.iteration_clock.unwrap_or_default();
                self.with_deck(index, Some(clock), |deck, _pass, out| {
                    HostedDeck::close(deck, out).expect("close deck");
                });
                let record = &mut self.decks.0[index].1;
                record.releasing = true;
                self.state
                    .channel
                    .as_mut()
                    .expect("session channel")
                    .close(record.scope)
                    .expect("close scope");
            }
        }

        impl ActivityRig {
            fn sync(&mut self) {
                sync_stream_activity(&mut self.state).expect("sync stream activity");
                self.state.publish_root();
            }

            fn owner_pass(&mut self, tick_decks: bool) {
                self.state.begin_iteration();
                self.drain_dispatcher();
                self.route_receipts(self.state.iteration_clock);
                if tick_decks {
                    self.tick_decks();
                }
                tick_session(&mut self.state).expect("tick session");
                self.state.publish_staged();
                self.route_receipts(self.state.iteration_clock);
                self.poll_events();
                if self.state.stream.is_none() && self.decks.0.is_empty() {
                    drop_idle_context(&mut self.state).expect("drop idle context");
                }
                self.sync();
            }

            fn step(&mut self) -> Option<Vec<f32>> {
                self.owner_pass(true);
                let rendered = self.stream_mut().render_if_running();
                self.owner_pass(false);
                rendered
            }

            fn pump_until_paused(&mut self, max_steps: usize) {
                for _ in 0..max_steps {
                    if self.is_paused() {
                        return;
                    }
                    self.step();
                }
                assert!(
                    self.is_paused(),
                    "stream did not pause within {max_steps} blocks"
                );
            }

            fn drain_dispatcher(&mut self) {
                let clock = self.state.iteration_clock;
                loop {
                    let receipt = {
                        let mut receipts = self.dispatcher.receipts();
                        receipts.next()
                    };
                    let Some(receipt) = receipt else {
                        break;
                    };
                    let Some(index) = self
                        .decks
                        .0
                        .iter()
                        .position(|(_, record)| record.dispatches.contains(&receipt.seq()))
                    else {
                        if let Some(index) = self
                            .retired_dispatches
                            .iter()
                            .position(|seq| *seq == receipt.seq())
                        {
                            self.retired_dispatches.remove(index);
                            if let Outcome::Applied {
                                data: kithara_render::Dispatched::Loaded(loaded),
                                ..
                            } = receipt.outcome()
                            {
                                self.retired_lanes.push(loaded.lane);
                            }
                        }
                        continue;
                    };
                    self.decks.0[index]
                        .1
                        .dispatches
                        .retain(|seq| *seq != receipt.seq());
                    self.with_deck(index, clock, |deck, pass, out| {
                        HostedDeck::settle(deck, TrackReceipt::Loaded(receipt), pass, out);
                    });
                }
                while self.dispatcher.available() != 0 {
                    let Some(lane) = self.retired_lanes.pop() else {
                        break;
                    };
                    if let Ok(seq) = self.dispatcher.send(
                        When::Next,
                        Batch {
                            basis: Vec::new(),
                            commands: vec![kithara_render::DispatcherCommand::Release(lane)],
                        },
                    ) {
                        self.retired_dispatches.push(seq);
                    }
                }
            }

            fn route_receipts(&mut self, clock: Option<PassClock>) {
                let mut moved = Vec::new();
                while let Some(receipt) =
                    self.state.channel.as_mut().and_then(ScopedSender::receipt)
                {
                    match receipt {
                        ScopedReceipt::Root(receipt) => {
                            settle_receipt(&mut self.state, &receipt, &mut moved);
                        }
                        ScopedReceipt::Scope(scope, receipt) => {
                            let Some(index) = self
                                .decks
                                .0
                                .iter()
                                .position(|(_, record)| record.scope == scope)
                            else {
                                continue;
                            };
                            let _ = self.decks.0[index].1.mix.settle(&receipt);
                            let seq = receipt.seq();
                            let (outcome, mut batch) = receipt.into();
                            self.with_deck(index, clock, |deck, pass, out| {
                                HostedDeck::settle(
                                    deck,
                                    TrackReceipt::Deck {
                                        seq,
                                        outcome: &outcome,
                                        batch: &mut batch,
                                    },
                                    pass,
                                    out,
                                );
                            });
                        }
                        ScopedReceipt::Closed(scope) => {
                            let Some(index) = self
                                .decks
                                .0
                                .iter()
                                .position(|(_, record)| record.scope == scope)
                            else {
                                continue;
                            };
                            let id = self.decks.0[index].0;
                            if self.state.deck_nodes.iter().any(|deck| deck.id == id) {
                                remove_deck(&mut self.state, id).expect("retire closed deck node");
                            }
                            let (_, mut record) = self.decks.0.remove(index);
                            self.retired_dispatches.append(&mut record.dispatches);
                            HostedDeck::release(&mut *record.deck);
                        }
                    }
                }
                place_moved(&mut self.state, moved);
            }

            fn poll_events(&mut self) {
                let Some(clock) = self.state.iteration_clock else {
                    return;
                };
                for index in 0..self.decks.0.len() {
                    let events: Vec<_> = self.decks.0[index].1.receipts.drain().collect();
                    if events.is_empty() {
                        continue;
                    }
                    self.with_deck(index, Some(clock), |deck, pass, out| {
                        for event in events {
                            HostedDeck::settle(deck, TrackReceipt::Event(event), pass, out);
                        }
                    });
                }
            }

            fn tick_decks(&mut self) {
                let clock = self.state.iteration_clock;
                for index in 0..self.decks.0.len() {
                    if self.decks.0[index].1.releasing {
                        continue;
                    }
                    self.with_deck(index, clock, |deck, pass, out| {
                        HostedDeck::tick(deck, pass, out);
                    });
                }
            }
        }

        fn has_signal(samples: &[f32]) -> bool {
            samples.iter().any(|sample| *sample != 0.0)
        }

        #[kithara::test(tokio)]
        async fn idle_stream_pauses_after_fade_out_and_resumes_on_play_and_commands() {
            kithara_platform::tokio::task::spawn_blocking(
                run_idle_stream_pauses_after_fade_out_and_resumes_on_play_and_commands,
            )
            .await
            .expect("activity playback lifecycle test completes");
        }

        fn run_idle_stream_pauses_after_fade_out_and_resumes_on_play_and_commands() {
            let mut rig = ActivityRig::new();
            let id = rig.register_deck();

            rig.pump_until_paused(16);
            assert!(rig.step().is_none(), "paused stream must not render");
            assert_eq!(rig.take_transitions(), vec![true]);

            let directory = TestTempDir::new();
            let path = directory.path().join("tone.wav");
            let sample_rate = NonZeroU32::new(TEST_SAMPLE_RATE).expect("non-zero rate");
            kithara_play::mock::write_pcm_wav(
                &path,
                &[0.5_f32; 8_192],
                AudioSpec::new(2, sample_rate),
            )
            .expect("write fixture WAV");

            let item = TrackId::allocate();
            rig.apply_queue(
                id,
                QueueCommand::Append {
                    position: Position::ZERO,
                    id: item,
                    source: TrackSource::Uri(path.to_string_lossy().into_owned()),
                },
            );
            rig.apply_queue(
                id,
                QueueCommand::Select {
                    id: item,
                    transition: Transition::None,
                },
            );
            rig.apply_queue(id, QueueCommand::Play { at: When::Next });

            let deadline = WallInstant::now() + Duration::from_secs(5);
            let mut active_blocks = 0;
            while WallInstant::now() < deadline {
                if let Some(samples) = rig.step()
                    && has_signal(&samples)
                {
                    assert!(!rig.is_paused());
                    active_blocks += 1;
                    if active_blocks >= 3 {
                        break;
                    }
                }
                kithara_platform::thread::yield_now();
            }
            assert!(active_blocks >= 3, "playback did not emit non-zero audio");
            assert!(rig.take_transitions().contains(&false));

            rig.apply_queue(id, QueueCommand::Pause { at: When::Next });
            let mut tail_blocks = 0;
            let mut saw_pause = false;
            for _ in 0..128 {
                if let Some(samples) = rig.step()
                    && has_signal(&samples)
                {
                    assert!(
                        !rig.is_paused(),
                        "stream paused while fade-out or limiter tail was still audible"
                    );
                    tail_blocks += 1;
                }
                if rig.is_paused() {
                    saw_pause = true;
                    break;
                }
            }
            assert!(tail_blocks >= 1, "expected audible fade/tail after Pause");
            assert!(saw_pause, "stream did not pause after fade-out drained");
            assert!(rig.step().is_none());
            assert_eq!(rig.take_transitions(), vec![true]);

            rig.apply_queue(
                id,
                QueueCommand::Seek {
                    to: Position::from_millis(10),
                },
            );
            rig.owner_pass(false);
            assert!(!rig.is_paused(), "Seek must wake the paused stream");
            rig.pump_until_paused(64);
            assert_eq!(rig.take_transitions(), vec![false, true]);

            let new_tempo = Tempo::new(140.0).expect("valid tempo");
            rig.configure(HostSettingsChange::Tempo(new_tempo), When::Next);
            rig.owner_pass(false);
            assert!(!rig.is_paused(), "Tempo change must wake the paused stream");
            rig.pump_until_paused(64);
            assert_eq!(
                rig.state.settings.config().tempo(),
                new_tempo,
                "paused Host tempo update did not commit"
            );
            assert_eq!(rig.take_transitions(), vec![false, true]);

            rig.apply_queue(id, QueueCommand::Play { at: When::Next });
            let deadline = WallInstant::now() + Duration::from_secs(5);
            let mut resumed_audio = false;
            while WallInstant::now() < deadline {
                if let Some(samples) = rig.step()
                    && has_signal(&samples)
                {
                    assert!(!rig.is_paused());
                    resumed_audio = true;
                    break;
                }
                kithara_platform::thread::yield_now();
            }
            assert!(resumed_audio, "Play from paused did not resume audio");
            assert_eq!(rig.take_transitions(), vec![false]);
        }

        #[kithara::test]
        fn metronome_and_taps_keep_stream_running_until_disabled() {
            let mut rig = ActivityRig::new();
            let _id = rig.register_deck();
            rig.pump_until_paused(16);
            assert_eq!(rig.take_transitions(), vec![true]);

            rig.configure(
                HostSettingsChange::Metronome(MetronomeConfigChange::Enabled(true)),
                When::Next,
            );
            rig.owner_pass(false);
            assert!(!rig.is_paused());
            for _ in 0..16 {
                assert!(
                    rig.step().is_some(),
                    "stream paused while metronome enabled"
                );
                assert!(!rig.is_paused());
            }

            rig.configure(
                HostSettingsChange::Metronome(MetronomeConfigChange::Enabled(false)),
                When::Next,
            );
            let mut paused = false;
            for _ in 0..128 {
                if let Some(samples) = rig.step()
                    && has_signal(&samples)
                {
                    assert!(
                        !rig.is_paused(),
                        "stream paused while metronome tail was still audible"
                    );
                }
                if rig.is_paused() {
                    paused = true;
                    break;
                }
            }
            assert!(paused, "stream did not pause after disabling metronome");
            assert_eq!(rig.take_transitions(), vec![false, true]);

            tap::attach(&mut rig.state, Tap::Master, OutputGroup::new()).expect("attach tap");
            rig.sync();
            assert!(!rig.is_paused());
            for _ in 0..8 {
                assert!(rig.step().is_some(), "stream paused while tap attached");
                assert!(!rig.is_paused());
            }

            tap::detach(&mut rig.state, Tap::Master);
            rig.pump_until_paused(32);
            assert_eq!(rig.take_transitions(), vec![false, true]);
        }

        #[kithara::test]
        fn closing_one_of_two_paused_decks_wakes_and_settles_without_deadlock() {
            let mut rig = ActivityRig::new();
            let first = rig.register_deck();
            let second = rig.register_deck();
            rig.pump_until_paused(16);
            assert_eq!(rig.take_transitions(), vec![true]);

            rig.close_deck(first);
            rig.owner_pass(false);
            assert!(
                !rig.is_paused(),
                "closing a paused deck must wake the stream"
            );

            rig.pump_until_paused(64);
            assert_eq!(rig.decks.0.len(), 1);
            assert_eq!(rig.decks.0[0].0, second);
            assert!(rig.state.retired_decks.is_empty());
            assert_eq!(rig.take_transitions(), vec![false, true]);
        }

        #[kithara::test]
        fn scheduled_future_command_keeps_stream_running_until_applied() {
            let mut rig = ActivityRig::new();
            let _id = rig.register_deck();
            rig.pump_until_paused(16);
            assert_eq!(rig.take_transitions(), vec![true]);

            rig.state.begin_iteration();
            let base = rig.state.iteration_clock.expect("iteration clock").now;
            let offset = i64::try_from(BLOCK_FRAMES * 6).expect("block offset fits i64");
            let scheduled_tempo = Tempo::new(150.0).expect("valid tempo");
            rig.configure(
                HostSettingsChange::Tempo(scheduled_tempo),
                When::At(SessionFrame::new(i64::from(base) + offset)),
            );
            rig.owner_pass(false);
            assert!(!rig.is_paused());

            for _ in 0..5 {
                assert!(
                    rig.step().is_some(),
                    "stream paused before scheduled command"
                );
                assert!(!rig.is_paused());
            }

            rig.pump_until_paused(16);
            assert_eq!(rig.state.settings.config().tempo(), scheduled_tempo);
            assert_eq!(rig.take_transitions(), vec![false, true]);
        }
    }
}
