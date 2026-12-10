use std::{
    num::NonZeroU32,
    sync::{Arc, Mutex},
    task::Waker,
};

use kithara_command::{Rejection, Seq, When};
use kithara_host::{
    DeckId, HostCommand, HostOwner, HostSettingsChange, HostSettingsExec, HostSettled, PassClock,
    api::Tempo,
};
use kithara_play::{
    DeckPass, HostedDeck, Outbox, PlayError, PlayWorker, Player, SessionError,
    SessionTransportSnapshot, TrackCommand, TrackReceipt, TrackSnapshot,
};
use kithara_render::rt::DeckMixerConfig;
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame, TransportRevision};
use kithara_sync::{SessionAnchor, SessionBeat};
use kithara_test_utils::bufpool::TestPools;
use kithara_warp::{BeatGridRevision, BeatGridStamp};

use super::fixtures::{Control, Deck, Rig, Sequence, rate, trajectory};

/// The scripted pass clock at `now`, with the fixture's 128-frame leads.
fn fixture_clock(now: i64) -> PassClock {
    PassClock {
        now: SessionFrame::new(now),
        delivery: FrameCount::new(128),
        deck_delivery: FrameCount::new(128),
    }
}

use crate::{
    GridAnswer, LinkedDeck, LinkedHost, LinkedHostConfig, LinkedHostDeck, LinkedPlayer,
    LinkedSnapshot, TempoTrajectory,
};

pub(super) struct Observation {
    pub snapshot: LinkedSnapshot<TrackSnapshot>,
    pub trajectories: Vec<(SessionFrame, TempoTrajectory)>,
    planned: TempoTrajectory,
    commands: Vec<TrackCommand>,
}

#[derive(Clone)]
pub(super) struct Probe(Arc<Mutex<Observation>>);

impl Probe {
    pub(super) fn read<R>(&self, read: impl FnOnce(&mut Observation) -> R) -> R {
        read(&mut self.0.lock().expect("deck observation lock"))
    }

    pub(super) fn trajectory(&self) -> TempoTrajectory {
        self.read(|observation| observation.planned.clone())
    }

    pub(super) fn clear(&self) {
        self.read(|observation| observation.trajectories.clear());
    }

    pub(super) fn send(&self, command: TrackCommand) {
        self.read(|observation| observation.commands.push(command));
    }
}

struct ObservedDeck {
    inner: Deck,
    probe: Probe,
}

impl ObservedDeck {
    fn publish(&self) {
        self.probe
            .read(|observation| observation.snapshot = self.inner.snapshot());
    }
}

impl HostedDeck<TestPools> for ObservedDeck {
    fn accept_tempo(&mut self, trajectory: &TempoTrajectory) {
        self.probe
            .read(|observation| observation.planned.clone_from(trajectory));
        HostedDeck::accept_tempo(&mut self.inner, trajectory);
    }

    fn wants_output(&self) -> bool {
        HostedDeck::wants_output(&self.inner)
    }

    delegate::delegate! {
        to self.inner {
            fn tempo_bounds(&self, pass: DeckPass<'_>) -> kithara_play::TempoBounds;
            fn prepare_tempo(&mut self, proposal: &mut kithara_play::TempoProposal<'_>, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn worker(&self) -> Option<&PlayWorker<TestPools>>;
            fn mixer_config(&self) -> DeckMixerConfig;
            fn take_fx(&mut self) -> Vec<Box<dyn kithara_play::DeckEffect>>;
            fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn hold(&mut self, waker: Waker);
            fn release(&mut self);
        }
    }

    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        for command in self
            .probe
            .read(|observation| std::mem::take(&mut observation.commands))
        {
            self.inner.apply(command, out).expect("queued deck command");
        }
        self.inner.drain(pass, out);
        self.publish();
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::settle(&mut self.inner, receipt, pass, out);
        self.publish();
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::tick(&mut self.inner, pass, out);
        self.publish();
    }
}

impl LinkedDeck<TestPools> for ObservedDeck {
    fn sync(&mut self, on: bool, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        let sent = LinkedPlayer::sync(&mut self.inner, on, out);
        self.publish();
        sent
    }

