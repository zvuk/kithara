use std::{num::NonZeroU32, ops::Range};

use arc_swap::ArcSwap;
use kithara_command::{ScopeId, Seq, Ticket};
use kithara_config::ConfigOwner;
use kithara_platform::sync::Arc;
use kithara_sampler::{Sampler, SamplerRender, SubmitError};
use kithara_signal::{FrameCount, OutputContext, SessionEpoch, SessionFrame};
use kithara_sync::TempoTrajectory;
use kithara_warp::{BeatGrid, MapAxis};
use triple_buffer::{Input, Output, triple_buffer};

use super::{
    control::HostedSampler,
    node::{Processor, SamplerNode},
};
use crate::{
    DeckId, Host, HostCommand, HostOwner, InterruptionKind, PlayError,
    session::{
        SessionError,
        context::OutputReadiness,
        state::{OutputPhase, SessionState},
    },
};

/// Playback as applied by the session processor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SamplerState {
    Running,
    Paused,
    Stopped,
    Interrupted,
    Incompatible,
}

/// Applied output and the accepted projection for one registration.
/// The command interval excludes its end. Graph delay affects PCM after admission.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct SamplerSnapshot {
    #[field(skip)]
    pub(super) id: DeckId,
    #[field(skip)]
    pub(super) serial: u64,
    #[field(skip)]
    pub(super) version: u64,
    pub(super) applied: OutputContext,
    pub(super) interval: Range<SessionFrame>,
    #[field(get, copy)]
    pub(super) delivery: FrameCount,
    #[field(get, copy)]
    pub(super) horizon: FrameCount,
    #[field(get, copy)]
    pub(super) graph_delay: FrameCount,
    #[field(get, copy)]
    pub(super) state: SamplerState,
    #[field(get, copy)]
    pub(super) changed_at: SessionFrame,
    #[field(get, copy)]
    pub(super) pending: bool,
    #[field(get, copy)]
    pub(super) interruption: Option<InterruptionKind>,
    #[field(get, copy)]
    pub(super) revision: Option<(SessionEpoch, Seq)>,
    #[field(get, copy)]
    pub(super) projection_revision: u64,
    #[field(skip)]
    pub(super) trajectory: Arc<TempoTrajectory>,
}

