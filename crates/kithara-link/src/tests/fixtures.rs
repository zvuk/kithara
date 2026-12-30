use std::{
    collections::VecDeque,
    num::{NonZeroU16, NonZeroU32},
    sync::{Arc, Mutex},
    task::Waker,
};

use kithara_assets::AssetStore;
use kithara_audio::AudioObserverSlot;
use kithara_beat::{BeatGridModel, BeatGridState, GridBeat, RawBeatGrid};
use kithara_command::{
    Batch, ChannelConfig, Inbox, Outcome, Rejection, Sender, Seq, When, channel,
};
use kithara_decode::TrackMetadata;
use kithara_events::TrackId;
use kithara_play::{
    Bound, DeckMixSettings, DeckPass, HostedDeck, Outbox, OutputSnapshot, PlayError, PlayWorker,
    Player, Position, ResourceConfig, ResourceLoad, ResourceSrc, Settled, Track, TrackClock,
    TrackCommand, TrackReceipt, TrackSettings, TrackSettingsChange, TrackSnapshot, TrackStatus,
    WarpControls, mock::DeckRig,
};
use kithara_render::{
    LaneFrame,
    bridge::{DeckPart, DeckProtocol, DeckSnapshot, Slot, SlotMark},
    rt::DeckMixerConfig,
};
use kithara_signal::{FrameCount, SegmentId, SessionEpoch, SessionFrame};
use kithara_sync::{Meter, SessionBeat, SpeedCurve};
use kithara_test_utils::bufpool::{TestPools, pools};
use num_traits::AsPrimitive;

use crate::{
    GridAnswer, LinkConfig, Linked, LinkedConfig, LinkedPlayer, SyncStatus, TempoStep,
    TempoTrajectory,
};

pub(super) type Deck = Linked<ScriptedTrack>;

pub(super) fn rate(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).expect("nonzero test rate")
}

pub(super) fn position(frames: u32) -> Position {
    Position::from_secs_f64(f64::from(frames) / 48_000.0)
}

pub(super) fn trajectory(bpm: f64, meter: u16) -> TempoTrajectory {
    TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::default(),
            tempo: kithara_host::api::Tempo::new(bpm).expect("test tempo"),
        },
        NonZeroU16::new(meter).expect("test meter"),
        rate(48_000),
    )
}

pub(super) fn grid(
    beat_frames: u32,
    first: u32,
    meter: Option<(u16, i64)>,
    covered: u32,
) -> BeatGridModel {
    let beats: Vec<_> = (0..=(covered - first) / beat_frames)
        .map(|ordinal| GridBeat {
            at: f64::from(first + ordinal * beat_frames) / 48_000.0,
            ordinal: i64::from(ordinal),
        })
        .collect();
    let meter = meter.map(|(count, origin)| Meter {
        beats_per_bar: NonZeroU16::new(count).expect("test meter"),
        origin_beat_ordinal: origin,
    });
    BeatGridModel::try_from(RawBeatGrid {
        state: BeatGridState::Final,
        duration: Some(f64::from(covered.max(480_000)) / 48_000.0),
        meter,
        model_id: "link-contract".into(),
        beats,
        bpm: 60.0 * 48_000.0 / f64::from(beat_frames),
        schema_version: kithara_beat::SCHEMA_VERSION,
        revision: 0,
    })
    .expect("consistent test grid")
}

