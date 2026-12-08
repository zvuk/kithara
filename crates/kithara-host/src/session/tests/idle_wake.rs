use std::num::NonZeroUsize;

use kithara_audio::AudioObserverSlot;
use kithara_command::{ChannelConfig, When};
use kithara_config::Config;
use kithara_events::TrackId;
use kithara_platform::time::Duration;
use kithara_play::{
    DeckMixSettingsChange, DeckMixerConfig, DeckPass, HostedDeck, Outbox, PlayError, PlayWorker,
    PlayWorkerConfig, Player, PlayerConfig, PlayerImpl, Position, ResourceConfig, ResourcePrep,
    ResourceSrc, Slot, Track, TrackCommand, TrackReceipt, TrackSnapshot, TrackStatus,
};
use kithara_queue::{
    ActionAtItemEnd, Queue, QueueCommand, QueueConfig, TrackSource,
    TrackStatus as QueueTrackStatus, Transition,
};
use kithara_signal::{AudioSpec, FrameCount};
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
    kithara,
    off_thread::OffThread,
    wait_until_blocking,
};
use kithara_warp::BeatGridId;

use crate::{
    HostCommand, HostOwner,
    mock::TestState,
    session::{graph::idle, offline::mock::start, state::OutputPhase},
};

struct HostedIdle<D: HostedDeck<TestPools>> {
    state: TestState<D>,
    id: BeatGridId,
    frame: u64,
    source: TestTempDir,
}

impl<D: HostedDeck<TestPools>> HostedIdle<D> {
    fn new(deck: D) -> Self {
        let mut state = TestState::new(start);
        let id = BeatGridId::allocate().expect("deck id");
        state
            .owner
            .apply(HostCommand::Register {
                id,
                deck: Box::new(deck),
            })
            .expect("registration");
        let source = TestTempDir::new();
        kithara_play::mock::write_pcm_wav(
            &source.path().join("wake.wav"),
            &vec![0.25; 88_200],
            AudioSpec::stereo(std::num::NonZeroU32::new(44_100).expect("rate")),
        )
        .expect("wave fixture");
        let mut session = Self {
            state,
            id,
            frame: 0,
            source,
        };
        session.step();
        session
    }

    fn assert_stays_suspended(&mut self) {
        self.state.owner.pass();
        assert_eq!(self.state.output_phase, OutputPhase::Suspended);
        assert!(self.state.stream.is_none());
    }

    fn assert_woken(&mut self) {
        self.state.owner.pass();
        assert_eq!(self.state.output_phase, OutputPhase::Running);
        assert!(self.state.stream.is_some());
    }

    fn audible(&mut self) {
        wait_until_blocking(Duration::from_secs(2), "resumed audio", || self.step())
            .expect("output resumes");
    }

    fn pass(&mut self) {
        self.state.owner.begin_pass();
        for message in self.state.messages.try_iter() {
            message.run(&mut self.state.owner);
        }
        let timed = self.state.owner.clock().is_some();
        self.state.owner.each_deck(&mut |_, deck, out, pass| {
            deck.drain(pass, out);
            if timed {
                deck.tick(pass, out);
            }
        });
        self.state.owner.pass();
    }

    fn settle_idle(&mut self) {
        let dispatcher_capacity = ChannelConfig::builder().build().values().capacity.get();
        let settled = wait_until_blocking(Duration::from_secs(2), "deck releases output", || {
            self.step();
            let mut idle = false;
            self.visit(|deck, out, _| {
                // A settled deck can still owe the host a dispatcher receipt.
                idle = !deck.wants_output() && out.dispatcher_available() == dispatcher_capacity;
            });
            idle
        });
        assert!(settled.is_ok(), "deck did not release output: {settled:?}");
    }

    fn step(&mut self) -> bool {
        self.pass();
        if self.state.stream.is_none() {
            return false;
        }
        let mut output = [0.0; 1_024];
        self.state
            .owner
            .render_offline(self.frame, 512, &mut output)
            .expect("render");
        self.frame += 512;
        self.pass();
        output.iter().any(|sample| sample.abs() > 0.01)
    }

    fn suspend(&mut self) {
        idle(&mut *self.state).expect("stop route");
        self.state.output_phase = OutputPhase::Suspended;
        self.state.stream_activity = super::StreamActivity::default();
        self.state.publish_root();
        self.frame = 0;
        self.state.owner.begin_pass();
        self.state
            .owner
            .each_deck(&mut |_, deck, out, pass| deck.drain(pass, out));
        assert!(self.state.owner.clock().is_none());
        assert!(self.state.stream.is_none());
    }