impl SamplerSnapshot {
    /// Accepted beat and frame mapping, including changes before render commitment.
    #[must_use]
    pub fn trajectory(&self) -> &TempoTrajectory {
        &self.trajectory
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SamplerError {
    #[error("the Host retired this sampler")]
    Retired,
    #[error("no applied session output is available")]
    Unavailable,
    #[error("prepare a fresh resident bank at the output rate with stereo capacity")]
    Incompatible,
    #[error("the bank must support stereo output at {0} Hz")]
    Geometry(NonZeroU32),
    #[error("the output is interrupted")]
    Interrupted,
    #[error("the sampler is {0:?}")]
    Inactive(SamplerState),
    #[error("a lifecycle request awaits its output block")]
    Pending,
    #[error("the snapshot or cancellation target belongs to another sampler")]
    Foreign,
    #[error("the session epoch changed")]
    Epoch,
    #[error("the accepted tempo projection or playback state changed")]
    Revision,
    #[error("frame {at:?} precedes the delivery frontier {earliest:?}")]
    MissedDeadline {
        at: SessionFrame,
        earliest: SessionFrame,
    },
    #[error("the command is outside the cancellation frontier")]
    Committed,
    #[error(transparent)]
    Submit(#[from] SubmitError),
    #[error(transparent)]
    Host(#[from] PlayError),
}

#[derive(Clone, Copy)]
pub(super) struct Request {
    pub(super) version: u64,
    pub(super) epoch: SessionEpoch,
    pub(super) state: SamplerState,
    pub(super) serial: u64,
}

#[derive(Clone)]
pub(super) struct Applied {
    pub(super) version: u64,
    pub(super) output: OutputContext,
    pub(super) state: SamplerState,
    pub(super) changed_at: SessionFrame,
    pub(super) serial: u64,
}

pub(super) enum Route {
    Unbound,
    Retired,
    /// The producer dropped its handle. The owner retires the registration.
    Abandoned,
    Geometry(NonZeroU32),
    Unavailable,
    Interrupted,
    Ready(Plan),
}

pub(super) struct Plan {
    pub(super) readiness: Option<OutputReadiness>,
    pub(super) version: u64,
    pub(super) epoch: SessionEpoch,
    pub(super) rate: NonZeroU32,
    pub(super) delivery: FrameCount,
    pub(super) graph_delay: FrameCount,
    pub(super) revision: Option<(SessionEpoch, Seq)>,
    pub(super) projection_revision: u64,
    pub(super) trajectory: Arc<TempoTrajectory>,
    pub(super) interruption: Option<InterruptionKind>,
}

impl Route {
    fn current<T, S>(session: &SessionState<T, S>, version: u64) -> Self {
        if session.sampler_interruption == Some(InterruptionKind::Began) {
            return Self::Interrupted;
        }
        let MapAxis::Session(axis) = session.root.grid().axis() else {
            return Self::Unavailable;
        };
        let Some(graph) = &session.ctx else {
            return Self::Unavailable;
        };
        if session.output_phase != OutputPhase::Running
            || session.stream.is_none()
            || session.reserved_session_grid.is_some()
            || !graph.has_session_clock()
            || graph.readiness.as_ref().is_some_and(|ready| !ready())
        {
            return Self::Unavailable;
        }
        let Some(trajectory) = session.timeline.trajectory_on(axis) else {
            return Self::Unavailable;
        };
        let delay = session
            .output
            .limiter_at(*session.settings.config())
            .latency_frames(axis.sample_rate());
        Self::Ready(Plan {
            readiness: graph.readiness.clone(),
            version,
            epoch: axis.epoch(),
            rate: axis.sample_rate(),
            delivery: session.deck_delivery(),
            graph_delay: FrameCount::new(delay),
            projection_revision: session.timeline.projection_revision(),
            revision: session
                .timeline
                .tempo_revision()
                .filter(|(epoch, _)| *epoch == axis.epoch()),
            trajectory: Arc::clone(trajectory),
            interruption: session.sampler_interruption,
        })
    }

    pub(super) fn terminal(&self) -> bool {
        matches!(self, Self::Retired | Self::Abandoned)
    }

    fn unchanged(&self, next: &Self) -> bool {
        if self.terminal() {
            return true;
        }
        match (self, next) {
            (Self::Unavailable, Self::Unavailable) | (Self::Interrupted, Self::Interrupted) => true,
            (Self::Ready(old), Self::Ready(new)) => {
                old.version == new.version
                    && old.epoch == new.epoch
                    && old.rate == new.rate
                    && old.delivery == new.delivery
                    && old.graph_delay == new.graph_delay
                    && old.revision == new.revision
                    && old.projection_revision == new.projection_revision
                    && old.interruption == new.interruption
                    && Arc::ptr_eq(&old.trajectory, &new.trajectory)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Binding {
    pub(super) scope: ScopeId,
    pub(super) version: u64,
    pub(super) interrupted: bool,
}

pub(crate) struct SamplerPort {
    route: Arc<ArcSwap<Route>>,
    binding: Input<Option<Binding>>,
}

impl SamplerPort {
    pub(crate) fn bind(
        mut self,
        scope: ScopeId,
        interruption: Option<InterruptionKind>,
    ) -> SamplerLink {
        let binding = Binding {
            scope,
            version: 0,
            interrupted: interruption == Some(InterruptionKind::Began),
        };
        self.binding.write(Some(binding));
        self.route.rcu(|current| {
            if current.terminal() {
                Arc::clone(current)
            } else {
                Arc::new(Route::Unavailable)
            }
        });
        SamplerLink {
            binding,
            port: self,
        }
    }
}

pub(crate) struct SamplerLink {
    binding: Binding,
    port: SamplerPort,
}

impl SamplerLink {
    pub(crate) fn abandoned(&self) -> bool {
        matches!(**self.port.route.load(), Route::Abandoned)
    }

    pub(crate) fn interrupt(&mut self, kind: InterruptionKind) {
        self.binding.version = self.binding.version.wrapping_add(1);
        self.binding.interrupted = kind == InterruptionKind::Began;
        self.port.binding.write(Some(self.binding));
    }

    pub(crate) fn publish<T, S>(&self, session: &SessionState<T, S>) {
        let next = Arc::new(Route::current(session, self.binding.version));
        self.port.route.rcu(|current| {
            if current.terminal() || current.unchanged(&next) {
                Arc::clone(current)
            } else {
                Arc::clone(&next)
            }
        });
    }

    pub(crate) fn retire(&self) {
        self.port.route.store(Arc::new(Route::Retired));
    }

    pub(crate) fn retired(&self) -> bool {
        matches!(**self.port.route.load(), Route::Retired)
    }

    pub(crate) const fn scope(&self) -> ScopeId {
        self.binding.scope
    }
}

/// A single transfer from the caller to the session owner.
#[non_exhaustive]
pub struct SamplerRegistration {
    pub(crate) id: DeckId,
    render: SamplerRender,
    publish: Input<Option<Applied>>,
    requests: Output<Option<Request>>,
    bindings: Output<Option<Binding>>,
    port: SamplerPort,
}

impl SamplerRegistration {
    pub(crate) fn attach(
        self,
        rate: NonZeroU32,
    ) -> Result<(SamplerNode, SamplerPort), SessionError> {
        if !self.render.supports_stereo(rate) {
            self.port.route.store(Arc::new(Route::Geometry(rate)));
            return Err(SessionError::Graph(
                SamplerError::Geometry(rate).to_string(),
            ));
        }
        let processor = Processor::new(
            rate,
            self.render,
            self.publish,
            self.requests,
            self.bindings,
        );
        Ok((SamplerNode::new(processor), self.port))
    }

    pub(super) fn prepare(
        host: DeckId,
        id: DeckId,
        sampler: Sampler,
    ) -> Result<(Self, HostedSampler), SamplerError> {
        let (control, render) = sampler.split_resident().ok_or(SamplerError::Incompatible)?;
        let (publish, applied) = triple_buffer(&None);
        let (request, requests) = triple_buffer(&None);
        let (binding, bindings) = triple_buffer(&None);
        let route = Arc::new(ArcSwap::from_pointee(Route::Unbound));
        let registration = Self {
            id,
            render,
            publish,
            requests,
            bindings,
            port: SamplerPort {
                route: Arc::clone(&route),
                binding,
            },
        };
        Ok((
            registration,
            HostedSampler::new(host, id, control, route, applied, request),
        ))
    }
}

impl<S: Send + Sync + 'static, O: HostOwner<S>> Host<S, O> {
    /// Attaches one prepared bank and answers after the owner applies it. The
    /// registration ticket carries a refusal; the producer's snapshot names the
    /// required rate for a geometry refusal. A caller that cannot wait for the
    /// owner must use `post_sampler` and await its ticket. A dropped producer
    /// makes the owner close its registration at the next eligible pass; the
    /// scope returns after the output acknowledges the closure.
    ///
    /// # Errors
    /// Refuses incompatible banks, pending work, and Host registration failures.
    pub fn insert_sampler(&mut self, sampler: Sampler) -> Result<HostedSampler, SamplerError> {
        if !self.dispatcher.can_wait_for_owner() {
            return Err(SamplerError::Host(PlayError::NotReady));
        }
        let (mut handle, ticket) = self.post_sampler(sampler)?;
        if let Err(error) = crate::session::protocol::settle(ticket) {
            if let Err(geometry @ SamplerError::Geometry(_)) = handle.snapshot() {
                return Err(geometry);
            }
            return Err(PlayError::from(error).into());
        }
        Ok(handle)
    }

    /// Posts a bank without blocking the owner. Await the ticket before use:
    /// it carries a registration refusal. A geometry refusal also names the
    /// required rate through the producer's snapshot. A dropped producer makes
    /// the owner close its registration at the next eligible pass; the scope
    /// returns after the output acknowledges the closure.
    ///
    /// # Errors
    /// Refuses unprepared banks and posts that the owner cannot take.
    pub fn post_sampler(
        &mut self,
        sampler: Sampler,
    ) -> Result<(HostedSampler, Ticket<PlayError>), SamplerError> {
        let (registration, handle) =
            SamplerRegistration::prepare(self.id(), self.deck_id()?, sampler)?;
        let ticket = self.send(HostCommand::RegisterSampler(Box::new(registration)).into())?;
        Ok((handle, ticket))
    }

    /// Posts a release. The ticket settles after scope retirement.
    /// Browser callers must await the ticket without blocking the owner.
    /// The owner refuses a release that its output cannot acknowledge, so a
    /// suspended output keeps its registration until it runs again.
    ///
    /// # Errors
    /// Rejects a foreign, unbound, refused or retired registration.
    pub fn remove_sampler(
        &mut self,
        sampler: &HostedSampler,
    ) -> Result<Ticket<PlayError>, PlayError> {
        if sampler.host_id != self.id() {
            return Err(PlayError::ForeignSession);
        }
        self.send(HostCommand::Release(sampler.release_id()?).into())
    }
}
