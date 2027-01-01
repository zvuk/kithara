use std::{num::NonZeroU32, task::Waker};

use kithara_command::{
    Batch, Live, LiveError, Outcome, Participant, Port, Receipt, Rejection, SendError, Sender, Seq,
    When,
};
use kithara_effects::eq::{EqConfig, EqLayout};
use kithara_render::{
    DispatcherCommand, DispatcherProtocol, LaneFrame, LaneId, LaneProtocol, LoadRequest,
    ServiceClass,
    bridge::{DeckEvent, DeckPart, DeckProtocol, Returned, Slot, SourceGeneration},
};
pub use kithara_signal::Bound;
use kithara_signal::{FrameCount, SessionFrame};

use crate::{
    DeckEqChange, DeckFxChange, DeckMixSettings, DeckMixSettingsChange, DeckPass, InterruptionKind,
    PlayError, ResourceLoad, SessionEvent,
};

/// One loaded track or a deck built of them. It changes its own state on
/// the owner's thread and reaches executors only through its lent
/// [`Outbox`].
pub trait Player {
    type Command;
    type Snapshot;

    /// Applies `command` and returns the number of the batch it became, if one
    /// went out on its own.
    ///
    /// # Errors
    ///
    /// Returns why nothing was sent: a refused change, or a queue with no
    /// room.
    fn apply(
        &mut self,
        command: Self::Command,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError>;

    /// The proven entry nearest to `bound` on its requested side, if known.
    fn entry(&self, bound: Bound) -> Option<SessionFrame>;

    /// Takes what an executor answered: what the player holds from it moves in,
    /// and the outcome goes up.
    fn settle(&mut self, receipt: TrackReceipt<'_>, out: &mut Outbox<'_>) -> Settled;

    fn snapshot(&self) -> Self::Snapshot;

    /// One step of session time: deadlines and the receipts of the player's
    /// own lane.
    fn tick(&mut self, now: SessionFrame, out: &mut Outbox<'_>);
}

/// The queues a player sends to: the mixer of its deck and the dispatcher that
/// opens sources. The owner lends it for one pass.
///
/// Inside [`Outbox::together`], every deck part goes into one batch. The
/// halves of a transition two players send apply on one frame or never.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, with)]
pub struct Outbox<'a> {
    #[field(
        get(vis = "pub(crate)"),
        with(doc = "Lends the owner wake used by non-realtime lane admissions and receipts.")
    )]
    waker: Waker,
    deck: &'a mut dyn Port<DeckProtocol>,
    dispatcher: &'a mut Sender<DispatcherProtocol<ResourceLoad>>,
    group: Option<Group>,
    pass: Option<DeckPass<'a>>,
    dispatches: Option<&'a mut Vec<(Seq, Option<LaneId>)>>,
    mix: Option<&'a mut Live<DeckMixSettings, DeckProtocol>>,
    session: Option<(&'a mut Option<u64>, &'a kithara_events::EventBus, u64)>,
    generation: SourceGeneration,
    last_sent: Option<&'a mut Option<Seq>>,
}

struct Group {
    at: When<SessionFrame>,
    dispatch: When<SessionFrame>,
    basis: Vec<(Slot, Option<Seq>)>,
    parts: Vec<DeckPart>,
}

type GroupResult<R> = Result<(R, Option<Seq>), (PlayError, Vec<DeckPart>)>;

impl<'a> Outbox<'a> {
    #[must_use]
    pub fn new(
        deck: &'a mut dyn Port<DeckProtocol>,
        dispatcher: &'a mut Sender<DispatcherProtocol<ResourceLoad>>,
    ) -> Self {
        Self {
            waker: Waker::noop().clone(),
            deck,
            dispatcher,
            group: None,
            pass: None,
            dispatches: None,
            mix: None,
            session: None,
            generation: SourceGeneration::INITIAL,
            last_sent: None,
        }
    }

    #[must_use]
    pub fn in_pass(mut self, pass: DeckPass<'a>) -> Self {
        self.pass = Some(pass);
        self
    }