    fn visit<F>(&mut self, mut visit: F)
    where
        F: FnMut(&mut D, &mut Outbox<'_>, DeckPass<'_>),
    {
        self.state
            .owner
            .with_deck(self.id, &mut |deck, out, pass| visit(deck, out, pass))
            .expect("deck");
    }

    fn wants_output(&mut self) -> bool {
        let mut wants = false;
        self.visit(|deck, _, _| wants = deck.wants_output());
        wants
    }
}

impl HostedIdle<Queue<TestPools>> {
    fn append(&mut self) -> TrackId {
        let id = TrackId::allocate();
        self.command(QueueCommand::Append {
            position: Position::ZERO,
            id,
            source: TrackSource::Uri(
                self.source
                    .path()
                    .join("wake.wav")
                    .to_string_lossy()
                    .into_owned(),
            ),
        });
        id
    }

    fn command(&mut self, command: QueueCommand<TestPools>) {
        let mut command = Some(command);
        let mut ticket = None;
        self.visit(|deck, _, _| {
            ticket = Some(
                deck.control()
                    .post(command.take().expect("one command"))
                    .expect("post queue command"),
            );
        });
        self.visit(|deck, out, pass| deck.drain(pass, out));
        let Ok(answer) = ticket
            .expect("queue ticket")
            .wait_until(kithara_platform::time::Instant::now() + Duration::from_secs(1))
        else {
            panic!("queue command was not answered");
        };
        answer.expect("queue command");
    }

    fn current(&mut self, id: TrackId) -> bool {
        let mut current = false;
        self.visit(|deck, _, _| {
            current = deck.control().current().is_some_and(|entry| entry.id == id);
        });
        current
    }

    fn queue(autoplay: bool) -> Self {
        Self::queue_with_load_cap(autoplay, 3)
    }

    fn queue_with_load_cap(autoplay: bool, max_concurrent_loads: usize) -> Self {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        Self::new(Queue::new(
            QueueConfig::builder()
                .prep(
                    ResourcePrep::builder()
                        .worker(worker)
                        .block_on_underrun(true)
                        .build(),
                )
                .max_concurrent_loads(
                    NonZeroUsize::new(max_concurrent_loads).expect("non-zero cap"),
                )
                .should_autoplay(autoplay)
                .preload_lead(Duration::ZERO)
                .action_at_item_end(ActionAtItemEnd::None)
                .build(),
        ))
    }

    fn track_status(&mut self, id: TrackId) -> Option<QueueTrackStatus> {
        let mut status = None;
        self.visit(|deck, _, _| {
            status = deck.control().track(id).map(|entry| entry.status);
        });
        status
    }
}

#[kithara::test(tokio)]
#[case::append(false)]
#[case::set_tracks(true)]
async fn autoplay_items_wake_a_suspended_host(#[case] replace: bool) {
    let owner = OffThread::spawn("idle-autoplay", || Ok::<_, ()>(HostedIdle::queue(true)))
        .await
        .expect("owner");
    owner
        .call(move |session| {
            session.suspend();
            if replace {
                session.command(QueueCommand::SetTracks(vec![TrackSource::Uri(
                    session
                        .source
                        .path()
                        .join("wake.wav")
                        .to_string_lossy()
                        .into_owned(),
                )]));
            } else {
                session.append();
            }
            session.assert_woken();
            session.audible();
        })
        .await;
    owner.close().await;
}

#[kithara::test(tokio)]
#[case::select(false)]
#[case::play(true)]
async fn an_unloaded_queue_target_wakes_a_suspended_host(#[case] play: bool) {
    let owner = OffThread::spawn("idle-target", || {
        Ok::<_, ()>(HostedIdle::queue_with_load_cap(false, 1))
    })
    .await
    .expect("owner");
    owner
        .call(move |session| {
            let first = session.append();
            wait_until_blocking(Duration::from_secs(2), "initial paused item", || {
                session.step();
                session.current(first)
            })
            .expect("first item");
            let parked = session.append();
            let next = session.append();
            if play {
                session.command(QueueCommand::Select {
                    id: next,
                    transition: Transition::None,
                });
                wait_until_blocking(Duration::from_secs(2), "selected paused item", || {
                    session.step();
                    session.current(next)
                })
                .expect("selected paused item");
            } else {
                assert_eq!(session.track_status(next), Some(QueueTrackStatus::Pending));
            }
            session.settle_idle();
            assert!(!session.wants_output());
            if !play {
                assert_eq!(session.track_status(parked), Some(QueueTrackStatus::Loaded));
                assert_eq!(session.track_status(next), Some(QueueTrackStatus::Pending));
            }
            session.suspend();
            session.assert_stays_suspended();
            session.command(if play {
                QueueCommand::Play { at: When::Next }
            } else {
                QueueCommand::Select {
                    id: next,
                    transition: Transition::None,
                }
            });
            if !play {
                assert_eq!(
                    session
                        .state
                        .channel
                        .as_mut()
                        .expect("channel")
                        .publish()
                        .expect("publication"),
                    0,
                    "Select of an unloaded track stages no channel batch before Load settles"
                );
            }
            session.assert_woken();
            if play {
                session.audible();
            } else {
                wait_until_blocking(Duration::from_secs(2), "selected item", || {
                    session.step();
                    session.current(next)
                })
                .expect("selection");
            }
        })
        .await;
    owner.close().await;
}

