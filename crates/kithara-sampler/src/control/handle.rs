use kithara_command::{Batch, Receipt, SendError, Sender, Seq, When};
use kithara_signal::{FrameCount, OutputContext, SessionFrame};

use crate::{Command, VoiceId, Voices, engine::RetirementRx};

/// Control half: mints [`VoiceId`] handles, enforces the bounded horizon, and reclaims off-RT.
#[non_exhaustive]
pub struct Control {
    sender: Sender<Voices>,
    horizon: FrameCount,
    minted: u64,
    retired: RetirementRx,
}

impl Control {
    pub(crate) const fn new(
        sender: Sender<Voices>,
        horizon: FrameCount,
        retired: RetirementRx,
    ) -> Self {
        Self {
            sender,
            horizon,
            minted: 0,
            retired,
        }
    }

    delegate::delegate! {
        to self.sender {
            /// Remaining batch credits before [`SubmitError::Full`].
            #[must_use]
            pub fn available(&self) -> usize;
        }
    }

    /// Reclaims retired DFD receivers off-RT and returns retired worker lanes.
    #[cfg(feature = "dfd")]
    pub fn reclaim_dfd(&mut self) -> Vec<kithara_render::LaneId> {
        self.retired.take_lanes()
    }

    /// Drains receipts since the last check and reclaims retired DFD tails off-RT.
    pub fn receipts(&mut self) -> impl Iterator<Item = Receipt<Voices>> + '_ {
        self.retired.drain();
        self.sender.receipts()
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
        commands: Vec<Command>,
    ) -> Result<Seq, SubmitError> {
        self.retired.drain();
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
            }
            When::Deferred => return Err(SubmitError::Deferred(commands)),
            When::Next => {}
        }
        Ok(self.sender.send(
            when,
            Batch {
                basis: Vec::new(),
                commands,
            },
        )?)
    }

    /// Mints a unique [`VoiceId`] never reused by any other voice of this sampler.
    pub const fn voice(&mut self) -> VoiceId {
        self.minted = self.minted.saturating_add(1);
        VoiceId::new(self.minted)
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.retired.drain();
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
    #[error("command channel capacity is full")]
    Full(Vec<Command>),
    #[error("sampler render half is closed")]
    Closed(Vec<Command>),
}

impl From<SendError<Voices>> for SubmitError {
    fn from(error: SendError<Voices>) -> Self {
        match error {
            SendError::Full(batch) => Self::Full(batch.commands),
            SendError::Target(batch) | SendError::Closed(batch) => Self::Closed(batch.commands),
        }
    }
}