    fn retime(
        &mut self,
        trajectory: &TempoTrajectory,
        frames: &[SessionFrame],
        out: &mut Outbox<'_>,
    ) {
        self.probe.read(|observation| {
            observation.planned.clone_from(trajectory);
            observation
                .trajectories
                .extend(frames.iter().map(|at| (*at, trajectory.clone())));
        });
        LinkedPlayer::retime(&mut self.inner, trajectory, frames, out);
        self.publish();
    }

    fn grid(&mut self, answer: GridAnswer, out: &mut Outbox<'_>) {
        LinkedPlayer::grid(&mut self.inner, answer, out);
        self.publish();
    }

    fn synced(&self) -> bool {
        LinkedPlayer::synced(&self.inner)
    }

    fn lead(&self, delivery: FrameCount) -> Option<FrameCount> {
        LinkedPlayer::lead(&self.inner, delivery)
    }

    fn lane_room(&self) -> usize {
        LinkedPlayer::lane_room(&self.inner)
    }

    fn scope_parts(&self) -> usize {
        LinkedPlayer::scope_parts(&self.inner)
    }

    fn realign(&mut self, trajectory: &TempoTrajectory, at: SessionFrame, out: &mut Outbox<'_>) {
        self.probe.read(|observation| {
            observation.planned.clone_from(trajectory);
            observation.trajectories.push((at, trajectory.clone()));
        });
        LinkedPlayer::realign(&mut self.inner, trajectory, at, out);
        self.publish();
    }
}

pub(super) struct HostScript {
    pub clock: Option<PassClock>,
    /// The accepted tempo map the scripted Host lends its decks: an accepted
    /// timed tempo puts its step on it, an accepted tempo without a pass clock
    /// sets its first tempo, and a new axis starts it from the axis anchor.
    pub planned: TempoTrajectory,
    pub transport: Option<SessionTransportSnapshot>,
    pub room: usize,
    pub reject: Option<PlayError>,
    pub sent: Vec<(Seq, Tempo, When<SessionFrame>)>,
    pub answers: Vec<HostSettled>,
    pub continuous_output: bool,
}

#[derive(Clone)]
pub(super) struct HostControl(Arc<Mutex<HostScript>>);

impl HostControl {
    pub(super) fn edit<R>(&self, edit: impl FnOnce(&mut HostScript) -> R) -> R {
        edit(&mut self.0.lock().expect("Host script lock"))
    }

    pub(super) fn at(&self, now: i64) {
        self.edit(|script| script.clock = Some(fixture_clock(now)));
    }

    pub(super) fn axis(&self, epoch: u64, frame: i64, beat: f64, bpm: f64, sample_rate: u32) {
        let position = SessionBeat::new(beat).expect("axis beat");
        let tempo = Tempo::new(bpm).expect("axis tempo");
        let anchor = SessionAnchor::new(
            SessionFrame::new(frame),
            position,
            bpm / 60.0,
            rate(sample_rate),
        )
        .expect("axis anchor");
        self.edit(|script| {
            if script
                .transport
                .is_none_or(|transport| transport.session_epoch() != SessionEpoch::new(epoch))
            {
                script.planned.reaxis_observed(anchor);
            }
            script.transport = Some(SessionTransportSnapshot::new(
                position,
                tempo,
                TransportRevision::first(),
                anchor,
                BeatGridStamp::new(
                    DeckId::allocate().expect("axis identity"),
                    BeatGridRevision::first(),
                ),
                SessionEpoch::new(epoch),
            ));
        });
        self.at(frame);
    }

    /// Takes the step on `frame` off the accepted map, as the Host does for a
    /// tempo it refuses.
    pub(super) fn unplan(&self, frame: i64) {
        self.edit(|script| script.planned.withdraw(SessionFrame::new(frame)));
    }

    pub(super) fn answer(
        &self,
        seq: Seq,
        bpm: f64,
        outcome: Result<SessionFrame, Rejection<PlayError>>,
    ) {
        self.edit(|script| {
            script.answers.push(HostSettled::Settings {
                seq,
                change: HostSettingsChange::Tempo(Tempo::new(bpm).expect("receipt tempo")),
                outcome,
            });
        });
    }
}

struct Registered {
    id: DeckId,
    deck: Box<LinkedHostDeck<TestPools>>,
    rig: Rig,
}

pub(super) struct ScriptedHost {
    control: HostControl,
    decks: Vec<Registered>,
    sequence: Sequence,
}

impl HostSettingsExec<()> for ScriptedHost {
    type At = When<SessionFrame>;
    type Output = Result<Option<Seq>, PlayError>;

