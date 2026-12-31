use std::num::NonZeroU32;

use kithara_bufpool::HasPool;
use kithara_command::{Outcome, Port as _, Receipt, Rejection, SendError, Seq, When};
use kithara_config::ConfigOwner;
use kithara_events::EventBus;
use kithara_play::PlayError;
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_warp::MapAxis;

use super::{
    capacity::{CycleLimits, Reservation},
    command::{EditHeader, Operation, encode, stage_frame},
    event::{Binding, CycleEvent, CycleFault, CycleId, CycleReject, CycleRevision, CycleState},
    launch::{launch_window, resolve_launch, validate_bindings},
    observation::CycleObservation,
    snapshot::CycleSnapshot,
};
use crate::{
    PassClock,
    consts::CYCLE_MAX_BLOCK_FALLBACK,
    session::{
        queue::{HostPart, HostProtocol},
        state::{SessionState, ensure_ctx},
        transport::TransportProcessError,
    },
};

/// What a caller asks the owner to do with one cycle.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum CycleEdit {
    /// Starts a cycle at the first `origin + k * grid` beat the launch window admits.
    Install {
        snapshot: CycleSnapshot,
        bindings: Vec<Binding>,
        origin: f64,
        grid: Option<f64>,
    },
    /// Swaps the snapshot of a cycle. The period, the phase and the bindings stay.
    Replace {
        cycle: CycleId,
        expected: CycleRevision,
        snapshot: CycleSnapshot,
    },
    Pause {
        cycle: CycleId,
        expected: CycleRevision,
    },
    Resume {
        cycle: CycleId,
        expected: CycleRevision,
    },
    Clear {
        cycle: CycleId,
        expected: CycleRevision,
    },
}

impl CycleEdit {
    fn cycle(&self) -> Option<CycleId> {
        match self {
            Self::Install { .. } => None,
            Self::Replace { cycle, .. }
            | Self::Pause { cycle, .. }
            | Self::Resume { cycle, .. }
            | Self::Clear { cycle, .. } => Some(*cycle),
        }
    }
}

/// One cycle request with the bus that reports its outcome.
pub struct CycleRequest {
    edit: CycleEdit,
    bus: EventBus,
}

impl CycleRequest {
    /// A request whose outcome the owner reports on `bus`.
    #[must_use]
    pub fn new(edit: CycleEdit, bus: EventBus) -> Self {
        Self { edit, bus }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Launching,
    Running,
    Paused,
    Clearing,
    Faulted,
}

impl Phase {
    const fn projects(self) -> bool {
        matches!(self, Self::Launching | Self::Running)
    }
}

#[derive(Clone)]
struct Pending {
    seq: Seq,
    header: EditHeader,
    bus: EventBus,
}

#[derive(Clone)]
struct Launch {
    snapshot: CycleSnapshot,
    bindings: Vec<Binding>,
    origin: f64,
    grid: Option<f64>,
}

struct Record {
    cycle: CycleId,
    generation: u32,
    epoch: SessionEpoch,
    phase: Phase,
    revision: CycleRevision,
    period: f64,
    origin: f64,
    events: usize,
    bindings: Vec<Binding>,
    lead: u32,
    bus: EventBus,
    pending: Option<Pending>,
    reported: Option<(CycleState, CycleRevision, Option<CycleRevision>)>,
    reported_fault: Option<CycleFault>,
}

impl Pending {
    fn new(seq: Seq, header: EditHeader, bus: &EventBus) -> Self {
        Self {
            seq,
            header,
            bus: EventBus::clone(bus),
        }
    }
}

enum Deferred {
    Launch {
        cycle: CycleId,
        launch: Launch,
        bus: EventBus,
    },
    Resume {
        cycle: CycleId,
        lead: u32,
        bus: EventBus,
    },
}

/// The cycles the owner tracks from admission to settlement.
#[derive(Default)]
pub(crate) struct CycleLedger {
    records: Vec<Record>,
    deferred: Vec<Deferred>,
    reservation: Reservation,
    next_id: u32,
    next_generation: u32,
}

impl CycleLedger {
    /// The cycles that need the output to run: the deferred requests, the
    /// projecting cycles and the cycles with an edit in flight.
    pub(crate) fn demand(&self) -> usize {
        self.deferred.len()
            + self
                .records
                .iter()
                .filter(|record| record.phase.projects() || record.pending.is_some())
                .count()
    }

