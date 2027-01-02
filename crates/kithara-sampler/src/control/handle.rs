use std::{
    collections::VecDeque,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

use kithara_command::{Batch, Outcome, Receipt, SendError, Sender, Seq, When};
use kithara_platform::sync::Arc;
use kithara_signal::{FrameCount, OutputContext, SessionEpoch, SessionFrame};

use super::Scheduled;
use crate::{
    BusId, Command, SampleBacking, SlotConfig, SlotId, Start, VoiceId, Voices,
    engine::{RetirementOps, RetirementRx},
};

/// Off-thread producer and retirement owner.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct SamplerControl {
    capacity: usize,
    /// Relative to the end of the last applied output block.
    #[field(get, copy)]
    horizon: FrameCount,
    retired: RetirementRx,
    sender: Sender<Voices>,
    pending: VecDeque<SamplerReceipt>,
    minted: u64,
    max_batch: usize,
    pub(crate) registration: Arc<()>,
    scope: Option<NonZeroU64>,
    #[field(get)]
    buses: Box<[BusId]>,
}

/// Proof of an applied start, valid for one registration and output epoch.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AppliedVoice {
    pub(crate) epoch: SessionEpoch,
    pub(crate) id: VoiceId,
    registration: Arc<()>,
}

impl PartialEq for AppliedVoice {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.epoch == other.epoch
            && Arc::ptr_eq(&self.registration, &other.registration)
    }
}

/// Result and returned resources for one atomic submission.
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct SamplerReceipt {
    #[field(get(copy))]
    seq: Seq,
    #[field(get)]
    outcome: SamplerOutcome,
    registration: Arc<()>,
    epoch: Option<SessionEpoch>,
    #[field(get)]
    commands: Vec<Command>,
}

impl SamplerReceipt {
    fn collect(
        receipt: Receipt<Voices>,
        retired: &mut RetirementRx,
        registration: &Arc<()>,
    ) -> Self {
        let seq = receipt.seq();
        let (outcome, mut batch): (Outcome<Voices>, Batch<Voices>) = receipt.into();
        let mut envelope = batch.commands.pop().expect("invariant: one envelope");
        retired.collect(&mut envelope.commands);
        Self {
            seq,
            outcome,
            registration: Arc::clone(registration),
            epoch: envelope.epoch,
            commands: envelope.commands,
        }
    }

    /// Lists ended voices skipped by committed replacements in command order.
    pub fn skipped_releases(&self) -> impl Iterator<Item = VoiceId> + '_ {
        self.commands.iter().filter_map(|command| match command {
            Command::Start(start)
                if start.skipped && matches!(self.outcome, Outcome::Applied { .. }) =>
            {
                start.previous.as_ref().map(|old| old.id)
            }
            _ => None,
        })
    }

    /// Returns the identity of a start in this applied batch.
    #[must_use]
    pub fn started(&self, id: VoiceId) -> Option<AppliedVoice> {
        if !matches!(self.outcome, Outcome::Applied { .. })
            || !self
                .commands
                .iter()
                .any(|cmd| matches!(cmd, Command::Start(start) if start.voice == id))
        {
            return None;
        }
        Some(AppliedVoice {
            id,
            epoch: self.epoch?,
            registration: Arc::clone(&self.registration),
        })
    }
}

impl From<SamplerReceipt> for Outcome<Voices> {
    fn from(receipt: SamplerReceipt) -> Self {
        receipt.outcome
    }
}

/// Outcome of an atomic sampler batch.
pub type SamplerOutcome = Outcome<Voices>;

impl SamplerControl {
    pub(crate) fn new(
        sender: Sender<Voices>,
        horizon: FrameCount,
        retired: RetirementRx,
        max_batch: usize,
        buses: Box<[BusId]>,
    ) -> Self {
        Self {
            capacity: sender.available(),
            horizon,
            retired,
            sender,
            max_batch,
            pending: VecDeque::new(),
            minted: 0,
            registration: Arc::new(()),
            scope: None,
            buses,
        }
    }

    #[must_use]
    pub fn bus(&self, index: usize) -> Option<BusId> {
        self.buses.get(index).copied()
    }

    #[must_use]
    pub fn available(&self) -> usize {
        self.sender.available().saturating_sub(self.pending.len())
    }

