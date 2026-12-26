use std::collections::VecDeque;

use kithara_command::{Batch, Outcome, Receipt, SendError, Sender, Seq, When};
use kithara_platform::sync::Arc;
use kithara_signal::{FrameCount, OutputContext, SessionFrame};

use super::Scheduled;
use crate::{
    Command, SampleBacking, SlotConfig, SlotId, Start, VoiceId, Voices, engine::RetirementRx,
};

/// Off-thread producer and retirement owner.
#[non_exhaustive]
pub struct SamplerControl {
    horizon: FrameCount,
    retired: RetirementRx,
    sender: Sender<Voices>,
    pending: VecDeque<SamplerReceipt>,
    minted: u64,
    max_batch: usize,
    retry_owner: Option<Arc<()>>,
}

/// Result and returned resources for one atomic submission.
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct SamplerReceipt {
    #[field(copy)]
    seq: Seq,
    outcome: SamplerOutcome,
    commands: Vec<Command>,
}

impl SamplerReceipt {
    fn collect(receipt: Receipt<Voices>, retired: &mut RetirementRx) -> Self {
        let seq = receipt.seq();
        let (outcome, mut batch): (Outcome<Voices>, Batch<Voices>) = receipt.into();
        let mut commands = batch
            .commands
            .pop()
            .expect("invariant: one envelope")
            .commands;
        retired.collect(&mut commands);
        Self {
            seq,
            outcome,
            commands,
        }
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
    ) -> Self {
        Self {
            horizon,
            retired,
            sender,
            max_batch,
            pending: VecDeque::new(),
            minted: 0,
            retry_owner: None,
        }
    }

    #[must_use]
    pub fn available(&self) -> usize {
        self.sender.available().saturating_sub(self.pending.len())
    }

    /// Drains outcomes in execution order and returns command credits.
    pub fn receipts(&mut self) -> impl Iterator<Item = SamplerReceipt> + '_ {
        self.retired.drain();
        let retired = &mut self.retired;
        let pending = &mut self.pending;
        std::iter::from_fn(move || pending.pop_front()).chain(
            self.sender
                .receipts()
                .map(move |receipt| SamplerReceipt::collect(receipt, retired)),
        )
    }

    /// Retires receivers and collects lanes. Unread outcomes retain their credits.
    #[cfg(feature = "dfd")]
    pub fn reclaim_dfd(&mut self) -> Vec<kithara_render::LaneId> {
        for receipt in self.sender.receipts() {
            self.pending
                .push_back(SamplerReceipt::collect(receipt, &mut self.retired));
        }
        self.retired.take_lanes()
    }

    pub fn batch(&mut self) -> BatchBuilder<'_> {
        BatchBuilder {
            control: self,
            commands: Vec::new(),
        }
    }

    /// # Errors
    /// Returns the unsent commands on backpressure or shutdown.
    pub fn submit_next(&mut self, commands: Vec<Command>) -> Result<Seq, SubmitError> {
        self.batch().extend_commands(commands)?.submit_next()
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
    /// Returns the submission failure if the update cannot enter the inbox.
    pub fn set_slot(&mut self, slot: SlotId, config: SlotConfig) -> Result<Seq, SubmitError> {
        self.submit_next(vec![Command::SetSlot {
            slot,
            config: Some(config),
        }])
    }

    /// # Errors
    /// Returns the submission failure if the update cannot enter the inbox.
    pub fn unbind(&mut self, slot: SlotId) -> Result<Seq, SubmitError> {
        self.submit_next(vec![Command::Bind {
            slot,
            backing: None,
        }])
    }

    /// # Errors
    /// Returns the submission failure if the trigger cannot enter the inbox.
    pub fn trigger_next(&mut self, start: Start) -> Result<(VoiceId, Seq), SubmitError> {
        let mut batch = self.batch();
        let id = batch.start(start)?;
        Ok((id, batch.submit_next()?))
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
    /// Returns the submission failure if the stop cannot enter the inbox.
    pub fn stop_next(&mut self, voice: VoiceId) -> Result<Seq, SubmitError> {
        self.submit_next(vec![Command::Stop(voice)])
    }

    /// # Errors
    /// Returns the submission failure if the release cannot enter the inbox.
    pub fn release_next(&mut self, voice: VoiceId) -> Result<Seq, SubmitError> {
        self.submit_next(vec![Command::Release(voice)])
    }

    fn unsent(&mut self, mut commands: Vec<Command>) -> Vec<Command> {
        let starts = commands.iter_mut().filter_map(|command| match command {
            Command::Start(start) => Some(start),
            _ => None,
        });
        for start in starts {
            let owner = self.retry_owner.get_or_insert_with(|| Arc::new(()));
            start.retry_owner = Some(Arc::clone(owner));
        }
        self.retired.protect(&mut commands);
        commands
    }

    fn send(&mut self, when: When<SessionFrame>, envelope: Scheduled) -> Result<Seq, SubmitError> {
        self.retired.drain();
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
    fn foreign(&self, start: &Start) -> bool {
        start.retry_owner.as_ref().is_some_and(|owner| {
            self.control
                .retry_owner
                .as_ref()
                .is_none_or(|ours| !Arc::ptr_eq(ours, owner))
        })
    }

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
                .ok_or(SubmitError::Exhausted)?;
            self.control.minted = next;
            start.voice = VoiceId(next);
        }
        let voice = start.voice;
        self.commands.push(Command::Start(start));
        Ok(voice)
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
    /// Returns the unsent batch when the inbox is unavailable.
    pub fn submit_next(mut self) -> Result<Seq, SubmitError> {
        self.control.send(
            When::Next,
            Scheduled {
                commands: std::mem::take(&mut self.commands),
                epoch: None,
                cancel: None,
            },
        )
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
}

/// Why a batch failed before it reached the render inbox.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SubmitError {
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
    #[error("unsent starts belong to another sampler")]
    Foreign(Vec<Command>),
    #[error("voice identities exhausted")]
    Exhausted,
    #[error("command capacity is full")]
    Full(Vec<Command>),
    #[error("sampler render half is closed")]
    Closed(Vec<Command>),
}