#[kithara::test(tokio)]
async fn a_paused_multi_track_queue_with_settled_parked_tracks_suspends() {
    let owner = OffThread::spawn("idle-parked-queue", || {
        Ok::<_, ()>(HostedIdle::queue(false))
    })
    .await
    .expect("owner");
    owner
        .call(move |session| {
            let first = session.append();
            let second = session.append();
            wait_until_blocking(Duration::from_secs(2), "initial paused item", || {
                session.step();
                session.current(first)
            })
            .expect("first item");
            session.settle_idle();
            assert_eq!(
                session.track_status(first),
                Some(QueueTrackStatus::Consumed)
            );
            assert_eq!(session.track_status(second), Some(QueueTrackStatus::Loaded));
            assert!(!session.wants_output());
            session.suspend();
            session.assert_stays_suspended();
        })
        .await;
    owner.close().await;
}

struct ReceiptStagerDeck {
    worker: PlayWorker<TestPools>,
    restaged: bool,
}

impl HostedDeck<TestPools> for ReceiptStagerDeck {
    fn close(&mut self, _out: &mut Outbox<'_>) -> Result<(), PlayError> {
        Ok(())
    }

    fn drain(&mut self, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn hold(&mut self, _waker: std::task::Waker) {}

    fn mixer_config(&self) -> DeckMixerConfig {
        DeckMixerConfig::default()
    }

    fn release(&mut self) {}

    fn settle(&mut self, receipt: TrackReceipt<'_>, _pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        if matches!(receipt, TrackReceipt::Deck { .. }) && !self.restaged {
            self.restaged = true;
            out.mix(When::Next, DeckMixSettingsChange::Muted(true))
                .expect("receipt-triggered mix batch");
        }
    }

    fn take_fx(&mut self) -> Vec<Box<dyn kithara_effects::DeckEffect>> {
        Vec::new()
    }

    fn tick(&mut self, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn wants_output(&self) -> bool {
        false
    }

    fn worker(&self) -> Option<&PlayWorker<TestPools>> {
        Some(&self.worker)
    }
}

#[kithara::test(tokio)]
async fn receipt_staged_batch_is_published_before_idle_sync() {
    let owner = OffThread::spawn("idle-receipt-stage", || {
        Ok::<_, ()>(HostedIdle::new(ReceiptStagerDeck {
            worker: PlayWorker::new(PlayWorkerConfig::builder(pools()).build()),
            restaged: false,
        }))
    })
    .await
    .expect("owner");
    owner
        .call(|session| {
            session.visit(|_, out, _| {
                out.mix(When::Next, DeckMixSettingsChange::Muted(false))
                    .expect("initial mix batch");
            });
            session.pass();
            let mut output = [0.0; 1_024];
            session
                .state
                .owner
                .render_offline(session.frame, 512, &mut output)
                .expect("render");
            idle(&mut *session.state).expect("stop route");
            session.state.output_phase = OutputPhase::Suspended;
            session.state.stream_activity = super::StreamActivity::default();
            session.state.publish_root();
            session.state.owner.pass();
            assert_eq!(
                session
                    .state
                    .channel
                    .as_mut()
                    .expect("channel")
                    .publish()
                    .expect("publication"),
                0,
                "pass must publish receipt-staged batches before evaluating idle sync"
            );
            assert_eq!(session.state.output_phase, OutputPhase::Running);
            assert!(session.state.stream.is_some());
        })
        .await;
    owner.close().await;
}

struct TrackDeck {
    track: PlayerImpl,
    prep: ResourcePrep<TestPools>,
}

impl TrackDeck {
    fn new() -> Self {
        Self {
            track: PlayerImpl::new(
                PlayerConfig::builder()
                    .item(TrackId::allocate())
                    .slot(Slot::new(0))
                    .settings(kithara_play::TrackSettings::default())
                    .build(),
            )
            .expect("track"),
            prep: ResourcePrep::builder()
                .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
                .block_on_underrun(true)
                .build(),
        }
    }
}

impl HostedDeck<TestPools> for TrackDeck {
    fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError> {
        self.track.apply(TrackCommand::Release, out).map(|_| ())
    }