    pub(crate) fn attach(&mut self, registration: &Arc<()>) -> bool {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if self.minted != 0
            || self.available() != self.capacity
            || !Arc::ptr_eq(&self.registration, registration)
        {
            return false;
        }
        self.scope = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current != 0).then(|| current.wrapping_add(1))
            })
            .ok()
            .and_then(NonZeroU64::new);
        self.scope.is_some()
    }

    pub fn batch(&mut self) -> BatchBuilder<'_> {
        BatchBuilder {
            control: self,
            commands: Vec::new(),
        }
    }

    /// # Errors
    /// Returns the submission failure if the slot update cannot enter the inbox.
    pub fn bind<B: Into<SampleBacking>>(
        &mut self,
        slot: SlotId,
        backing: B,
    ) -> Result<Seq, SubmitError> {
        self.submit_next(vec![Command::Bind {
            slot,
            backing: Some(SlotConfig::new(backing)),
        }])
    }

    /// # Errors
    /// Returns the submission failure if the request cannot enter the inbox.
    pub fn cancel(&mut self, seq: Seq) -> Result<Seq, SubmitError> {
        self.send(
            When::Next,
            Scheduled {
                commands: Vec::new(),
                epoch: None,
                cancel: Some(seq),
            },
        )
    }

    /// Drains outcomes in execution order and returns command credits.
    pub fn receipts(&mut self) -> impl Iterator<Item = SamplerReceipt> + '_ {
        self.retired.drain();
        let retired = &mut self.retired;
        let pending = &mut self.pending;
        let registration = &self.registration;
        std::iter::from_fn(move || pending.pop_front()).chain(
            self.sender
                .receipts()
                .map(move |receipt| SamplerReceipt::collect(receipt, retired, registration)),
        )
    }

    /// Retires receivers and collects lanes. Unread outcomes retain their credits.
    #[cfg(feature = "dfd")]
    pub fn reclaim_dfd(&mut self) -> Vec<kithara_render::LaneId> {
        for receipt in self.sender.receipts() {
            self.pending.push_back(SamplerReceipt::collect(
                receipt,
                &mut self.retired,
                &self.registration,
            ));
        }
        self.retired.take_lanes()
    }

    /// # Errors
    /// Returns the submission failure if the release cannot enter the inbox.
    pub fn release_next(&mut self, voice: VoiceId) -> Result<Seq, SubmitError> {
        self.submit_next(vec![Command::Release(voice)])
    }

    fn send(&mut self, when: When<SessionFrame>, envelope: Scheduled) -> Result<Seq, SubmitError> {
        self.retired.drain();
        if self.scope.is_some() && envelope.commands.iter().any(bank_edit) {
            return Err(SubmitError::Bank(self.unsent(envelope.commands)));
        }
        if envelope.commands.len() > self.max_batch || self.available() == 0 {
            return Err(SubmitError::Full(self.unsent(envelope.commands)));
        }
        let batch = Batch {
            basis: Vec::new(),
            commands: vec![envelope],
        };
        self.sender.send(when, batch).map_err(|error| {
            type Failure = fn(Vec<Command>) -> SubmitError;
            let (kind, mut batch): (Failure, _) = match error {
                SendError::Full(b) => (SubmitError::Full, b),
                SendError::Target(b) | SendError::Closed(b) => (SubmitError::Closed, b),
            };
            let envelope = batch.commands.pop().expect("invariant: one envelope");
            kind(self.unsent(envelope.commands))
        })
    }

    /// # Errors
    /// Returns the submission failure if the update cannot enter the inbox.
    pub fn set_slot(&mut self, slot: SlotId, config: SlotConfig) -> Result<Seq, SubmitError> {
        self.submit_next(vec![Command::SetSlot {
            slot,
            config: Some(config),
        }])
    }

    /// # Errors
    /// Returns the submission failure if the stop cannot enter the inbox.
    pub fn stop_next(&mut self, voice: VoiceId) -> Result<Seq, SubmitError> {
        self.submit_next(vec![Command::Stop(voice)])
    }

    /// # Errors
    /// Returns unsent commands on timing or channel failure.
    pub fn submit_at(
        &mut self,
        applied: &OutputContext,
        at: SessionFrame,
        commands: Vec<Command>,
    ) -> Result<Seq, SubmitError> {
        self.batch()
            .extend_commands(commands)?
            .submit_at(applied, at)
    }

    /// # Errors
    /// Returns the unsent commands on backpressure or shutdown.
    pub fn submit_next(&mut self, commands: Vec<Command>) -> Result<Seq, SubmitError> {
        self.batch().extend_commands(commands)?.submit_next()
    }

    /// # Errors
    /// Returns the submission failure for an invalid frame or unavailable channel.
    pub fn trigger_at(
        &mut self,
        applied: &OutputContext,
        at: SessionFrame,
        start: Start,
    ) -> Result<(VoiceId, Seq), SubmitError> {
        let mut batch = self.batch();
        let id = batch.start(start)?;
        Ok((id, batch.submit_at(applied, at)?))
    }

    /// # Errors
    /// Returns the submission failure if the trigger cannot enter the inbox.
    pub fn trigger_next(&mut self, start: Start) -> Result<(VoiceId, Seq), SubmitError> {
        let mut batch = self.batch();
        let id = batch.start(start)?;
        Ok((id, batch.submit_next()?))
    }

    /// # Errors
    /// Returns the submission failure if the update cannot enter the inbox.
    pub fn unbind(&mut self, slot: SlotId) -> Result<Seq, SubmitError> {
        self.submit_next(vec![Command::Bind {
            slot,
            backing: None,
        }])
    }

    fn unsent(&self, mut commands: Vec<Command>) -> Vec<Command> {
        let starts = commands.iter_mut().filter_map(|command| match command {
            Command::Start(start) => Some(start),
            _ => None,
        });
        for start in starts {
            start.retry_owner = Some(Arc::clone(&self.registration));
        }
        self.retired.protect(&mut commands);
        commands
    }
}