    fn exec_sample_rate(
        &mut self,
        _value: NonZeroU32,
        _at: Self::At,
        _cx: &mut (),
    ) -> Self::Output {
        Ok(None)
    }

    fn exec_live(
        &mut self,
        _change: HostSettingsChange,
        _at: Self::At,
        _cx: &mut (),
    ) -> Self::Output {
        Ok(None)
    }

    fn exec_tempo(&mut self, value: Tempo, at: Self::At, _cx: &mut ()) -> Self::Output {
        let at = if let Some(clock) = self.clock() {
            let mut bound = clock.now + clock.delivery;
            let mut refused = None;
            self.each_deck(&mut |_, member, out, pass| {
                if let LinkedHostDeck::Linked(member) = member {
                    bound = bound.max(
                        pass.admission_frame()
                            + member.lead(pass.delivery).unwrap_or(pass.delivery),
                    );
                    if member.synced() && member.lane_room() == 0 {
                        refused = Some(PlayError::Full("lane"));
                    }
                    if out.deck_available() < member.scope_parts() {
                        refused = Some(PlayError::Full("deck"));
                    }
                }
            });
            if let Some(error) = refused {
                return Err(error);
            }
            if self.host_room() == 0 {
                return Err(PlayError::Full("host"));
            }
            match at {
                When::Next => When::At(bound),
                When::At(frame) if frame >= bound => at,
                When::At(_) => return Err(PlayError::Late),
                When::Deferred => return Err(PlayError::Untimed),
            }
        } else {
            if at != When::Next {
                return Err(PlayError::Untimed);
            }
            at
        };
        let seq = self.control.edit(|script| {
            if let Some(error) = script.reject.take() {
                return Err(error);
            }
            match at {
                When::At(frame) => {
                    script.planned.withdraw(frame);
                    script
                        .planned
                        .push(frame, value)
                        .expect("a scripted tempo step fits the accepted map");
                }
                When::Next => script.planned.initial_tempo(value),
                When::Deferred => {}
            }
            let seq = self.sequence.next();
            script.sent.push((seq, value, at));
            Ok(seq)
        })?;
        if let When::At(frame) = at {
            self.each_deck(&mut |_, member, out, pass| {
                if let LinkedHostDeck::Linked(member) = member
                    && member.synced()
                {
                    let mut frames = vec![frame];
                    frames.extend(pass.planned_tempo.changes_after(frame));
                    member.retime(pass.planned_tempo, &frames, out);
                }
            });
        }
        Ok(Some(seq))
    }
}

impl HostOwner<TestPools> for ScriptedHost {
    type Command = HostCommand<LinkedHostDeck<TestPools>>;
    type Deck = LinkedHostDeck<TestPools>;

    fn poll_output(&mut self) -> std::task::Poll<Result<(), PlayError>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn apply(&mut self, command: Self::Command) -> Result<Option<Seq>, PlayError> {
        match command {
            HostCommand::Register { id, deck } => self.register(id, deck).map(|()| None),
            HostCommand::Configure(change, at) => self.exec(change, at, &mut ()),
            _ => panic!("unexpected Host command"),
        }
    }

    fn register(&mut self, id: DeckId, deck: Box<Self::Deck>) -> Result<(), PlayError> {
        self.decks.push(Registered {
            id,
            deck,
            rig: Rig::new(0),
        });
        Ok(())
    }

    fn each_deck(
        &mut self,
        visit: &mut dyn FnMut(DeckId, &mut Self::Deck, &mut Outbox<'_>, DeckPass<'_>),
    ) {
        let PassClock { now, delivery, .. } = self.clock().unwrap_or_else(|| fixture_clock(0));
        let planned = self.control.edit(|script| script.planned.clone());
        for record in &mut self.decks {
            record.rig.now = now;
            record.rig.delivery = delivery;
            record.rig.planned = planned.clone();
            record
                .rig
                .run_pass(|out, pass| visit(record.id, &mut record.deck, out, pass));
        }
    }