    /// The greatest lead of the cycles that project or resume, in frames.
    pub(crate) fn tempo_lead(&self) -> u32 {
        let resuming = |pending: &Pending| pending.header.operation == Operation::Resume;
        let projecting = |record: &Record| {
            record.pending.as_ref().is_some_and(resuming)
                || !matches!(
                    record.phase,
                    Phase::Paused | Phase::Clearing | Phase::Faulted
                )
        };
        self.deferred
            .iter()
            .filter_map(|deferred| match deferred {
                Deferred::Launch { launch, .. } => Some(cycle_lead(&launch.bindings)),
                Deferred::Resume { lead, .. } => Some(*lead),
            })
            .chain(
                self.records
                    .iter()
                    .filter(projecting)
                    .map(|record| record.lead),
            )
            .max()
            .unwrap_or(0)
    }
}

fn cycle_lead(bindings: &[Binding]) -> u32 {
    bindings
        .iter()
        .map(|binding| binding.lead)
        .max()
        .unwrap_or(0)
}

fn refused(error: SendError<HostProtocol>) -> CycleReject {
    match error {
        SendError::Full(_) => CycleReject::Capacity {
            resource: "root batches",
            required: 1,
            available: 0,
        },
        _ => CycleReject::Unanswered,
    }
}

fn rejected(reason: Rejection<TransportProcessError>) -> CycleReject {
    match reason {
        Rejection::Late => CycleReject::Late,
        Rejection::Aborted => CycleReject::Aborted,
        Rejection::Unanswered => CycleReject::Unanswered,
        Rejection::Refused(_) => CycleReject::Refused,
        Rejection::Stale => CycleReject::StaleRevision,
    }
}

/// Settles the root receipt of one cycle batch and returns whether the
/// receipt was one. Each accepted edit settles exactly once: with the first
/// frame it owns, or with its typed rejection.
pub(crate) fn settle_cycle_receipt<T, S>(
    state: &mut SessionState<T, S>,
    receipt: &Receipt<HostProtocol>,
) -> bool {
    let commands = &receipt.batch().commands;
    if commands.is_empty()
        || !commands
            .iter()
            .all(|part| matches!(part, HostPart::Cycle(_)))
    {
        return false;
    }
    let settled = state.cycles.records.iter().position(|record| {
        record
            .pending
            .as_ref()
            .is_some_and(|pending| pending.seq == receipt.seq())
    });
    let Some(index) = settled else {
        return true;
    };
    let Some(pending) = state.cycles.records[index].pending.take() else {
        return true;
    };
    let outcome = match receipt.outcome() {
        Outcome::Applied { .. } => Ok(pending.header.target),
        Outcome::Rejected(reason) => Err(rejected(*reason)),
    };
    let done = state.cycle_settle(index, &pending, outcome.is_ok());
    if done {
        state.cycle_retire(index, true);
    }
    pending.bus.publish(CycleEvent::Settled {
        cycle: pending.header.cycle,
        revision: pending.header.revision,
        outcome,
    });
    true
}

#[derive(Clone, Copy)]
struct Admission {
    limits: CycleLimits,
    clock: Option<PassClock>,
    epoch: Option<SessionEpoch>,
    scope: u64,
}

enum Attempt {
    Deferred(CycleId),
    Sent(CycleId, Seq),
}

/// Reports the outcome of one request on its bus. `named` is the cycle the
/// request named, or `None` for an install. Returns the admitted sequence.
fn report(
    bus: &EventBus,
    named: Option<CycleId>,
    outcome: Result<Attempt, CycleReject>,
) -> Option<Seq> {
    match outcome {
        Ok(Attempt::Sent(cycle, seq)) => {
            bus.publish(CycleEvent::Admitted {
                cycle,
                seq: Some(seq),
            });
            Some(seq)
        }
        Ok(Attempt::Deferred(cycle)) => {
            bus.publish(CycleEvent::Admitted { cycle, seq: None });
            None
        }
        Err(reason) => {
            bus.publish(CycleEvent::Refused {
                cycle: named,
                reason,
            });
            None
        }
    }
}

impl<T, S> SessionState<T, S> {
    fn cycle_admission(&mut self) -> Admission {
        let epoch = self
            .transport_observation
            .as_mut()
            .map(|view| view.read().session_grid().epoch());
        Admission {
            limits: self.cycle_limits(),
            clock: self.iteration_clock,
            epoch,
            scope: u64::from(self.root.id()),
        }
    }