    /// Stamps source commands with the generation of the deck's active source.
    #[must_use]
    pub fn with_generation(mut self, generation: SourceGeneration) -> Self {
        self.generation = generation;
        self
    }

    pub(crate) fn lane(
        sender: &mut Sender<LaneProtocol>,
        at: When<LaneFrame>,
        batch: Batch<LaneProtocol>,
        participant: Option<Participant>,
    ) -> Result<(Seq, Batch<LaneProtocol>), PlayError> {
        let sent = Batch {
            basis: batch.basis.clone(),
            commands: batch.commands.clone(),
        };
        let seq = match participant {
            Some(participant) => {
                let When::At(at) = at else {
                    return Err(PlayError::Untimed);
                };
                sender.propose(at, sent, participant)
            }
            None => sender.send(at, sent),
        }
        .map_err(|error| match error {
            SendError::Full(_) => PlayError::Full("lane"),
            SendError::Target(_) | SendError::Closed(_) => PlayError::Closed,
        })?;
        Ok((seq, batch))
    }

    pub fn lend_mix(mut self, mix: &'a mut Live<DeckMixSettings, DeckProtocol>) -> Self {
        self.mix = Some(mix);
        self
    }

    pub fn lend_session(
        mut self,
        suspended_at: &'a mut Option<u64>,
        bus: &'a kithara_events::EventBus,
        blocks: u64,
    ) -> Self {
        self.session = Some((suspended_at, bus, blocks));
        self
    }

    /// Tracks every dispatcher operation this outbox admits and the last deck
    /// sequence it sent, so an owner retires each of them exactly once.
    #[must_use]
    pub fn track_dispatches(
        mut self,
        dispatches: &'a mut Vec<(Seq, Option<LaneId>)>,
        last_sent: &'a mut Option<Seq>,
    ) -> Self {
        self.dispatches = Some(dispatches);
        self.last_sent = Some(last_sent);
        self
    }
}

impl<'a> Outbox<'a> {
    fn remember_deck(&mut self, seq: Seq) {
        if let Some(last) = &mut self.last_sent {
            **last = Some(seq);
        }
    }

    fn send_deck(
        &mut self,
        when: When<SessionFrame>,
        batch: Batch<DeckProtocol>,
    ) -> Result<Seq, SendError<DeckProtocol>> {
        let seq = self.deck.send(when, batch)?;
        self.remember_deck(seq);
        Ok(seq)
    }

    /// Sends channel programs as one atomic batch on the observed mixer axis.
    /// # Errors
    /// Refuses unavailable parameters or output axes, late starts and full delivery.
    /// An FX parameter absent from the deck's fixed effects returns
    /// [`crate::DeckRefusal::ParameterUnavailable`]. An EQ band of an
    /// unpublished layout returns [`PlayError::NotReady`].
    pub fn deck_programs(
        &mut self,
        programs: Vec<crate::DeckProgram>,
    ) -> Result<Option<Seq>, PlayError> {
        let Some(at) = programs.first().map(crate::DeckProgram::start) else {
            return Ok(None);
        };
        let pass = self.pass.ok_or(PlayError::NotReady)?;
        let epoch = pass.deck.epoch.ok_or(PlayError::NotReady)?;
        let mut parts: Vec<DeckPart> = Vec::with_capacity(programs.len());
        for program in programs {
            if let crate::DeckParameter::EqBand { band, .. } = program.parameter()
                && band >= pass.deck.eq.bands()
            {
                return Err(PlayError::EqBandOutOfRange {
                    band,
                    bands: pass.deck.eq.bands(),
                });
            }
            let parameter = program.parameter();
            let field = pass.deck.parameter(parameter).ok_or(match parameter {
                crate::DeckParameter::Fx { .. } => {
                    PlayError::Deck(crate::DeckRefusal::ParameterUnavailable { parameter })
                }
                _ => PlayError::NotReady,
            })?;
            parts.push(DeckPart::Program {
                epoch,
                authority: field.authority(),
                program,
            });
        }
        self.deck_owned(When::At(at), parts)
            .map_err(|(error, _parts)| error)
    }

