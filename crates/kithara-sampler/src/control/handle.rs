use kithara_command::{Batch, Receipt, SendError, Sender, Seq, When};
use kithara_signal::{FrameCount, OutputContext, SessionFrame};

use crate::{Command, VoiceId, Voices, engine::RetirementRx};

type SubmitFailure = fn(Vec<Command>) -> SubmitError;

/// Control half: mints [`VoiceId`] handles, enforces the bounded horizon, and reclaims off-RT.
#[non_exhaustive]
pub struct Control {
    horizon: FrameCount,
    retired: RetirementRx,
    sender: Sender<Voices>,
    minted: u64,
    submitted: u64,
    max_batch: usize,
}

impl Control {
    pub(crate) const fn new(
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
            minted: 0,
            submitted: 0,
        }
    }

    /// Remaining command batch credits.
    #[must_use]
    pub fn available(&self) -> usize {
        self.sender.available()
    }

    /// Drains receipts since the last check and reclaims retired DFD tails off-RT.
    pub fn receipts(&mut self) -> impl Iterator<Item = Receipt<Voices>> + '_ {
        self.retired.drain();
        let retired = &mut self.retired;
        self.sender.receipts().inspect(move |receipt| {
            retired.collect(&receipt.batch().commands);
        })
    }

    /// Reclaims retired DFD receivers off-RT and returns retired worker lanes.
    #[cfg(feature = "dfd")]
    pub fn reclaim_dfd(&mut self) -> Vec<kithara_render::LaneId> {
        self.retired.take_lanes()
    }

    /// Submits `commands` as one atomic batch within the bounded forward horizon of `applied`.
    ///
    /// # Errors
    /// Returns [`SubmitError`] when the target frame is late, past horizon,
    /// deferred, full, or closed.
    pub fn submit(
        &mut self,
        applied: &OutputContext,
        when: When<SessionFrame>,
        mut commands: Vec<Command>,
    ) -> Result<Seq, SubmitError> {
        self.retired.drain();
        if commands.len() > self.max_batch {
            return Err(SubmitError::Full(commands));
        }
        let mut submitted = self.submitted;
        for command in &commands {
            match command {
                Command::Cancel(_) if when != When::Next || commands.len() != 1 => {
                    return Err(SubmitError::Cancel(commands));
                }
                Command::Start(start) => {
                    let id = start.voice().0;
                    if id <= submitted || id > self.minted {
                        return Err(SubmitError::Generation(commands));
                    }
                    submitted = id;
                }
                _ => {}
            }
        }
        match when {
            When::At(at) => {
                let end = applied.output_frames().end;
                if at < end {
                    return Err(SubmitError::Late { at, end, commands });
                }
                let limit = end + self.horizon;
                if at >= limit {
                    return Err(SubmitError::Horizon {
                        at,
                        limit,
                        commands,
                    });
                }
                commands.insert(0, Command::Epoch(applied.session_epoch()));
            }
            When::Deferred => return Err(SubmitError::Deferred(commands)),
            When::Next => {}
        }
        let batch = Batch {
            commands,
            basis: Vec::new(),
        };
        let seq = self.sender.send(when, batch).map_err(|error| {
            let (kind, mut batch): (SubmitFailure, _) = match error {
                SendError::Full(b) => (SubmitError::Full, b),
                SendError::Target(b) | SendError::Closed(b) => (SubmitError::Closed, b),
            };
            if matches!(when, When::At(_)) {
                batch.commands.remove(0);
            }
            kind(batch.commands)
        })?;
        self.submitted = submitted;
        Ok(seq)
    }

    /// Returns the next single-use generation, or `None` after the last generation.
    pub fn voice(&mut self) -> Option<VoiceId> {
        self.minted = self.minted.checked_add(1)?;
        Some(VoiceId(self.minted))
    }
}

/// Why a batch was rejected before reaching the render inbox.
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
    #[error("sampler protocol does not accept deferred batches")]
    Deferred(Vec<Command>),
    #[error("cancellation requires one immediate command")]
    Cancel(Vec<Command>),
    #[error("submit starts once in voice generation order")]
    Generation(Vec<Command>),
    #[error("command capacity is full")]
    Full(Vec<Command>),
    #[error("sampler render half is closed")]
    Closed(Vec<Command>),
}