    fn cycle_limits(&self) -> CycleLimits {
        CycleLimits::new(
            self.settings.config().sample_rate().get(),
            self.requested_max_block_frames
                .map_or(CYCLE_MAX_BLOCK_FALLBACK, NonZeroU32::get),
        )
    }

    fn cycle_record(
        &self,
        epoch: Option<SessionEpoch>,
        cycle: CycleId,
        expected: CycleRevision,
    ) -> Result<usize, CycleReject> {
        let index = self
            .cycles
            .records
            .iter()
            .position(|record| record.cycle == cycle)
            .ok_or(CycleReject::Unknown)?;
        let record = &self.cycles.records[index];
        if epoch != Some(record.epoch) {
            return Err(CycleReject::StaleEpoch);
        }
        if record.phase == Phase::Faulted {
            return Err(CycleReject::Faulted);
        }
        if record.revision != expected {
            return Err(CycleReject::StaleRevision);
        }
        if record.pending.is_some() || record.phase == Phase::Clearing {
            return Err(CycleReject::Busy);
        }
        Ok(index)
    }

    /// Removes the record of a cycle and frees its storage. `ack` also
    /// retires the cycle on the transport.
    fn cycle_retire(&mut self, index: usize, ack: bool) {
        let record = self.cycles.records.remove(index);
        self.cycles.reservation.release(
            self.cycle_limits(),
            record.period,
            record.events,
            &record.bindings,
        );
        if ack {
            self.cycle_post(
                Operation::Ack,
                (record.cycle, record.generation, record.epoch),
            );
        }
    }

    /// Stops every cycle that is not faulted for an output interruption.
    pub(crate) fn interrupt_cycles(&mut self) {
        let keys: Vec<(CycleId, u32, SessionEpoch)> = self
            .cycles
            .records
            .iter()
            .filter(|record| record.phase != Phase::Faulted)
            .map(|record| (record.cycle, record.generation, record.epoch))
            .collect();
        for key in keys {
            self.cycle_post(Operation::Interrupt, key);
        }
    }

    /// Posts an edit that waits for no frame. The transport is gone or full
    /// when the post fails; the cycle then ends with the next axis.
    fn cycle_post(&mut self, operation: Operation, key: (CycleId, u32, SessionEpoch)) {
        let Ok(header) = EditHeader::try_new(
            operation,
            key,
            CycleRevision::first(),
            SessionFrame::new(0),
            None,
        ) else {
            return;
        };
        if let Some(channel) = self.channel.as_mut()
            && let Err(error) = channel.send(When::Next, encode(header, None, &[]))
        {
            tracing::trace!(?error, "a cycle edit did not reach the transport");
        }
    }

    /// Applies a settled edit to its record. Returns whether the record
    /// ends: a clearing, a faulted or a refused install.
    fn cycle_settle(&mut self, index: usize, pending: &Pending, applied: bool) -> bool {
        let record = &mut self.cycles.records[index];
        let mut replaced = None;
        match pending.header.operation {
            Operation::Install | Operation::Resume if applied => record.phase = Phase::Running,
            Operation::Pause if applied => record.phase = Phase::Paused,
            Operation::Clear if applied => record.phase = Phase::Clearing,
            Operation::Replace if applied => {
                replaced = Some(record.events);
                record.events = usize::from(pending.header.events);
                record.revision = pending.header.revision;
            }
            _ => {}
        }
        let phase = record.phase;
        if pending.header.operation == Operation::Replace {
            let events = replaced.unwrap_or(usize::from(pending.header.events));
            let bindings = self.cycles.records[index].bindings.clone();
            let limits = self.cycle_limits();
            self.cycles
                .reservation
                .shrink(limits, pending.header.period, events, &bindings);
        }
        matches!(phase, Phase::Clearing | Phase::Faulted)
            || (!applied && pending.header.operation == Operation::Install)
    }
}

impl<T, S: HasPool<f32> + Send + Sync + 'static> SessionState<T, S> {
    /// Admits one cycle request on the owner. The bus of the request reports
    /// the admission or the typed refusal.
    pub(crate) fn apply_cycle(&mut self, request: CycleRequest) -> Result<Option<Seq>, PlayError> {
        let CycleRequest { edit, bus } = request;
        Ok(self.cycle_admit(edit, &bus))
    }