    pub fn eq(&mut self, parts: Vec<DeckEqChange>) -> Result<Option<Seq>, PlayError> {
        self.eq_at(When::Next, parts)
    }

    /// Sends an atomic EQ batch for the requested mixer frame.
    /// # Errors
    /// Returns an admission failure when the deck cannot accept the batch.
    pub fn eq_at(
        &mut self,
        at: When<SessionFrame>,
        parts: Vec<DeckEqChange>,
    ) -> Result<Option<Seq>, PlayError> {
        self.deck(at, parts.into_iter().map(DeckPart::Eq).collect())
    }

    pub fn eq_layout<S>(
        &mut self,
        pools: &kithara_bufpool::PoolRegion<S>,
        bands: &[crate::EqBandConfig],
        rate: NonZeroU32,
    ) -> Result<Option<Seq>, PlayError>
    where
        S: kithara_bufpool::HasPool<f32>,
    {
        let config = EqConfig::builder(pools.clone()).build();
        let layout = EqLayout::new(&config, bands, rate)?;
        self.eq(vec![DeckEqChange::Layout(Box::new(layout))])
    }

    /// Sends `changes` of the deck's FX units to apply at `at`, whole or not at all.
    ///
    /// # Errors
    ///
    /// Returns [`PlayError::Late`] for a frame already rendered and
    /// [`PlayError::Full`] when the deck has no room.
    pub fn fx(
        &mut self,
        at: When<SessionFrame>,
        changes: &[DeckFxChange],
    ) -> Result<Option<Seq>, PlayError> {
        self.deck(at, changes.iter().copied().map(DeckPart::Fx).collect())
    }

    pub fn mix(
        &mut self,
        at: When<SessionFrame>,
        change: DeckMixSettingsChange,
    ) -> Result<Seq, PlayError> {
        self.check_when(at)?;
        let mix = self.mix.as_mut().ok_or_else(|| {
            PlayError::Internal("deck mix change outside its owner's pass".into())
        })?;
        let seq = mix
            .send(&mut *self.deck, at, change, DeckPart::Mix)
            .map_err(|error| match error {
                LiveError::Invalid(never) => match never {},
                LiveError::Send(SendError::Full(_)) => PlayError::Full("deck"),
                LiveError::Send(SendError::Closed(_)) => PlayError::Closed,
                LiveError::Send(SendError::Target(_)) => {
                    PlayError::Internal("a deck mix batch names a slot".into())
                }
            })?;
        self.remember_deck(seq);
        Ok(seq)
    }

    /// Starts a fresh deck meter window or disables metering on the next block.
    ///
    /// # Errors
    /// Returns the deck channel's admission refusal.
    pub fn set_output_meter_enabled(&mut self, enabled: bool) -> Result<Seq, PlayError> {
        deck_sent(self.send_deck(
            When::Next,
            Batch {
                basis: Vec::new(),
                commands: vec![DeckPart::OutputMeter(enabled)],
            },
        ))
    }
}

impl<'a> Outbox<'a> {
    pub fn chain(&mut self, from: Slot, to: Slot) -> Result<Seq, PlayError> {
        self.deferred(vec![DeckPart::Chain { from, to }])
    }

    pub(super) fn check_when(&self, at: When<SessionFrame>) -> Result<(), PlayError> {
        if let When::At(frame) = at {
            let pass = self.pass.ok_or(PlayError::Untimed)?;
            if frame < pass.deck.at {
                tracing::debug!(requested = ?frame, pass_now = ?pass.now, published = ?pass.deck.at,
                    delivery = ?pass.delivery, "timed deck change precedes the published frontier");
                return Err(PlayError::Late);
            }
        }
        Ok(())
    }

    /// Aligns a replacement to the sounding track in the current timed batch.
    ///
    /// # Errors
    /// Requires a timed group owned by the source change.
    pub fn continue_source(&mut self, from: Slot, to: Slot) -> Result<(), PlayError> {
        let at = self.group.as_ref().ok_or(PlayError::Untimed)?.at;
        let window = self.pass().ok_or(PlayError::Untimed)?.deck_delivery;
        self.deck(at, vec![DeckPart::ContinueSource { from, to, window }])?;
        Ok(())
    }