    fn with_deck(
        &mut self,
        id: DeckId,
        visit: &mut dyn FnMut(&mut Self::Deck, &mut Outbox<'_>, DeckPass<'_>),
    ) -> Result<(), PlayError> {
        let PassClock { now, delivery, .. } = self.clock().unwrap_or_else(|| fixture_clock(0));
        let record = self
            .decks
            .iter_mut()
            .find(|record| record.id == id)
            .ok_or(SessionError::DeckNotFound(id))?;
        record.rig.now = now;
        record.rig.delivery = delivery;
        record.rig.planned = self.control.edit(|script| script.planned.clone());
        record
            .rig
            .run_pass(|out, pass| visit(&mut record.deck, out, pass));
        Ok(())
    }

    fn require_continuous_output(&mut self) {
        self.control.edit(|script| script.continuous_output = true);
    }

    fn clock(&self) -> Option<PassClock> {
        self.control.edit(|script| script.clock)
    }

    fn transport(&mut self) -> Option<SessionTransportSnapshot> {
        self.control.edit(|script| script.transport)
    }

    fn host_room(&self) -> usize {
        self.control.edit(|script| script.room)
    }

    fn begin_pass(&mut self) {}

    fn prepare_offline(&mut self) -> Result<(), PlayError> {
        Ok(())
    }

    fn render_offline(
        &mut self,
        _position: u64,
        _frames: usize,
        _output: &mut [f32],
    ) -> Result<(), PlayError> {
        panic!("owner contracts do not render")
    }

    fn release_id(_command: &Self::Command) -> Option<DeckId> {
        None
    }

    fn pass(&mut self) -> Vec<HostSettled> {
        let planned = self.control.edit(|script| script.planned.clone());
        self.each_deck(&mut |_, member, _, _| HostedDeck::accept_tempo(member, &planned));
        self.control
            .edit(|script| std::mem::take(&mut script.answers))
    }
}

pub(super) type Host = LinkedHost<TestPools, ScriptedHost>;

pub(super) fn host() -> (Host, HostControl) {
    let control = HostControl(Arc::new(Mutex::new(HostScript {
        clock: Some(fixture_clock(0)),
        planned: trajectory(120.0, 4),
        transport: None,
        room: 32,
        reject: None,
        sent: Vec::new(),
        answers: Vec::new(),
        continuous_output: false,
    })));
    (
        LinkedHost::new(
            LinkedHostConfig::builder()
                .inner(ScriptedHost {
                    control: control.clone(),
                    decks: Vec::new(),
                    sequence: Sequence::new(),
                })
                .build(),
        ),
        control,
    )
}

pub(super) fn register(host: &mut Host, deck: Deck, control: &Control) -> (DeckId, Probe) {
    let probe = Probe(Arc::new(Mutex::new(Observation {
        snapshot: deck.snapshot(),
        planned: trajectory(120.0, 4),
        trajectories: Vec::new(),
        commands: Vec::new(),
    })));
    let id = DeckId::allocate().expect("deck identity");
    let deck: Box<dyn LinkedDeck<TestPools>> = Box::new(ObservedDeck {
        inner: deck,
        probe: probe.clone(),
    });
    host.apply(
        HostCommand::Register {
            id,
            deck: Box::new(LinkedHostDeck::Linked(deck)),
        }
        .into(),
    )
    .expect("deck registered");
    control.clear();
    (id, probe)
}

pub(super) fn register_ordinary(host: &mut Host, deck: impl HostedDeck<TestPools>) -> DeckId {
    let id = DeckId::allocate().expect("ordinary deck identity");
    host.apply(
        HostCommand::Register {
            id,
            deck: Box::new(LinkedHostDeck::Ordinary(Box::new(deck))),
        }
        .into(),
    )
    .expect("ordinary deck registered");
    id
}

pub(super) fn tempo(host: &mut Host, bpm: f64, frame: i64) -> Result<Option<Seq>, PlayError> {
    host.apply(
        HostCommand::Configure(
            HostSettingsChange::Tempo(Tempo::new(bpm).expect("test tempo")),
            When::At(SessionFrame::new(frame)),
        )
        .into(),
    )
}

pub(super) fn next_tempo(host: &mut Host, bpm: f64) -> Result<Option<Seq>, PlayError> {
    host.apply(
        HostCommand::Configure(
            HostSettingsChange::Tempo(Tempo::new(bpm).expect("test tempo")),
            When::Next,
        )
        .into(),
    )
}

pub(super) fn finish(host: &mut Host) -> Vec<HostSettled> {
    let mut answers = host.pass();
    host.begin_pass();
    answers.extend(host.pass());
    answers
}