    fn drain(&mut self, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn hold(&mut self, _waker: std::task::Waker) {}

    fn mixer_config(&self) -> DeckMixerConfig {
        DeckMixerConfig::default()
    }

    fn release(&mut self) {}

    fn resource_prep(&self) -> Option<&ResourcePrep<TestPools>> {
        Some(&self.prep)
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, _pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        self.track.settle(receipt, out);
    }

    fn take_fx(&mut self) -> Vec<Box<dyn kithara_effects::DeckEffect>> {
        Vec::new()
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        self.track.tick(pass.now, out);
    }

    fn worker(&self) -> Option<&PlayWorker<TestPools>> {
        Some(&self.prep.worker)
    }

    delegate::delegate! {
        to self.track {
            fn wants_output(&self) -> bool;
        }
    }
}

impl HostedIdle<TrackDeck> {
    fn command(&mut self, command: TrackCommand) {
        let mut command = Some(command);
        self.visit(|deck, out, _| {
            deck.track
                .apply(command.take().expect("one command"), out)
                .expect("track command");
        });
    }

    fn load(&mut self) {
        let path = self.source.path().join("wake.wav");
        self.visit(|deck, out, pass| {
            let config = ResourceConfig::<TestPools>::for_src(ResourceSrc::Path(path.clone()))
                .store(kithara_assets::AssetStore::builder(pools()).build())
                .build();
            let (_, load) = deck
                .prep
                .prepare(
                    config,
                    pass.output,
                    Box::new(AudioObserverSlot::default().relay()),
                )
                .expect("resource");
            deck.track
                .apply(
                    TrackCommand::Load {
                        item: load,
                        position: Position::ZERO,
                    },
                    out,
                )
                .expect("load");
        });
    }

    fn snapshot(&mut self) -> TrackSnapshot {
        let mut snapshot = None;
        self.visit(|deck, _, _| snapshot = Some(deck.track.snapshot()));
        snapshot.expect("snapshot")
    }

    fn until_status<F>(&mut self, predicate: F)
    where
        F: Fn(TrackStatus) -> bool,
    {
        let settled = wait_until_blocking(Duration::from_secs(2), "track status", || {
            self.step();
            predicate(self.snapshot().status)
        });
        assert!(
            settled.is_ok(),
            "track settles: {settled:?}; {:?}",
            self.snapshot()
        );
    }
}

#[derive(Clone, Copy)]
enum WakeTrack {
    Ended,
    PausedResume,
    Unready,
}

#[kithara::test(tokio)]
#[case::ended(WakeTrack::Ended)]
#[case::paused_resume(WakeTrack::PausedResume)]
#[case::unready(WakeTrack::Unready)]
async fn track_play_wakes_a_suspended_host(#[case] from: WakeTrack) {
    let owner = OffThread::spawn("idle-track", || {
        Ok::<_, ()>(HostedIdle::new(TrackDeck::new()))
    })
    .await
    .expect("owner");
    owner
        .call(move |session| {
            if matches!(from, WakeTrack::Unready) {
                session.suspend();
                session.load();
                assert!(!session.snapshot().attached);
            } else {
                session.load();
                session.command(TrackCommand::Play { at: When::Next });
                session.audible();
                assert!(
                    matches!(session.snapshot().status, TrackStatus::Playing { .. }),
                    "the fixture must still be playing before pause/end"
                );
                if matches!(from, WakeTrack::Ended) {
                    session.until_status(|status| matches!(status, TrackStatus::Ended { .. }));
                } else {
                    let at =
                        session.state.owner.clock().expect("clock").now + FrameCount::new(8_192);
                    session.command(TrackCommand::SetSpeed {
                        speed: kithara_sync::SpeedCurve::Constant(1.25),
                        at: When::At(at),
                    });
                    session.command(TrackCommand::Pause { at: When::Next });
                    session.until_status(|status| matches!(status, TrackStatus::Paused { .. }));
                    session.visit(|deck, _, _| {
                        assert!(
                            deck.track.prepared_speed().is_none(),
                            "paused future command prevents reusing the entry law"
                        );
                    });
                }
                session.visit(|deck, _, _| {
                    assert!(!deck.track.wants_output(), "settled track releases output");
                });
                session.suspend();
            }
            session.command(TrackCommand::Play { at: When::Next });
            if matches!(from, WakeTrack::Unready) {
                assert_eq!(
                    session
                        .state
                        .channel
                        .as_mut()
                        .expect("channel")
                        .publish()
                        .expect("publication"),
                    0,
                    "Play only uses its lane"
                );
            }
            session.assert_woken();
            session.audible();
        })
        .await;
    owner.close().await;
}