    /// Fades the outgoing material before the current timed batch enters.
    /// # Errors
    /// Requires a timed group and an outgoing slot.
    pub fn material_cut(&mut self, from: Slot) -> Result<(), PlayError> {
        let at = self.group.as_ref().ok_or(PlayError::Untimed)?.at;
        let When::At(entry) = at else {
            return Err(PlayError::Untimed);
        };
        let pass = self.pass().ok_or(PlayError::Untimed)?;
        let rate = NonZeroU32::new(pass.output.sample_rate.output()).ok_or(PlayError::Untimed)?;
        let frames =
            FrameCount::for_seconds(kithara_render::bridge::protocol::MATERIAL_CUT_SECONDS, rate);
        let dispatch = When::At(entry - frames);
        self.check_when(dispatch)?;
        self.group.as_mut().ok_or(PlayError::Untimed)?.dispatch = dispatch;
        self.deck(at, vec![DeckPart::MaterialCut { from, entry }])?;
        Ok(())
    }

    pub(crate) fn deck(
        &mut self,
        at: When<SessionFrame>,
        parts: Vec<DeckPart>,
    ) -> Result<Option<Seq>, PlayError> {
        self.deck_owned(at, parts).map_err(|(error, _parts)| error)
    }

    pub(crate) fn deck_skipping(
        &mut self,
        at: When<SessionFrame>,
        parts: Vec<DeckPart>,
        skipped: Seq,
    ) -> Result<Option<Seq>, PlayError> {
        self.stage_deck(at, parts, Some(skipped))
            .map_err(|(error, _parts)| error)
    }

    pub(crate) fn deck_owned(
        &mut self,
        at: When<SessionFrame>,
        parts: Vec<DeckPart>,
    ) -> Result<Option<Seq>, (PlayError, Vec<DeckPart>)> {
        self.stage_deck(at, parts, None)
    }

    fn stage_deck(
        &mut self,
        at: When<SessionFrame>,
        parts: Vec<DeckPart>,
        skipped: Option<Seq>,
    ) -> Result<Option<Seq>, (PlayError, Vec<DeckPart>)> {
        if matches!(at, When::Deferred) {
            return Err((
                PlayError::Internal("deferred parts require an end-marker operation".into()),
                parts,
            ));
        }
        if let Err(error) = self.check_when(at) {
            return Err((error, parts));
        }
        let deck = &*self.deck;
        let projected = |slot: Slot| {
            skipped.map_or_else(
                || deck.basis(slot, at),
                |skipped| deck.basis_skipping(slot, at, skipped),
            )
        };
        if let Some(group) = &mut self.group {
            if group.at != at {
                return Err((
                    PlayError::Internal(format!(
                        "a part at {at:?} joined a batch at {:?}",
                        group.at
                    )),
                    parts,
                ));
            }
            for slot in parts.iter().flat_map(slots) {
                if let Some(entry) = group.basis.iter_mut().find(|(named, _)| *named == slot) {
                    if skipped.is_some() {
                        entry.1 = projected(slot);
                    }
                } else {
                    group.basis.push((slot, projected(slot)));
                }
            }
            group.parts.extend(parts);
            return Ok(None);
        }
        let mut parts = parts;
        guard_source(&mut parts, self.generation);
        let mut basis: Vec<(Slot, Option<Seq>)> = Vec::new();
        for slot in parts.iter().flat_map(slots) {
            if !basis.iter().any(|&(named, _)| named == slot) {
                basis.push((slot, projected(slot)));
            }
        }
        deck_sent_owned(self.send_deck(
            at,
            Batch {
                basis,
                commands: parts,
            },
        ))
        .map(Some)
    }