fn bank_edit(command: &Command) -> bool {
    match command {
        Command::Bind { .. } | Command::SetSlot { .. } => true,
        #[cfg(feature = "dfd")]
        Command::AttachTail { .. } => true,
        _ => false,
    }
}

/// One atomic submission. Starts mint handles before dependent commands.
#[non_exhaustive]
pub struct BatchBuilder<'control> {
    control: &'control mut SamplerControl,
    commands: Vec<Command>,
}

impl Drop for BatchBuilder<'_> {
    fn drop(&mut self) {
        self.control.retired.collect(&mut self.commands);
    }
}

impl BatchBuilder<'_> {
    fn extend_commands(mut self, mut commands: Vec<Command>) -> Result<Self, SubmitError> {
        if commands
            .iter()
            .any(|cmd| matches!(cmd, Command::Start(start) if self.foreign(start)))
        {
            self.control.retired.protect(&mut commands);
            return Err(SubmitError::Foreign(commands));
        }
        let mut remaining = commands.into_iter();
        while let Some(command) = remaining.next() {
            if let Err(error) = self.push(command) {
                self.control.retired.collect(remaining.as_mut_slice());
                return Err(error);
            }
        }
        Ok(self)
    }

    fn foreign(&self, start: &Start) -> bool {
        let foreign = |owner: &Arc<()>| !Arc::ptr_eq(&self.control.registration, owner);
        start.retry_owner.as_ref().is_some_and(foreign)
            || start
                .previous
                .as_ref()
                .is_some_and(|old| foreign(&old.registration))
    }

    /// Adds a voice operation without changing the resident bank.
    ///
    /// # Errors
    /// Rejects bank changes and voice IDs outside this resident registration.
    pub fn push_resident(&mut self, command: Command) -> Result<(), SubmitError> {
        match command {
            Command::Bind { .. } | Command::SetSlot { .. } => Err(SubmitError::Bank(vec![command])),
            #[cfg(feature = "dfd")]
            Command::AttachTail { .. } => {
                let mut commands = vec![command];
                self.control.retired.protect(&mut commands);
                Err(SubmitError::Bank(commands))
            }
            Command::Start(_) => self.push(command),
            Command::Stop(voice)
            | Command::Release(voice)
            | Command::Gain { voice, .. }
            | Command::Rate { voice, .. }
            | Command::Scrub { voice, .. }
            | Command::Loop { voice, .. }
            | Command::Envelope { voice, .. }
            | Command::Filter { voice, .. }
            | Command::Lfo { voice, .. }
            | Command::Modulate { voice, .. } => {
                if voice.scope.is_none() || voice.scope != self.control.scope {
                    return Err(SubmitError::Foreign(vec![command]));
                }
                self.push(command)
            }
        }
    }

    /// # Errors
    /// Returns an error if a start cannot mint a handle.
    pub fn push(&mut self, command: Command) -> Result<(), SubmitError> {
        match command {
            Command::Start(start) => {
                self.start(start)?;
            }
            #[cfg(feature = "dfd")]
            Command::AttachTail {
                voice,
                tail: Some(mut tail),
            } => {
                tail.on_abandon = None;
                self.commands.push(Command::AttachTail {
                    voice,
                    tail: Some(tail),
                });
            }
            other => self.commands.push(other),
        }
        Ok(())
    }

    /// # Errors
    /// Returns an error for a foreign retry or exhausted voice identities.
    pub fn start(&mut self, mut start: Start) -> Result<VoiceId, SubmitError> {
        if self.foreign(&start) {
            return Err(SubmitError::Foreign(vec![Command::Start(start)]));
        }
        if start.retry_owner.take().is_none() {
            let next = self
                .control
                .minted
                .checked_add(1)
                .filter(|serial| *serial < crate::consts::CYCLE_VOICE)
                .ok_or(SubmitError::Exhausted)?;
            self.control.minted = next;
            start.voice = VoiceId {
                scope: self.control.scope,
                serial: next,
            };
        }
        start.skipped = false;
        let voice = start.voice;
        self.commands.push(Command::Start(start));
        Ok(voice)
    }

    /// Reserves the attack before release of the named voice at the same frame.
    /// An ended voice appears in [`SamplerReceipt::skipped_releases`].
    ///
    /// # Errors
    /// Returns the start on foreign registration or fails on identity exhaustion.
    pub fn start_replacing(
        &mut self,
        mut start: Start,
        previous: AppliedVoice,
    ) -> Result<VoiceId, SubmitError> {
        start.previous = Some(previous);
        self.start(start)
    }

    /// # Errors
    /// Returns the unsent batch on timing or channel failure.
    pub fn submit_at(
        mut self,
        applied: &OutputContext,
        at: SessionFrame,
    ) -> Result<Seq, SubmitError> {
        let commands = std::mem::take(&mut self.commands);
        let end = applied.output_frames().end;
        if at < end {
            return Err(SubmitError::Late {
                at,
                end,
                commands: self.control.unsent(commands),
            });
        }
        let limit = end + self.control.horizon;
        if at >= limit {
            return Err(SubmitError::Horizon {
                at,
                limit,
                commands: self.control.unsent(commands),
            });
        }
        self.control.send(
            When::At(at),
            Scheduled {
                commands,
                epoch: Some(applied.session_epoch()),
                cancel: None,
            },
        )
    }

    /// # Errors
    /// Returns the unsent batch when the inbox is unavailable.
    pub fn submit_next(self) -> Result<Seq, SubmitError> {
        self.next_on(None)
    }

    /// Binds an immediate request to the observed session generation.
    ///
    /// # Errors
    /// Returns the unsent batch when the inbox is unavailable.
    pub fn submit_next_in(self, epoch: SessionEpoch) -> Result<Seq, SubmitError> {
        self.next_on(Some(epoch))
    }

    fn next_on(mut self, epoch: Option<SessionEpoch>) -> Result<Seq, SubmitError> {
        self.control.send(
            When::Next,
            Scheduled {
                commands: std::mem::take(&mut self.commands),
                epoch,
                cancel: None,
            },
        )
    }
}

/// Why a batch failed before it reached the render inbox.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SubmitError {
    #[error("a resident voice batch cannot replace the bank or attach a stream")]
    Bank(Vec<Command>),
    #[error("frame {at:?} precedes applied output end {end:?}")]
    Late {
        at: SessionFrame,
        end: SessionFrame,
        commands: Vec<Command>,
    },
    #[error("frame {at:?} is at or beyond horizon limit {limit:?}")]
    Horizon {
        at: SessionFrame,
        limit: SessionFrame,
        commands: Vec<Command>,
    },
    #[error("the start or voice belongs to another sampler")]
    Foreign(Vec<Command>),
    #[error("voice identities exhausted")]
    Exhausted,
    #[error("command capacity is full")]
    Full(Vec<Command>),
    #[error("sampler render half is closed")]
    Closed(Vec<Command>),
}