    fn cycle_admit(&mut self, edit: CycleEdit, bus: &EventBus) -> Option<Seq> {
        let named = edit.cycle();
        let waiting = matches!(edit, CycleEdit::Install { .. } | CycleEdit::Resume { .. });
        if self.iteration_clock.is_none() && waiting && self.ctx.is_none() {
            let _ = ensure_ctx(self);
        }
        let admission = self.cycle_admission();
        let outcome = match edit {
            CycleEdit::Install {
                snapshot,
                bindings,
                origin,
                grid,
            } => self.cycle_install(
                admission,
                Launch {
                    snapshot,
                    bindings,
                    origin,
                    grid,
                },
                bus,
            ),
            CycleEdit::Replace {
                cycle,
                expected,
                snapshot,
            } => self.cycle_replace(admission, cycle, expected, &snapshot, bus),
            CycleEdit::Pause { cycle, expected } => {
                self.cycle_lifecycle(admission, cycle, expected, Operation::Pause, bus)
            }
            CycleEdit::Resume { cycle, expected } => {
                self.cycle_resume(admission, cycle, expected, bus)
            }
            CycleEdit::Clear { cycle, expected } => {
                self.cycle_lifecycle(admission, cycle, expected, Operation::Clear, bus)
            }
        };
        report(bus, named, outcome)
    }

    fn cycle_install(
        &mut self,
        admission: Admission,
        launch: Launch,
        bus: &EventBus,
    ) -> Result<Attempt, CycleReject> {
        validate_bindings(&launch.bindings)?;
        let snapshot = &launch.snapshot;
        let (period, events) = (snapshot.period(), snapshot.events().len());
        self.cycles
            .reservation
            .reserve(admission.limits, period, events, &launch.bindings)?;
        let id = self.cycles.next_id;
        self.cycles.next_id = id.checked_add(1).ok_or(CycleReject::Overflow)?;
        let cycle = CycleId::scoped(admission.scope, id);
        match admission.clock {
            None => {
                self.cycles.deferred.push(Deferred::Launch {
                    cycle,
                    launch,
                    bus: EventBus::clone(bus),
                });
                Ok(Attempt::Deferred(cycle))
            }
            Some(_) => {
                let sent = self.cycle_launch(admission, &launch, bus, cycle);
                if sent.is_err() {
                    self.cycles.reservation.release(
                        admission.limits,
                        period,
                        events,
                        &launch.bindings,
                    );
                }
                sent.map(|seq| Attempt::Sent(cycle, seq))
            }
        }
    }

    /// Resolves the launch on the committed tempo map and stages it. The
    /// edit carries the resolved beat, so the transport verifies it.
    fn cycle_launch(
        &mut self,
        admission: Admission,
        launch: &Launch,
        bus: &EventBus,
        cycle: CycleId,
    ) -> Result<Seq, CycleReject> {
        let (Some(clock), Some(epoch)) = (admission.clock, admission.epoch) else {
            return Err(CycleReject::Untimed);
        };
        let MapAxis::Session(axis) = self.root.grid().axis() else {
            return Err(CycleReject::StaleProjection);
        };
        let Some(trajectory) = self.timeline.trajectory_on(axis) else {
            return Err(CycleReject::StaleProjection);
        };
        let lead = cycle_lead(&launch.bindings);
        let resolved = resolve_launch(
            trajectory,
            launch.origin,
            launch.grid,
            launch_window(clock.now, clock.delivery, lead),
        )?;
        let generation = self.cycles.next_generation;
        self.cycles.next_generation = generation.checked_add(1).ok_or(CycleReject::Overflow)?;
        let revision = CycleRevision::first();
        let (period, events) = (launch.snapshot.period(), launch.snapshot.events().len());
        let shape = (period, resolved.beat, events, launch.bindings.len());
        let key = (cycle, generation, epoch);
        let header = EditHeader::try_new(
            Operation::Install,
            key,
            revision,
            resolved.frame,
            Some(shape),
        )?;
        let seq = self.cycle_send(header, Some(&launch.snapshot), &launch.bindings, lead)?;
        let pending = Pending::new(seq, header, bus);
        self.cycles.records.push(Record {
            cycle,
            generation,
            epoch,
            phase: Phase::Launching,
            revision,
            period,
            origin: resolved.beat,
            events,
            bindings: launch.bindings.clone(),
            lead,
            bus: EventBus::clone(bus),
            pending: Some(pending),
            reported: None,
            reported_fault: None,
        });
        Ok(seq)
    }