    pub(crate) fn deferred(&mut self, parts: Vec<DeckPart>) -> Result<Seq, PlayError> {
        if self.group.is_some() {
            return Err(PlayError::Internal(
                "an end-marker operation cannot join a timed batch".into(),
            ));
        }
        let mut parts = parts;
        guard_source(&mut parts, self.generation);
        let mut basis: Vec<(Slot, Option<Seq>)> = Vec::new();
        for slot in parts.iter().flat_map(slots) {
            if !basis.iter().any(|&(named, _)| named == slot) {
                basis.push((slot, self.deck.basis(slot, When::Deferred)));
            }
        }
        deck_sent(self.send_deck(
            When::Deferred,
            Batch {
                basis,
                commands: parts,
            },
        ))
    }

    fn dispatch(&mut self, command: DispatcherCommand<ResourceLoad>) -> Result<Seq, PlayError> {
        let release = match &command {
            DispatcherCommand::Release(lane) => Some(*lane),
            _ => None,
        };
        let batch = Batch {
            basis: Vec::new(),
            commands: vec![command],
        };
        let seq = self
            .dispatcher
            .send(When::Next, batch)
            .map_err(|error| match error {
                SendError::Full(_) => PlayError::Full("dispatcher"),
                SendError::Target(_) | SendError::Closed(_) => PlayError::Closed,
            })?;
        if let Some(dispatches) = &mut self.dispatches {
            dispatches.push((seq, release));
        }
        Ok(seq)
    }

    #[must_use]
    pub fn dispatcher_available(&self) -> usize {
        self.dispatcher.available()
    }

    /// A grouped deck command gets its sequence when the batch closes.
    #[must_use]
    pub fn is_grouped(&self) -> bool {
        self.group.is_some()
    }

    pub(crate) fn grouped_basis(&self, slot: Slot) -> Option<Option<Seq>> {
        self.group.as_ref().and_then(|group| {
            group
                .basis
                .iter()
                .find(|(named, _)| *named == slot)
                .map(|(_, basis)| *basis)
        })
    }

    pub(crate) fn load(&mut self, request: LoadRequest<ResourceLoad>) -> Result<Seq, PlayError> {
        self.dispatch(DispatcherCommand::Load(Box::new(request)))
    }

    pub fn notify_interruption(&mut self, kind: InterruptionKind) -> Result<bool, PlayError> {
        let (suspended_at, bus, blocks) = self.session.as_mut().ok_or(PlayError::NotReady)?;
        if matches!(kind, InterruptionKind::Began) {
            **suspended_at = Some(*blocks);
        }
        bus.publish(SessionEvent::Interruption { kind });
        Ok(suspended_at.is_some_and(|at| *blocks <= at.saturating_add(1)))
    }