pub(super) fn resource() -> ResourceLoad {
    kithara_play::ResourcePrep::builder()
        .worker(PlayWorker::new(
            kithara_play::PlayWorkerConfig::builder(pools()).build(),
        ))
        .build()
        .prepare(
            ResourceConfig::<TestPools>::for_src(
                ResourceSrc::parse("https://example.com/track.mp3").expect("test source"),
            )
            .store(AssetStore::builder(pools()).build())
            .build(),
            &kithara_play::mock::output(None).get(),
            Box::new(AudioObserverSlot::default().relay()),
        )
        .expect("prepared source load")
        .1
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Command {
    Load(Position),
    Play(When<SessionFrame>),
    Pause(When<SessionFrame>),
    Fade(When<SessionFrame>),
    Seek(Position),
    Jump(Position, SessionFrame),
    Speed(SpeedCurve, When<SessionFrame>),
    ConfigureSpeed(f32, When<SessionFrame>),
    Rate(NonZeroU32),
    Release,
}

pub(super) struct Script {
    pub snapshot: TrackSnapshot,
    pub sent: Vec<(Seq, Command)>,
    pub reject: Option<PlayError>,
    /// The dropout clock the track accepted; kept apart from `sent` because
    /// SYNC reconciles it on every pass.
    pub clock: TrackClock,
    pub clock_refusal: Option<PlayError>,
    pending: Vec<(Seq, Vec<Command>, bool, SlotMark)>,
    pub(super) speeds: VecDeque<Settled<LaneFrame>>,
    pub(super) on_seek_poll: Option<Settled<LaneFrame>>,
    verdicts: Vec<(Seq, bool)>,
}

#[derive(Clone)]
pub(super) struct Control(Arc<Mutex<Script>>);

impl Control {
    pub(super) fn clear(&self) {
        self.edit(|script| script.sent.clear());
    }

    pub(super) fn commands(&self) -> Vec<(Seq, Command)> {
        self.edit(|script| script.sent.clone())
    }

    pub(super) fn edit<R>(&self, edit: impl FnOnce(&mut Script) -> R) -> R {
        edit(&mut self.0.lock().expect("script lock"))
    }
}

pub(super) struct Sequence {
    sender: Sender<DeckProtocol>,
    inbox: Inbox<DeckProtocol>,
}

impl Sequence {
    pub(super) fn revisions() -> [(SessionEpoch, Seq); 2] {
        let mut roots = Self::new();
        std::array::from_fn(|_| (SessionEpoch::new(1), roots.next()))
    }

    pub(super) fn new() -> Self {
        let (sender, inbox) = channel(ChannelConfig::builder().build());
        Self { sender, inbox }
    }

    pub(super) fn next(&mut self) -> Seq {
        let seq = self
            .sender
            .send(
                When::Next,
                Batch {
                    basis: Vec::new(),
                    commands: Vec::new(),
                },
            )
            .expect("sequence channel has room");
        self.inbox.drain();
        self.inbox
            .next_due(SessionFrame::new(0), 1)
            .expect("sent sequence")
            .apply(());
        let _ = self.sender.receipts().next();
        seq
    }
}

pub(super) struct ScriptedTrack {
    control: Control,
    sequence: Sequence,
    lane_commands: Vec<(Seq, SpeedCurve, When<SessionFrame>)>,
}

impl ScriptedTrack {
    fn prepare_source(&mut self, sent: Option<Seq>) {
        self.lane_commands.retain(|(seq, _, _)| Some(*seq) == sent);
        self.control.edit(|script| {
            for (seq, commands, current, _) in &mut script.pending {
                if commands
                    .iter()
                    .any(|command| matches!(command, Command::Play(_)))
                    || (Some(*seq) != sent
                        && commands
                            .iter()
                            .any(|command| matches!(command, Command::Seek(_))))
                {
                    *current = false;
                }
            }
            script.snapshot.pending_lane = true;
        });
    }

    fn send(&mut self, commands: Vec<Command>) -> Result<Option<Seq>, PlayError> {
        let curves: Vec<_> = commands
            .iter()
            .filter_map(|command| match command {
                Command::Speed(curve, at) => Some((curve.clone(), *at)),
                _ => None,
            })
            .collect();
        let sent = self.control.edit(|script| {
            if let Some(error) = script.reject.take() {
                return Err(error);
            }
            let seq = self.sequence.next();
            script
                .sent
                .extend(commands.iter().cloned().map(|command| (seq, command)));
            // The scripted lane starts at the session origin before its first mark.
            let mark = script.snapshot.mark.unwrap_or(SlotMark {
                session: SessionFrame::new(0),
                lane: LaneFrame {
                    segment: SegmentId::FIRST,
                    frame: 0,
                },
                position: Position::ZERO,
            });
            script.pending.push((seq, commands, true, mark));
            Ok(Some(seq))
        })?;
        if let Some(seq) = sent {
            self.lane_commands
                .extend(curves.into_iter().map(|(curve, at)| (seq, curve, at)));
        }
        Ok(sent)
    }
}

impl Player for ScriptedTrack {
    type Command = TrackCommand;
    type Snapshot = TrackSnapshot;

    fn apply(
        &mut self,
        command: Self::Command,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let held_speed = match &command {
            TrackCommand::Seek { .. }
                if !matches!(self.snapshot().status, TrackStatus::Playing { .. }) =>
            {
                Some(SpeedCurve::Constant(self.projected().speed()))
            }
            _ => None,
        };
        let command = match command {
            TrackCommand::Align { to, speed, at } => {
                return self.send(vec![
                    Command::Speed(speed, When::At(at)),
                    Command::Jump(to, at),
                ]);
            }
            TrackCommand::Load { position, .. } => Command::Load(position),
            TrackCommand::Play { at } => Command::Play(at),
            TrackCommand::PlayAfter { .. } => Command::Play(When::Deferred),
            TrackCommand::Pause { at } => Command::Pause(at),
            TrackCommand::Fade { at, dir, .. }
                if dir == kithara_play::FadeDir::In
                    && self.snapshot().pending_playing == Some(false) =>
            {
                Command::Play(at)
            }
            TrackCommand::Fade { at, .. } => Command::Fade(at),
            TrackCommand::Seek { to } => Command::Seek(to),
            TrackCommand::Jump { to, at } => Command::Jump(to, at),
            TrackCommand::SetSpeed { speed, at } => Command::Speed(speed, at),
            TrackCommand::ProposeSpeed {
                speed,
                at,
                participant,
            } => {
                let Sequence { sender, inbox } = &mut self.sequence;
                let batch = Batch {
                    basis: Vec::new(),
                    commands: Vec::new(),
                };
                let seq = sender
                    .propose(at, batch, participant)
                    .expect("tempo proposal");
                assert!(inbox.prepare_timed(SessionFrame::new(0), |_| Ok(())));
                let command = Command::Speed(speed, When::At(at));
                self.control.edit(|script| {
                    let mark = script.snapshot.mark.expect("sounding mark");
                    script.sent.push((seq, command.clone()));
                    script.pending.push((seq, vec![command], true, mark));
                });
                return Ok(Some(seq));
            }
            TrackCommand::Configure(TrackSettingsChange::Speed(speed), at) => {
                Command::ConfigureSpeed(speed, at)
            }
            TrackCommand::Configure(_, _) => {
                panic!("unexpected settings in synchronization fixture")
            }
            TrackCommand::SetHostRate { rate } => Command::Rate(rate),
            TrackCommand::Release => Command::Release,
            TrackCommand::Clock(clock) => {
                return self.control.edit(|script| {
                    if let Some(error) = script.clock_refusal.take() {
                        return Err(error);
                    }
                    script.clock = clock;
                    Ok(None)
                });
            }
            TrackCommand::Supersede
            | TrackCommand::AdmitSpeed { .. }
            | TrackCommand::GainProgram(_)
            | TrackCommand::Seat { .. } => {
                panic!("unexpected command in synchronization fixture")
            }
        };
        let load = matches!(command, Command::Load(_));
        let sent = self.send(vec![command.clone()])?;
        if out.is_grouped() && matches!(command, Command::Fade(_) | Command::Play(_)) {
            return Ok(None);
        }
        if load {
            self.control.edit(|script| {
                script.pending.retain(|(seq, _, _, _)| Some(*seq) == sent);
                script.snapshot.status = TrackStatus::Loading;
                if let Command::Load(position) = command {
                    script.snapshot.position = position;
                }
            });
        } else if let (Some(seq), Some(speed)) = (sent, held_speed) {
            self.lane_commands.push((seq, speed, When::Next));
            self.prepare_source(sent);
        }
        Ok(sent)
    }

    fn entry(&self, bound: Bound) -> Option<SessionFrame> {
        let track = self.snapshot();
        if track.pending_lane
            && matches!(
                track.status,
                TrackStatus::Loaded | TrackStatus::Paused { .. }
            )
        {
            return None;
        }
        let (Bound::AtOrAfter(frame) | Bound::AtOrBefore(frame)) = bound;
        Some(frame)
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, _out: &mut Outbox<'_>) -> Settled {
        let TrackReceipt::Deck { seq, outcome, .. } = receipt else {
            return Settled::Pending;
        };
        let settled = self.control.edit(|script| {
            let Some(index) = script
                .pending
                .iter()
                .position(|(pending, _, _, _)| *pending == seq)
            else {
                return Settled::Pending;
            };
            let (_, commands, current, mark) = script.pending.remove(index);
            if !current {
                return Settled::Rejected {
                    seq,
                    reason: Rejection::Stale,
                };
            }
            let lane = commands.iter().any(|command| {
                matches!(
                    command,
                    Command::Speed(..)
                        | Command::Seek(_)
                        | Command::Jump(..)
                        | Command::ConfigureSpeed(..)
                        | Command::Rate(_)
                )
            });
            let timed = commands.iter().any(|command| {
                matches!(
                    command,
                    Command::Speed(_, When::At(_))
                        | Command::Jump(..)
                        | Command::ConfigureSpeed(_, When::At(_))
                )
            });
            let settled = match outcome {
                Outcome::Applied { at, .. } => {
                    for command in commands {
                        match command {
                            Command::Load(position)
                            | Command::Seek(position)
                            | Command::Jump(position, _) => {
                                script.snapshot.position = position;
                                if matches!(
                                    script.snapshot.status,
                                    TrackStatus::Loading | TrackStatus::Ended { .. }
                                ) {
                                    script.snapshot.status = TrackStatus::Loaded;
                                }
                            }
                            Command::Play(_) => {
                                script.snapshot.status = TrackStatus::Playing { since: *at }
                            }
                            Command::Pause(_) => {
                                script.snapshot.status = TrackStatus::Paused {
                                    at: script.snapshot.position,
                                }
                            }
                            Command::Speed(curve, _) => {
                                script.snapshot.speed = match curve {
                                    SpeedCurve::Constant(value) => value,
                                    SpeedCurve::Steps(steps) => {
                                        steps.last().expect("nonempty speed curve").1
                                    }
                                    SpeedCurve::Approach(curve) => curve.target().as_(),
                                    SpeedCurve::ApproachSteps(steps) => steps
                                        .last()
                                        .expect("nonempty approach steps")
                                        .1
                                        .target()
                                        .as_(),
                                    SpeedCurve::Ramp { .. } => panic!("unexpected speed curve"),
                                }
                            }
                            Command::ConfigureSpeed(value, _) => script.snapshot.speed = value,
                            Command::Release => script.snapshot.status = TrackStatus::Released,
                            Command::Rate(_) | Command::Fade(_) => {}
                        }
                    }
                    script.snapshot.pending_lane = false;
                    Settled::Applied { seq, at: *at }
                }
                Outcome::Rejected(reason) => Settled::Rejected {
                    seq,
                    reason: match reason {
                        Rejection::Late => Rejection::Late,
                        Rejection::Stale => Rejection::Stale,
                        Rejection::Aborted => Rejection::Aborted,
                        Rejection::Unanswered => Rejection::Unanswered,
                        Rejection::Refused(_) => Rejection::Refused(PlayError::Full("lane")),
                    },
                },
            };
            if lane {
                script
                    .verdicts
                    .push((seq, matches!(settled, Settled::Applied { .. })));
                script.speeds.push_back(match &settled {
                    Settled::Applied { seq, at } => Settled::Applied {
                        seq: *seq,
                        at: if timed {
                            mark.lane_at(*at).expect("actual lane frame")
                        } else {
                            LaneFrame {
                                segment: SegmentId::FIRST,
                                frame: 0,
                            }
                        },
                    },
                    Settled::Rejected { seq, reason } => Settled::Rejected {
                        seq: *seq,
                        reason: reason.clone(),
                    },
                    Settled::Pending => Settled::Pending,
                });
            }
            settled
        });
        if matches!(settled, Settled::Rejected { .. }) {
            self.lane_commands.retain(|(named, _, _)| *named != seq);
        }
        settled
    }

    fn snapshot(&self) -> Self::Snapshot {
        self.control.edit(|script| {
            let mut snapshot = script.snapshot.clone();
            snapshot.pending_playing = script
                .pending
                .iter()
                .rev()
                .filter(|(_, _, current, _)| *current)
                .find_map(|(_, commands, _, _)| match commands.as_slice() {
                    [Command::Play(_)] => Some(true),
                    [Command::Pause(_)] => Some(false),
                    _ => None,
                });
            snapshot
        })
    }

    fn tick(&mut self, _now: SessionFrame, _out: &mut Outbox<'_>) {}
}

impl Track for ScriptedTrack {
    fn admit(
        &mut self,
        _change: TrackSettingsChange,
        _at: When<SessionFrame>,
        _out: &Outbox<'_>,
    ) -> Result<Option<usize>, PlayError> {
        Ok(Some(0))
    }

    fn cue(
        &mut self,
        position: Position,
        speed: SpeedCurve,
        _out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let sent = self.send(vec![
            Command::Speed(speed, When::Next),
            Command::Seek(position),
        ])?;
        self.prepare_source(sent);
        Ok(sent)
    }

    fn finish_group(&mut self, _result: Result<Seq, &mut Vec<DeckPart>>) {}

    fn lane_receipt(&mut self) -> Option<Settled<LaneFrame>> {
        self.control.edit(|script| script.speeds.pop_front())
    }

    fn planned(
        &self,
        at: SessionFrame,
        sample_rate: NonZeroU32,
    ) -> Result<(Position, f64), PlayError> {
        let track = self.snapshot();
        if !track.attached {
            return Err(PlayError::NotReady);
        }
        let TrackStatus::Playing { since } = track.status else {
            return Ok((track.position, f64::from(track.speed)));
        };
        let frames = at.frames_since(since).ok_or(PlayError::Late)?;
        let frames: f64 = frames.as_();
        let elapsed =
            Position::from_secs_f64(frames * f64::from(track.speed) / f64::from(sample_rate.get()));
        Ok((track.position + elapsed, f64::from(track.speed)))
    }

    fn planned_end(&self, _rate: NonZeroU32) -> Result<Option<SessionFrame>, PlayError> {
        Ok(None)
    }

    fn planned_law(&self, _at: SessionFrame) -> Result<SpeedCurve, PlayError> {
        Ok(SpeedCurve::Constant(self.snapshot().speed))
    }

    fn prepare_entry(
        &mut self,
        at: SessionFrame,
        _out: &mut Outbox<'_>,
    ) -> Result<bool, PlayError> {
        Ok(self.entry(Bound::AtOrAfter(at)).is_some())
    }

    fn prepared_speed(&self) -> Option<&SpeedCurve> {
        self.lane_commands
            .last()
            .and_then(|(_, curve, at)| (*at == When::Next).then_some(curve))
    }

    fn projected(&self) -> TrackSettings {
        self.control.edit(|script| {
            let speed = script
                .pending
                .iter()
                .rev()
                .filter(|(_, _, current, _)| *current)
                .flat_map(|(_, commands, _, _)| commands.iter().rev())
                .find_map(|command| match command {
                    Command::Speed(SpeedCurve::Constant(speed), _)
                    | Command::ConfigureSpeed(speed, _) => Some(*speed),
                    Command::Speed(SpeedCurve::Steps(steps), _) => {
                        Some(steps.last().expect("nonempty speed curve").1)
                    }
                    Command::Speed(SpeedCurve::Approach(curve), _) => Some(curve.target().as_()),
                    Command::Speed(SpeedCurve::ApproachSteps(steps), _) => Some(
                        steps
                            .last()
                            .expect("nonempty approach steps")
                            .1
                            .target()
                            .as_(),
                    ),
                    _ => None,
                })
                .unwrap_or(script.snapshot.speed);
            TrackSettings::builder().speed(speed).build()
        })
    }

    fn seek_applied(&mut self, seq: Seq) -> Option<bool> {
        self.control.edit(|script| {
            script.speeds.extend(script.on_seek_poll.take());
            if script
                .pending
                .iter()
                .any(|(pending, _, _, _)| *pending == seq)
            {
                return None;
            }
            Some(
                script
                    .verdicts
                    .iter()
                    .find(|(named, _)| *named == seq)
                    .is_some_and(|(_, applied)| *applied),
            )
        })
    }

    fn source_closed(&self) -> bool {
        true
    }

    fn source_request(&self) -> Option<Seq> {
        None
    }

    fn wants_output(&self) -> bool {
        let snapshot = self.snapshot();
        snapshot.pending_lane
            || matches!(
                snapshot.status,
                TrackStatus::Loading | TrackStatus::Playing { .. } | TrackStatus::Faded { .. }
            )
    }
}

impl HostedDeck<TestPools> for ScriptedTrack {
    fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError> {
        self.apply(TrackCommand::Release, out).map(|_| ())
    }

    fn drain(&mut self, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn hold(&mut self, _waker: Waker) {}

    fn mixer_config(&self) -> DeckMixerConfig {
        DeckMixerConfig::default()
    }

    fn release(&mut self) {}

    fn settle(&mut self, receipt: TrackReceipt<'_>, _pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        Player::settle(self, receipt, out);
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        Player::tick(self, pass.now, out);
    }

    fn wants_output(&self) -> bool {
        Track::wants_output(self)
    }

    fn worker(&self) -> Option<&PlayWorker<TestPools>> {
        None
    }
}

pub(super) struct Rig {
    pub queues: DeckRig<TestPools>,
    pub now: SessionFrame,
    pub delivery: FrameCount,
    pub deck_delivery: Option<FrameCount>,
    /// The accepted tempo map a pass lends the deck.
    pub planned: TempoTrajectory,
    pub revision: Option<(SessionEpoch, Seq)>,
    output: OutputSnapshot,
    pub(super) observation: DeckSnapshot,
}

impl Rig {
    pub(super) fn new(now: i64) -> Self {
        Self {
            queues: DeckRig::new(DeckMixerConfig::default()).expect("deck scope"),
            now: SessionFrame::new(now),
            delivery: FrameCount::new(128),
            deck_delivery: None,
            revision: None,
            planned: kithara_play::mock::planned_tempo(),
            output: kithara_play::mock::output(None).get(),
            observation: DeckSnapshot {
                epoch: Some(SessionEpoch::new(1)),
                ..DeckSnapshot::default()
            },
        }
    }

    pub(super) fn apply(&mut self, deck: &mut Deck, seq: Seq, frame: i64) -> Settled {
        self.settle(
            deck,
            seq,
            &Outcome::Applied {
                at: SessionFrame::new(frame),
                data: (),
            },
        )
    }

    pub(super) fn run<R>(&mut self, run: impl FnOnce(&mut Outbox<'_>) -> R) -> R {
        self.run_pass(|out, _pass| run(out))
    }

    pub(super) fn run_pass<R>(
        &mut self,
        run: impl FnOnce(&mut Outbox<'_>, DeckPass<'_>) -> R,
    ) -> R {
        let mut port = self
            .queues
            .ring
            .scope(self.queues.scope)
            .expect("live deck scope");
        let pass = DeckPass {
            mix: DeckMixSettings::default(),
            suspended: false,
            now: self.now,
            delivery: self.delivery,
            deck_delivery: self.deck_delivery.unwrap_or(self.delivery),
            output: &self.output,
            deck: &self.observation,
            tempo_revision: self.revision,
            planned_tempo: &self.planned,
        };
        run(
            &mut Outbox::new(&mut port, &mut self.queues.dispatcher).in_pass(pass),
            pass,
        )
    }

    pub(super) fn settle(
        &mut self,
        deck: &mut Deck,
        seq: Seq,
        outcome: &Outcome<DeckProtocol>,
    ) -> Settled {
        self.settle_parts(deck, seq, outcome, Vec::new())
    }

    pub(super) fn settle_parts(
        &mut self,
        deck: &mut Deck,
        seq: Seq,
        outcome: &Outcome<DeckProtocol>,
        commands: Vec<DeckPart>,
    ) -> Settled {
        let mut batch = Batch {
            basis: vec![(Slot::new(0), None)],
            commands,
        };
        self.run(|out| {
            Player::settle(
                deck,
                TrackReceipt::Deck {
                    seq,
                    outcome,
                    batch: &mut batch,
                },
                out,
            )
        })
    }
}

pub(super) fn ordinary() -> (ScriptedTrack, Control) {
    let control = Control(Arc::new(Mutex::new(Script {
        snapshot: TrackSnapshot {
            sync: None,
            consumed_epoch: Some(SessionEpoch::new(1)),
            segment: SegmentId::FIRST,
            controls: WarpControls::default(),
            output: kithara_play::SlotOutputSnapshot::default(),
            item: TrackId::allocate(),
            slot: Some(Slot::new(0)),
            status: TrackStatus::Loaded,
            speed: 1.0,
            position: Position::ZERO,
            duration: None,
            cached: Position::ZERO,
            abr: None,
            metadata: TrackMetadata::default(),
            mark: None,
            engine_latency: FrameCount::new(0),
            ring_depth: FrameCount::new(0),
            lane_room: 32,
            pending_lane: false,
            pending_playing: None,
            attached: true,
            declick: FrameCount::new(0),
        },
        sent: Vec::new(),
        reject: None,
        clock: TrackClock::Media,
        clock_refusal: None,
        pending: Vec::new(),
        speeds: VecDeque::new(),
        on_seek_poll: None,
        verdicts: Vec::new(),
    })));
    (
        ScriptedTrack {
            control: control.clone(),
            sequence: Sequence::new(),
            lane_commands: Vec::new(),
        },
        control,
    )
}

pub(super) fn deck(host: TempoTrajectory) -> (Deck, Control) {
    let (track, control) = ordinary();
    (
        Linked::new(
            LinkedConfig::builder()
                .inner(track)
                .settings(LinkConfig::default())
                .trajectory(host)
                .build(),
        ),
        control,
    )
}

pub(super) fn load(deck: &mut Deck, rig: &mut Rig, cue: u32) -> Seq {
    rig.run(|out| {
        deck.apply(
            TrackCommand::Load {
                item: resource(),
                position: position(cue),
            },
            out,
        )
    })
    .expect("load accepted")
    .expect("load sequence")
}

pub(super) fn observation(deck: &Deck) -> kithara_play::SyncObservation {
    let snapshot = deck.snapshot();
    let sync = snapshot.as_ref().sync.expect("linked observation");
    assert_eq!(sync.status, snapshot.sync);
    sync
}

pub(super) fn assert_scheduled(deck: &Deck, at: SessionFrame) {
    let sync = observation(deck);
    assert_eq!(sync.status, SyncStatus::Scheduled { at });
    assert_eq!(sync.accepted, None);
}

pub(super) fn answer(deck: &mut Deck, rig: &mut Rig, model: BeatGridModel) {
    let item = deck.snapshot().as_ref().item;
    rig.run(|out| {
        LinkedPlayer::grid(
            deck,
            GridAnswer {
                item,
                model: Ok(model),
            },
            out,
        );
    });
}

pub(super) fn loaded(model: BeatGridModel) -> (Deck, Control, Rig, Seq) {
    let (mut deck, control) = deck(trajectory(120.0, 4));
    let mut rig = Rig::new(0);
    let load = load(&mut deck, &mut rig, 0);
    rig.apply(&mut deck, load, 0);
    answer(&mut deck, &mut rig, model);
    control.clear();
    (deck, control, rig, load)
}

/// A session frame near the end of a grid covering 480 000 frames.
pub(super) const NEAR_THE_COVERED_END: u32 = 475_200;
/// The track frame a deck sounds on `NEAR_THE_COVERED_END` a third of a beat
/// behind the host.
pub(super) const A_THIRD_OF_A_BEAT_BEHIND: u32 = 467_200;

/// `model` as an answer a later revision can still extend.
pub(super) fn provisional(model: &BeatGridModel) -> BeatGridModel {
    let mut raw = model.as_raw().clone();
    raw.state = BeatGridState::Provisional;
    BeatGridModel::try_from(raw).expect("consistent grid")
}

/// A deck that loaded a track at 0 on `model` and turned SYNC on, silent.
pub(super) fn synced(model: BeatGridModel) -> (Deck, Control, Rig, Seq) {
    let (mut deck, control, mut rig, load) = loaded(model);
    let seq = rig
        .run(|out| LinkedPlayer::sync(&mut deck, true, out))
        .expect("sync accepted")
        .expect("speed sequence");
    rig.apply(&mut deck, seq, 0);
    control.clear();
    (deck, control, rig, load)
}

/// The deck sounds track frame `at` on session frame `now`.
pub(super) fn sound(control: &Control, rig: &mut Rig, now: u32, at: u32) {
    rig.now = SessionFrame::new(i64::from(now));
    control.edit(|script| {
        script.snapshot.status = TrackStatus::Playing { since: rig.now };
        script.snapshot.position = position(at);
        script.snapshot.mark = Some(SlotMark {
            session: rig.now,
            lane: LaneFrame {
                segment: SegmentId::FIRST,
                frame: u64::from(at),
            },
            position: position(at),
        });
    });
    control.clear();
}

pub(super) fn sounding() -> (Deck, Control, Rig, Seq) {
    let (deck, control, mut rig, load) = synced(grid(24_000, 0, Some((4, 0)), 960_000));
    sound(&control, &mut rig, 0, 0);
    (deck, control, rig, load)
}

/// The jumps the deck was sent.
pub(super) fn jumps(control: &Control) -> Vec<(Position, SessionFrame)> {
    control
        .commands()
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Jump(to, at) => Some((to, at)),
            _ => None,
        })
        .collect()
}

pub(super) fn consume(control: &Control, frame: u32) {
    control.edit(|script| {
        let mark = script
            .snapshot
            .mark
            .as_mut()
            .expect("sounding source has a consumed mark");
        mark.session = SessionFrame::new(i64::from(frame));
        mark.lane.frame = u64::from(frame);
        mark.position = position(frame);
    });
}

pub(super) fn consume_next(control: &Control) {
    control.edit(|script| {
        let mark = script.snapshot.mark.as_mut().expect("playback cursor");
        mark.session = mark.session + FrameCount::new(1);
        mark.lane.frame += 1;
        mark.position += position(1);
    });
}

/// The default plan horizon in fixture frames.
pub(super) fn horizon() -> u64 {
    u64::try_from(LinkConfig::default().horizon().as_nanos() * 48_000 / 1_000_000_000)
        .expect("fixture horizon")
}

pub(super) fn source_grid(model: &BeatGridModel) -> kithara_sync::SourceGrid {
    kithara_sync::SourceGrid::new(
        model.geometry(),
        NonZeroU32::new(48_000).expect("fixture rate"),
        None,
        false,
    )
    .expect("served source geometry")
}
