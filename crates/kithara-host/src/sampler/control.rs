use arc_swap::ArcSwap;
use kithara_command::Seq;
use kithara_platform::sync::Arc;
use kithara_sampler::{
    AppliedVoice, BatchBuilder, BusId, Command, SamplerControl, SamplerReceipt, Start, SubmitError,
    VoiceId,
};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use triple_buffer::{Input, Output};

use super::registration::{Applied, Request, Route, SamplerError, SamplerSnapshot, SamplerState};
use crate::{DeckId, PlayError};

struct Observation {
    id: DeckId,
    horizon: FrameCount,
    route: Arc<ArcSwap<Route>>,
    applied: Output<Option<Applied>>,
    serial: u64,
}

impl Observation {
    fn snapshot(&mut self) -> Result<SamplerSnapshot, SamplerError> {
        let route = self.route.load();
        let plan = match &**route {
            Route::Retired | Route::Abandoned => return Err(SamplerError::Retired),
            Route::Geometry(rate) => return Err(SamplerError::Geometry(*rate)),
            Route::Pool => return Err(SamplerError::Pool),
            Route::Unbound | Route::Unavailable => return Err(SamplerError::Unavailable),
            Route::Interrupted => return Err(SamplerError::Interrupted),
            Route::Ready(plan) => plan,
        };
        if plan.readiness.as_ref().is_some_and(|ready| !ready()) {
            return Err(SamplerError::Unavailable);
        }
        let observed = self
            .applied
            .read()
            .as_ref()
            .ok_or(SamplerError::Unavailable)?;
        let applied = &observed.output;
        if observed.version != plan.version
            || applied.session_epoch() != plan.epoch
            || applied.sample_rate() != plan.rate
        {
            return Err(SamplerError::Unavailable);
        }
        let end = applied.output_frames().end;
        Ok(SamplerSnapshot {
            id: self.id,
            serial: observed.serial,
            version: observed.version,
            applied: applied.clone(),
            interval: (end + plan.delivery)..(end + self.horizon),
            delivery: plan.delivery,
            horizon: self.horizon,
            graph_delay: plan.graph_delay,
            state: observed.state,
            changed_at: observed.changed_at,
            pending: self.serial != observed.serial,
            processed_blocks: observed.processed_blocks,
            interruption: plan.interruption,
            revision: plan.revision,
            projection_revision: plan.projection_revision,
            trajectory: Arc::clone(&plan.trajectory),
        })
    }

    fn ready(&mut self) -> Result<SamplerSnapshot, SamplerError> {
        let snapshot = self.snapshot()?;
        if snapshot.pending {
            return Err(SamplerError::Pending);
        }
        if snapshot.state == SamplerState::Incompatible {
            return Err(SamplerError::Incompatible);
        }
        Ok(snapshot)
    }

    fn active(&mut self) -> Result<SamplerSnapshot, SamplerError> {
        let snapshot = self.ready()?;
        if snapshot.state != SamplerState::Running {
            return Err(SamplerError::Inactive(snapshot.state));
        }
        Ok(snapshot)
    }
}

/// Identifies a cancellable batch within one sampler registration.
#[derive(Clone, Copy, Debug, Eq, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct SamplerTarget {
    registration: DeckId,
    #[field(get, copy)]
    seq: Seq,
}

struct Scheduled {
    seq: Seq,
    at: SessionFrame,
    epoch: SessionEpoch,
    serial: u64,
}

/// The single producer. It holds no graph, processor, or session owner.
#[non_exhaustive]
pub struct HostedSampler {
    pub(super) host_id: DeckId,
    control: SamplerControl,
    observation: Observation,
    request: Input<Option<Request>>,
    scheduled: Vec<Scheduled>,
}

impl HostedSampler {
    pub(super) fn new(
        host_id: DeckId,
        id: DeckId,
        control: SamplerControl,
        route: Arc<ArcSwap<Route>>,
        applied: Output<Option<Applied>>,
        request: Input<Option<Request>>,
    ) -> Self {
        Self {
            host_id,
            observation: Observation {
                id,
                horizon: control.horizon(),
                route,
                applied,
                serial: 0,
            },
            control,
            request,
            scheduled: Vec::new(),
        }
    }

    pub(super) fn release_id(&self) -> Result<DeckId, PlayError> {
        match **self.observation.route.load() {
            Route::Unbound => Err(PlayError::NotReady),
            Route::Retired | Route::Abandoned | Route::Geometry(_) | Route::Pool => {
                Err(PlayError::Closed)
            }
            _ => Ok(self.observation.id),
        }
    }

    delegate::delegate! {
        to self.control {
            #[must_use]
            pub fn buses(&self) -> &[BusId];

            #[must_use]
            pub fn bus(&self, index: usize) -> Option<BusId>;
        }
    }

    /// # Errors
    /// Returns a typed interruption, unavailable clock, or retired registration.
    pub fn snapshot(&mut self) -> Result<SamplerSnapshot, SamplerError> {
        self.observation.snapshot()
    }

    fn request(&mut self, state: SamplerState) -> Result<(), SamplerError> {
        let snapshot = self.observation.ready()?;
        if snapshot.state == state {
            return Ok(());
        }
        self.observation.serial = self.observation.serial.wrapping_add(1);
        self.request.write(Some(Request {
            epoch: snapshot.applied.session_epoch(),
            version: snapshot.version,
            state,
            serial: self.observation.serial,
        }));
        Ok(())
    }