    #[must_use]
    pub fn pass(&self) -> Option<DeckPass<'_>> {
        self.pass
    }

    pub(crate) fn prioritize(
        &mut self,
        lane: LaneId,
        class: ServiceClass,
    ) -> Result<Seq, PlayError> {
        self.dispatch(DispatcherCommand::SetPriority(lane, class))
    }

    pub(crate) fn release(&mut self, lane: LaneId) -> Result<Seq, PlayError> {
        self.dispatch(DispatcherCommand::Release(lane))
    }

    #[must_use]
    pub fn source_continuation(&self) -> Option<(Slot, Slot)> {
        let DeckPart::ContinueSource { from, to, .. } = self.group.as_ref()?.parts.first()? else {
            return None;
        };
        Some((*from, *to))
    }

    pub(crate) fn supersede(&mut self, slot: Slot) -> Result<(), PlayError> {
        let basis = (slot, self.deck.basis(slot, When::Next));
        if let Some(group) = self.group.as_mut() {
            if group.at != When::Next {
                return Err(PlayError::Internal("supersession requires Next".into()));
            }
            if !group.basis.iter().any(|entry| entry.0 == slot) {
                group.basis.push(basis);
            }
            if self.generation != SourceGeneration::INITIAL
                && !group
                    .parts
                    .iter()
                    .any(|part| matches!(part, DeckPart::SourceGuard(_)))
            {
                group.parts.push(DeckPart::SourceGuard(self.generation));
            }
            return Ok(());
        }
        let guard = (self.generation != SourceGeneration::INITIAL)
            .then_some(DeckPart::SourceGuard(self.generation));
        deck_sent(self.send_deck(
            When::Next,
            Batch {
                basis: vec![basis],
                commands: guard.into_iter().collect(),
            },
        ))
        .map(drop)
    }

    /// Runs `send` with every deck part it sends collected into one batch
    /// that applies at `at`, and sends that batch once `send` returns. A
    /// refusal from `send` sends nothing.
    ///
    /// # Errors
    ///
    /// Returns the refusal of `send`, or the deck's when it has no room for the
    /// batch; nothing was sent then.
    pub fn together<R, F>(
        &mut self,
        at: When<SessionFrame>,
        send: F,
    ) -> Result<(R, Option<Seq>), PlayError>
    where
        F: FnOnce(&mut Self) -> Result<R, PlayError>,
    {
        self.together_owned(at, send)
            .map_err(|(error, _parts)| error)
    }

    /// Collects one batch and returns its original parts if staging or sending fails.
    pub fn together_owned<R, F>(&mut self, at: When<SessionFrame>, send: F) -> GroupResult<R>
    where
        F: FnOnce(&mut Self) -> Result<R, PlayError>,
    {
        if self.group.is_some() || matches!(at, When::Deferred) {
            return Err((
                PlayError::Internal("a deferred or nested group is not a timed batch".into()),
                Vec::new(),
            ));
        }
        self.check_when(at).map_err(|error| (error, Vec::new()))?;
        if self.deck.available() == 0 {
            return Err((PlayError::Full("deck"), Vec::new()));
        }
        self.group = Some(Group {
            at,
            dispatch: at,
            basis: Vec::new(),
            parts: Vec::new(),
        });
        let sent = send(self);
        let group = self.group.take();
        let value = match sent {
            Ok(value) => value,
            Err(error) => return Err((error, group.map_or_else(Vec::new, |group| group.parts))),
        };
        let Some(Group {
            at,
            dispatch,
            basis,
            mut parts,
        }) = group.filter(|group| !group.parts.is_empty() || !group.basis.is_empty())
        else {
            return Ok((value, None));
        };
        if dispatch != at
            && basis
                .iter()
                .any(|&(slot, expected)| self.deck.basis(slot, dispatch) != expected)
        {
            return Err((PlayError::NotReady, parts));
        }
        guard_source(&mut parts, self.generation);
        let seq = deck_sent_owned(self.send_deck(
            dispatch,
            Batch {
                basis,
                commands: parts,
            },
        ))
        .map_err(|(error, mut commands)| {
            unguard_source(&mut commands);
            (error, commands)
        })?;
        Ok((value, Some(seq)))
    }

    delegate::delegate! {
        to self.deck {
            #[must_use]
            #[call(available)]
            pub fn deck_available(&self) -> usize;
            #[call(basis)]
            pub(crate) fn deck_basis(&self, slot: Slot, at: When<SessionFrame>) -> Option<Seq>;
            #[call(basis_skipping)]
            pub(crate) fn deck_basis_skipping(
                &self,
                slot: Slot,
                at: When<SessionFrame>,
                skipped: Seq,
            ) -> Option<Seq>;
        }
    }
}

pub(crate) fn slots(part: &DeckPart) -> impl Iterator<Item = Slot> {
    let (first, second) = match *part {
        DeckPart::MaterialCut { from: slot, .. }
        | DeckPart::Attach { slot, .. }
        | DeckPart::Detach { slot }
        | DeckPart::Start { slot, .. }
        | DeckPart::Stop { slot, .. }
        | DeckPart::Fade { slot, .. }
        | DeckPart::Adopt { slot, .. }
        | DeckPart::Replace { slot, .. } => (Some(slot), None),
        DeckPart::Chain { from, to } | DeckPart::ContinueSource { from, to, .. } => {
            (Some(from), Some(to))
        }
        DeckPart::Clock { .. }
        | DeckPart::Mix(_)
        | DeckPart::OutputMeter(_)
        | DeckPart::Eq(_)
        | DeckPart::Fx(_)
        | DeckPart::Program { .. }
        | DeckPart::GainProgram { .. }
        | DeckPart::SourceGuard(_)
        | DeckPart::SwapSource { .. }
        | DeckPart::Returned(_) => (None, None),
    };
    first.into_iter().chain(second)
}