    fn cycle_replace(
        &mut self,
        admission: Admission,
        cycle: CycleId,
        expected: CycleRevision,
        snapshot: &CycleSnapshot,
        bus: &EventBus,
    ) -> Result<Attempt, CycleReject> {
        let index = self.cycle_record(admission.epoch, cycle, expected)?;
        if self.cycles.records[index].phase == Phase::Paused {
            return Err(CycleReject::Paused);
        }
        if snapshot.period() != self.cycles.records[index].period {
            return Err(CycleReject::PeriodChanged);
        }
        let Some(clock) = admission.clock else {
            return Err(CycleReject::Untimed);
        };
        let (period, events) = (snapshot.period(), snapshot.events().len());
        let bindings = self.cycles.records[index].bindings.clone();
        self.cycles
            .reservation
            .grow(admission.limits, period, events, &bindings)?;
        let (origin, lead, key, revision) = {
            let record = &self.cycles.records[index];
            let key = (cycle, record.generation, record.epoch);
            (
                record.origin,
                record.lead,
                key,
                record.revision.checked_next()?,
            )
        };
        let target = launch_window(clock.now, clock.delivery, lead).start;
        let header = EditHeader::try_new(
            Operation::Replace,
            key,
            revision,
            target,
            Some((period, origin, events, 0)),
        )?;
        let sent = self.cycle_send(header, Some(snapshot), &[], lead);
        if let Err(reason) = sent {
            self.cycles
                .reservation
                .shrink(self.cycle_limits(), period, events, &bindings);
            return Err(reason);
        }
        let seq = sent.ok_or(CycleReject::Unanswered)?;
        let pending = Pending::new(seq, header, bus);
        self.cycles.records[index].pending = Some(pending);
        Ok(Attempt::Sent(cycle, seq))
    }

    fn cycle_lifecycle(
        &mut self,
        admission: Admission,
        cycle: CycleId,
        expected: CycleRevision,
        operation: Operation,
        bus: &EventBus,
    ) -> Result<Attempt, CycleReject> {
        let index = self.cycle_record(admission.epoch, cycle, expected)?;
        let paused = self.cycles.records[index].phase == Phase::Paused;
        let valid = match operation {
            Operation::Pause => !paused,
            Operation::Resume => paused,
            _ => true,
        };
        if !valid {
            return Err(if paused {
                CycleReject::Paused
            } else {
                CycleReject::State
            });
        }
        let Some(clock) = admission.clock else {
            return Err(CycleReject::Untimed);
        };
        let (header, lead) = {
            let record = &self.cycles.records[index];
            let target = launch_window(clock.now, clock.delivery, record.lead).start;
            let shape = (record.period, record.origin, 0, 0);
            (
                EditHeader::try_new(
                    operation,
                    (cycle, record.generation, record.epoch),
                    record.revision,
                    target,
                    Some(shape),
                )?,
                record.lead,
            )
        };
        let seq = self.cycle_send(header, None, &[], lead)?;
        let pending = Pending::new(seq, header, bus);
        self.cycles.records[index].pending = Some(pending);
        Ok(Attempt::Sent(cycle, seq))
    }