    /// Freezes voices and refuses queued work at the next block.
    ///
    /// # Errors
    /// Refuses a pending transition or an invalid registration or output.
    pub fn pause(&mut self) -> Result<(), SamplerError> {
        self.request(SamplerState::Paused)
    }

    /// Rejoins the applied axis. Stopped or interrupted voices stay silent.
    ///
    /// # Errors
    /// Refuses pending transitions, invalid output, and incompatible PCM.
    pub fn resume(&mut self) -> Result<(), SamplerError> {
        self.request(SamplerState::Running)
    }

    /// Stops all voices and refuses queued work at the next block.
    ///
    /// # Errors
    /// Refuses a pending transition or an invalid registration or output.
    pub fn stop(&mut self) -> Result<(), SamplerError> {
        self.request(SamplerState::Stopped)
    }

    pub fn batch(&mut self) -> SamplerBatch<'_> {
        SamplerBatch {
            batch: self.control.batch(),
            observation: &mut self.observation,
            scheduled: &mut self.scheduled,
        }
    }

    /// Cancels only a mutable target. Wait for its stale receipt before replacing it.
    ///
    /// # Errors
    /// Returns the output, frontier, epoch, or channel refusal.
    pub fn cancel(&mut self, batch: SamplerTarget) -> Result<Seq, SamplerError> {
        let current = self.observation.active()?;
        if batch.registration != current.id {
            return Err(SamplerError::Foreign);
        }
        let target = self
            .scheduled
            .iter()
            .find(|item| item.seq == batch.seq)
            .ok_or(SamplerError::Committed)?;
        if target.epoch != current.applied.session_epoch() {
            return Err(SamplerError::Epoch);
        }
        if target.serial != self.observation.serial || target.at < current.interval.start {
            return Err(SamplerError::Committed);
        }
        Ok(self.control.cancel(batch.seq)?)
    }

    /// Drains command credits and resources off the callback.
    pub fn receipts(&mut self) -> impl Iterator<Item = SamplerReceipt> + '_ {
        let scheduled = &mut self.scheduled;
        self.control.receipts().inspect(move |receipt| {
            scheduled.retain(|item| item.seq != receipt.seq());
        })
    }
}

impl Drop for HostedSampler {
    fn drop(&mut self) {
        self.observation.route.rcu(|current| {
            if current.terminal() {
                Arc::clone(current)
            } else {
                Arc::new(Route::Abandoned)
            }
        });
    }
}

/// One atomic voice batch for a fixed resident bank.
#[non_exhaustive]
pub struct SamplerBatch<'control> {
    batch: BatchBuilder<'control>,
    observation: &'control mut Observation,
    scheduled: &'control mut Vec<Scheduled>,
}

impl SamplerBatch<'_> {
    delegate::delegate! {
        to self.batch {
            /// # Errors
            /// Refuses foreign or exhausted identities.
            pub fn start(&mut self, start: Start) -> Result<VoiceId, SubmitError>;
            /// # Errors
            /// Refuses foreign or exhausted identities.
            pub fn start_replacing(&mut self, start: Start, previous: AppliedVoice) -> Result<VoiceId, SubmitError>;
            /// # Errors
            /// Refuses bank changes, streams, or foreign starts.
            #[call(push_resident)]
            pub fn push(&mut self, command: Command) -> Result<(), SubmitError>;
        }
    }

    /// # Errors
    /// Refuses an inactive registration, invalid output, or a full inbox.
    pub fn submit_next(self) -> Result<Seq, SamplerError> {
        let snapshot = self.observation.active()?;
        Ok(self
            .batch
            .submit_next_in(snapshot.applied.session_epoch())?)
    }

    /// Checks the current lead, generation and accepted projection again at send.
    ///
    /// # Errors
    /// Refuses stale plans, missed deadlines, horizon violations, or channel failures.
    pub fn submit_at(
        self,
        plan: &SamplerSnapshot,
        at: SessionFrame,
    ) -> Result<SamplerTarget, SamplerError> {
        let current = self.observation.snapshot()?;
        if current.id != plan.id {
            return Err(SamplerError::Foreign);
        }
        let epoch = current.applied.session_epoch();
        if epoch != plan.applied.session_epoch() {
            return Err(SamplerError::Epoch);
        }
        if current.revision != plan.revision
            || current.projection_revision != plan.projection_revision
            || current.version != plan.version
            || current.serial != plan.serial
        {
            return Err(SamplerError::Revision);
        }
        if current.pending {
            return Err(SamplerError::Pending);
        }
        if current.state != SamplerState::Running {
            return Err(SamplerError::Inactive(current.state));
        }
        if at < current.interval.start {
            return Err(SamplerError::MissedDeadline {
                at,
                earliest: current.interval.start,
            });
        }
        let seq = self.batch.submit_at(&current.applied, at)?;
        self.scheduled.push(Scheduled {
            seq,
            at,
            epoch,
            serial: self.observation.serial,
        });
        Ok(SamplerTarget {
            registration: current.id,
            seq,
        })
    }
}