/// Fences a batch that changes source slots to `generation`, once the deck
/// replaced its source.
fn guard_source(parts: &mut Vec<DeckPart>, generation: SourceGeneration) {
    if generation != SourceGeneration::INITIAL
        && parts.iter().any(DeckPart::source_bound)
        && !parts
            .iter()
            .any(|part| matches!(part, DeckPart::SourceGuard(_)))
    {
        parts.push(DeckPart::SourceGuard(generation));
    }
}

fn unguard_source(parts: &mut Vec<DeckPart>) {
    if matches!(parts.last(), Some(DeckPart::SourceGuard(_))) {
        parts.pop();
    }
}

fn deck_sent(sent: Result<Seq, SendError<DeckProtocol>>) -> Result<Seq, PlayError> {
    deck_sent_owned(sent).map_err(|(error, _parts)| error)
}

fn deck_sent_owned(
    sent: Result<Seq, SendError<DeckProtocol>>,
) -> Result<Seq, (PlayError, Vec<DeckPart>)> {
    sent.map_err(|error| {
        let (error, batch) = match error {
            SendError::Full(batch) => (PlayError::Full("deck"), batch),
            SendError::Target(batch) => (
                PlayError::Internal(format!(
                    "a deck batch names a slot outside the mixer: {:?}",
                    batch.basis
                )),
                batch,
            ),
            SendError::Closed(batch) => (PlayError::Closed, batch),
        };
        (error, batch.commands)
    })
}

#[derive(Clone, Debug)]
pub enum Settled<At = SessionFrame> {
    Pending,
    Applied {
        seq: Seq,
        at: At,
    },
    Rejected {
        seq: Seq,
        reason: Rejection<PlayError>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekBatch {
    Deck(Seq),
    Lane(Seq),
}

impl SeekBatch {
    #[must_use]
    pub const fn seq(self) -> Seq {
        match self {
            Self::Deck(seq) | Self::Lane(seq) => seq,
        }
    }
}

/// What comes back to a player: a shared mixer receipt, a dispatcher
/// receipt, or an event of its slot. It reads its own lane's receipts
/// itself.
pub enum TrackReceipt<'r> {
    Deck {
        seq: Seq,
        outcome: &'r Outcome<DeckProtocol>,
        batch: &'r mut Batch<DeckProtocol>,
    },
    Loaded(Receipt<DispatcherProtocol<ResourceLoad>>),
    Event(DeckEvent),
}

impl TrackReceipt<'_> {
    #[must_use]
    pub fn names(&self, slot: Slot) -> bool {
        match self {
            Self::Deck { batch, .. } => {
                batch.basis.iter().any(|&(named, _)| named == slot)
                    || batch.commands.iter().any(|part| {
                        matches!(part, DeckPart::GainProgram { slot: named, .. }
                            | DeckPart::Returned(Returned::GainProgram { slot: named, .. })
                            if *named == slot)
                    })
            }
            Self::Event(
                DeckEvent::Ended { slot: named, .. }
                | DeckEvent::Failed { slot: named, .. }
                | DeckEvent::Faded { slot: named, .. }
                | DeckEvent::UnderrunStarted { slot: named, .. }
                | DeckEvent::UnderrunEnded { slot: named, .. },
            ) => *named == slot,
            Self::Loaded(_) => false,
        }
    }
}

pub(crate) fn rejection<R>(
    rejection: &Rejection<R>,
    refusal: impl FnOnce(&R) -> PlayError,
) -> Rejection<PlayError> {
    match rejection {
        Rejection::Late => Rejection::Late,
        Rejection::Stale => Rejection::Stale,
        Rejection::Aborted => Rejection::Aborted,
        Rejection::Unanswered => Rejection::Unanswered,
        Rejection::Refused(reason) => Rejection::Refused(refusal(reason)),
    }
}
