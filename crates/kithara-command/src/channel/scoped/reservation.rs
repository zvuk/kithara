use kithara_platform::sync::Arc;
use ringbuf::traits::Observer;

use super::{Item, ScopedSender};
use crate::{Batch, Participant, Protocol, SendError, Seq, When, channel::sender::Sent};

/// Root sequence and credit held until submitted or cancelled through its sender.
#[must_use]
#[derive(Debug)]
pub struct RootReservation<P: Protocol> {
    seq: Seq,
    batch: Batch<P>,
}

impl<R: Protocol, M: Protocol> ScopedSender<R, M> {
    pub fn cancel_root(&mut self, reserved: RootReservation<R>) {
        self.root.cancel(reserved.seq);
        drop(reserved);
    }

    /// Stages a reserved proposal; the shared decision still controls execution.
    /// # Errors
    /// Returns the batch and refunds its credit if the executor closed.
    pub fn propose_root(
        &mut self,
        reserved: RootReservation<R>,
        at: R::Clock,
        participant: Participant,
    ) -> Result<Seq, SendError<R>> {
        if self.gate.is_closed() {
            self.root.cancel(reserved.seq);
            return Err(SendError::Closed(reserved.batch));
        }
        self.root.cancel(reserved.seq);
        let projection = R::projection_when(When::At(at), &reserved.batch.commands);
        self.root.spend(
            projection,
            reserved.seq,
            &reserved.batch.basis,
            Some(Arc::clone(participant.decision())),
        );
        let seq = reserved.seq;
        self.staged.push(Item::Root(Sent {
            seq: reserved.seq,
            batch: reserved.batch,
            when: When::At(at),
            projection,
            publication: Some(participant),
        }));
        Ok(seq)
    }

    /// Holds root capacity and identity without publishing or projecting the batch.
    /// # Errors
    /// Returns the batch if the channel is closed, full, or its targets are invalid.
    pub fn reserve_root(
        &mut self,
        batch: Batch<R>,
    ) -> Result<(Seq, RootReservation<R>), SendError<R>> {
        if self.gate.is_closed() {
            return Err(SendError::Closed(batch));
        }
        if !self.root.admits(&batch) {
            return Err(SendError::Target(batch));
        }
        if self.root.available() == 0 || self.commands.vacant_len() <= self.staged.len() {
            return Err(SendError::Full(batch));
        }
        let seq = self.next;
        self.next = seq.next();
        self.root.spend(When::Next, seq, &[], None);
        Ok((seq, RootReservation { seq, batch }))
    }
}