    /// Resumes a paused cycle. Without a session clock the resume waits in
    /// the ledger and goes out with the first pass that has one.
    fn cycle_resume(
        &mut self,
        admission: Admission,
        cycle: CycleId,
        expected: CycleRevision,
        bus: &EventBus,
    ) -> Result<Attempt, CycleReject> {
        let index = self.cycle_record(admission.epoch, cycle, expected)?;
        if self.cycles.records[index].phase != Phase::Paused {
            return Err(CycleReject::State);
        }
        if admission.clock.is_some() {
            return self.cycle_lifecycle(admission, cycle, expected, Operation::Resume, bus);
        }
        let lead = self.cycles.records[index].lead;
        self.cycles.deferred.push(Deferred::Resume {
            cycle,
            lead,
            bus: EventBus::clone(bus),
        });
        Ok(Attempt::Deferred(cycle))
    }

    fn cycle_send(
        &mut self,
        header: EditHeader,
        snapshot: Option<&CycleSnapshot>,
        bindings: &[Binding],
        lead: u32,
    ) -> Result<Seq, CycleReject> {
        let when = When::At(stage_frame(header.target, lead));
        if self.check_when(when).is_err() {
            return Err(CycleReject::Late);
        }
        self.channel
            .as_mut()
            .ok_or(CycleReject::Unanswered)?
            .send(when, encode(header, snapshot, bindings))
            .map_err(refused)
    }

    /// Resolves the launches and resumes that waited for a session clock.
    /// The bus of each request reports the admission or the typed refusal.
    pub(crate) fn pump_cycles(&mut self) {
        let admission = self.cycle_admission();
        if admission.clock.is_some() {
            for deferred in std::mem::take(&mut self.cycles.deferred) {
                self.cycle_resolve(admission, deferred);
            }
        }
        let observed = self
            .transport_observation
            .as_mut()
            .filter(|output| output.updated())
            .map(|output| *output.read());
        if let Some(observation) = observed {
            self.cycle_observe(observation);
        }
    }

    fn cycle_resolve(&mut self, admission: Admission, deferred: Deferred) {
        let (cycle, bus, outcome) = match deferred {
            Deferred::Launch { cycle, launch, bus } => {
                let outcome = self
                    .cycle_launch(admission, &launch, &bus, cycle)
                    .map(|seq| Attempt::Sent(cycle, seq));
                if outcome.is_err() {
                    let events = launch.snapshot.events().len();
                    self.cycles.reservation.release(
                        admission.limits,
                        launch.snapshot.period(),
                        events,
                        &launch.bindings,
                    );
                }
                (cycle, bus, outcome)
            }
            Deferred::Resume { cycle, bus, .. } => {
                let expected = self
                    .cycles
                    .records
                    .iter()
                    .find(|record| record.cycle == cycle)
                    .map_or(CycleRevision::first(), |record| record.revision);
                let outcome =
                    self.cycle_lifecycle(admission, cycle, expected, Operation::Resume, &bus);
                (cycle, bus, outcome)
            }
        };
        report(&bus, Some(cycle), outcome);
    }

    fn cycle_observe(&mut self, observation: CycleObservation) {
        for summary in observation.summaries() {
            let Some(index) = self
                .cycles
                .records
                .iter()
                .position(|record| record.cycle == summary.cycle)
            else {
                continue;
            };
            let state = (summary.state, summary.revision, summary.pending);
            let changed = self.cycles.records[index].reported != Some(state);
            if changed {
                self.cycles.records[index].reported = Some(state);
                self.cycles.records[index]
                    .bus
                    .publish(CycleEvent::Observed { summary: *summary });
            }
            let fault = summary
                .last_fault
                .filter(|fault| self.cycles.records[index].reported_fault != Some(*fault));
            let Some(fault) = fault else {
                continue;
            };
            let record = &mut self.cycles.records[index];
            record.reported_fault = Some(fault);
            let settled = record.pending.is_none();
            record.bus.publish(CycleEvent::Faulted {
                cycle: record.cycle,
                revision: record.revision,
                fault,
            });
            if settled {
                self.cycle_retire(index, true);
            } else {
                self.cycles.records[index].phase = Phase::Faulted;
            }
        }
    }
}
