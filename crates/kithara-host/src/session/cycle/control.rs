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
    /// The owner stops the cycle and waits for the transport to fault it.
    stopping: bool,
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
        revision: CycleRevision,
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
    /// Reports state changes and faults once; a faulted cycle stays until its ack settles.
    fn observe(&mut self, observation: CycleObservation) {
        for summary in observation.summaries() {
            let Some(index) = self
                .records
                .iter()
                .position(|record| record.cycle == summary.cycle)
            else {
                continue;
            };
            let state = (summary.state, summary.revision, summary.pending);
            let changed = self.records[index].reported != Some(state);
            if changed {
                self.records[index].reported = Some(state);
                self.records[index]
                    .bus
                    .publish(CycleEvent::Observed { summary: *summary });
            }
            let fault = summary
                .last_fault
                .filter(|fault| self.records[index].reported_fault != Some(*fault));
            let Some(fault) = fault else {
                continue;
            };
            let record = &mut self.records[index];
            record.reported_fault = Some(fault);
            record.phase = Phase::Faulted;
            record.bus.publish(CycleEvent::Faulted {
                cycle: record.cycle,
                revision: record.revision,
                fault,
            });
        }
    }

    /// Releases the storage a launch reserved.
    fn unreserve(&mut self, limits: CycleLimits, launch: &Launch) {
        let events = launch.snapshot.events().len();
        self.reservation
            .release(limits, launch.snapshot.period(), events, &launch.bindings);
    }

    /// The cycles that need the output to run: the deferred requests, the
    /// projecting or stopping cycles and the cycles with an edit in flight.
    pub(crate) fn demand(&self) -> usize {
        self.deferred.len()
            + self
                .records
                .iter()
                .filter(|record| {
                    record.phase.projects() || record.pending.is_some() || record.stopping
                })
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
                    .filter(|record| projecting(record))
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
    if state.cycle_settle(index, &pending, outcome) {
        state.cycle_retire(index);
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

    /// The record an edit names, when that record takes another edit.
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
        if record.reported_fault.is_some() || record.phase == Phase::Faulted {
            return Err(CycleReject::Faulted);
        }
        if epoch != Some(record.epoch) {
            return Err(CycleReject::StaleEpoch);
        }
        if record.revision != expected {
            return Err(CycleReject::StaleRevision);
        }
        if record.pending.is_some() || record.stopping || record.phase == Phase::Clearing {
            return Err(CycleReject::Busy);
        }
        Ok(index)
    }

    /// Removes the record of a cycle and frees its storage.
    fn cycle_retire(&mut self, index: usize) {
        let record = self.cycles.records.remove(index);
        self.cycles.reservation.release(
            self.cycle_limits(),
            record.period,
            record.events,
            &record.bindings,
        );
    }

    /// Stops every cycle for an output interruption: the requests that waited
    /// for a session clock are refused, each other cycle stops once the
    /// transport faulted it.
    pub(crate) fn interrupt_cycles(&mut self) {
        let limits = self.cycle_limits();
        for deferred in std::mem::take(&mut self.cycles.deferred) {
            let (cycle, bus) = match deferred {
                Deferred::Launch { cycle, launch, bus } => {
                    self.cycles.unreserve(limits, &launch);
                    (cycle, bus)
                }
                Deferred::Resume { cycle, bus, .. } => (cycle, bus),
            };
            report(&bus, Some(cycle), Err(CycleReject::Aborted));
        }
        for record in &mut self.cycles.records {
            record.stopping = true;
        }
    }

    /// Posts an edit that waits for no frame on the cycle of `index`, and
    /// holds its receipt as the pending edit of the record.
    fn cycle_post(&mut self, operation: Operation, index: usize) -> Result<(), CycleReject> {
        let record = &self.cycles.records[index];
        let key = (record.cycle, record.generation, record.epoch);
        let header =
            EditHeader::try_new(operation, key, record.revision, SessionFrame::new(0), None)?;
        let bus = EventBus::clone(&record.bus);
        let sent = self
            .channel
            .as_mut()
            .ok_or(CycleReject::Unanswered)?
            .send(When::Next, encode(header, None, &[]))
            .map_err(refused);
        let seq = sent?;
        self.cycles.records[index].pending = Some(Pending::new(seq, header, &bus));
        Ok(())
    }

    /// Posts the ack of each faulted cycle and the interrupt of each stopping
    /// cycle that is neither faulted nor clearing, when no edit is pending.
    /// A refused post, also one the transport refuses while an edit is
    /// staged, defers the rest to the next pass.
    fn post_retirements(&mut self) {
        let posts: Vec<(usize, Operation)> = self
            .cycles
            .records
            .iter()
            .enumerate()
            .filter_map(|(index, record)| {
                let operation = if record.reported_fault.is_some() {
                    Operation::Ack
                } else if record.stopping && record.phase != Phase::Clearing {
                    Operation::Interrupt
                } else {
                    return None;
                };
                record.pending.is_none().then_some((index, operation))
            })
            .collect();
        for (index, operation) in posts {
            let posted = self.cycle_post(operation, index);
            if posted.is_err() {
                break;
            }
        }
    }

    /// Applies a settled edit to its record. Returns whether the record ends:
    /// an applied or refused ack, a clearing or a refused install that has no
    /// fault to retire.
    fn cycle_settle(
        &mut self,
        index: usize,
        pending: &Pending,
        outcome: Result<SessionFrame, CycleReject>,
    ) -> bool {
        let applied = outcome.is_ok();
        let record = &mut self.cycles.records[index];
        let replaced = (pending.header.operation == Operation::Replace).then_some(record.events);
        if applied {
            match pending.header.operation {
                Operation::Install | Operation::Resume => record.phase = Phase::Running,
                Operation::Pause => record.phase = Phase::Paused,
                Operation::Clear => record.phase = Phase::Clearing,
                Operation::Replace => {
                    record.events = usize::from(pending.header.events);
                    record.revision = pending.header.revision;
                }
                _ => {}
            }
        }
        let faulted = record.reported_fault.is_some();
        if let Some(replaced) = replaced {
            let events = if applied {
                replaced
            } else {
                usize::from(pending.header.events)
            };
            let bindings = self.cycles.records[index].bindings.clone();
            let limits = self.cycle_limits();
            self.cycles
                .reservation
                .shrink(limits, pending.header.period, events, &bindings);
        }
        let refused = outcome == Err(CycleReject::Refused);
        match pending.header.operation {
            Operation::Ack => applied || refused,
            Operation::Clear => applied && !faulted,
            Operation::Install => !applied && !faulted,
            _ => false,
        }
    }
    fn cycle_admit(&mut self, edit: CycleEdit, bus: &EventBus) -> Option<Seq> {
        let named = edit.cycle();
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
        let id = self.cycles.next_id;
        let next = id.checked_add(1).ok_or(CycleReject::Overflow)?;
        let cycle = CycleId::scoped(admission.scope, id);
        self.cycles
            .reservation
            .reserve(admission.limits, period, events, &launch.bindings)?;
        self.cycles.next_id = next;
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
                    self.cycles.unreserve(admission.limits, &launch);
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
        let next = generation.checked_add(1).ok_or(CycleReject::Overflow)?;
        self.cycles.next_generation = next;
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
            stopping: false,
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
        let Some(clock) = admission.clock else {
            return Err(CycleReject::Untimed);
        };
        let (period, events) = (snapshot.period(), snapshot.events().len());
        let (origin, lead, key, revision) = {
            let record = &self.cycles.records[index];
            if record.period != period {
                return Err(CycleReject::PeriodChanged);
            }
            let key = (cycle, record.generation, record.epoch);
            (
                record.origin,
                record.lead,
                key,
                record.revision.checked_next()?,
            )
        };
        let bindings = self.cycles.records[index].bindings.clone();
        self.cycles
            .reservation
            .grow(admission.limits, period, events, &bindings)?;
        let target = launch_window(clock.now, clock.delivery, lead).start;
        let header = EditHeader::try_new(
            Operation::Replace,
            key,
            revision,
            target,
            Some((period, origin, events, 0)),
        )?;
        let seq = match self.cycle_send(header, Some(snapshot), &[], lead) {
            Ok(seq) => seq,
            Err(reason) => {
                self.cycles
                    .reservation
                    .shrink(self.cycle_limits(), period, events, &bindings);
                return Err(reason);
            }
        };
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
        let waiting = self
            .cycles
            .deferred
            .iter()
            .any(|edit| matches!(edit, Deferred::Resume { cycle: id, .. } if *id == cycle));
        if waiting {
            return Err(CycleReject::Busy);
        }
        let record = &self.cycles.records[index];
        let deferred = Deferred::Resume {
            cycle,
            revision: record.revision,
            lead: record.lead,
            bus: EventBus::clone(bus),
        };
        self.cycles.deferred.push(deferred);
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

    /// Observes the cycles of the last block, posts the acks and interrupts
    /// that wait for a free channel, then resolves the launches and resumes
    /// that waited for a session clock. The bus of each request reports the
    /// admission or the typed refusal.
    pub(crate) fn pump_cycles(&mut self) {
        if let Some(output) = self.cycle_observation.as_mut() {
            self.cycles.observe(*output.read());
        }
        self.post_retirements();
        if self.iteration_clock.is_some() && !self.cycles.deferred.is_empty() {
            let admission = self.cycle_admission();
            for deferred in std::mem::take(&mut self.cycles.deferred) {
                self.cycle_resolve(admission, deferred);
            }
        }
    }

    fn cycle_resolve(&mut self, admission: Admission, deferred: Deferred) {
        let (cycle, bus, outcome) = match deferred {
            Deferred::Launch { cycle, launch, bus } => {
                let outcome = self
                    .cycle_launch(admission, &launch, &bus, cycle)
                    .map(|seq| Attempt::Sent(cycle, seq));
                if outcome.is_err() {
                    self.cycles.unreserve(admission.limits, &launch);
                }
                (cycle, bus, outcome)
            }
            Deferred::Resume {
                cycle,
                revision,
                bus,
                ..
            } => {
                let outcome =
                    self.cycle_lifecycle(admission, cycle, revision, Operation::Resume, &bus);
                (cycle, bus, outcome)
            }
        };
        report(&bus, Some(cycle), outcome);
    }
}

impl<T, S: HasPool<f32> + Send + Sync + 'static> SessionState<T, S> {
    /// Admits one cycle request on the owner. A launch or a resume that
    /// arrives before the session has a context starts one. The bus of the
    /// request reports the admission or the typed refusal.
    ///
    /// # Errors
    /// Returns the startup error of the session context.
    pub(crate) fn apply_cycle(&mut self, request: CycleRequest) -> Result<Option<Seq>, PlayError> {
        let CycleRequest { edit, bus } = request;
        let waiting = matches!(edit, CycleEdit::Install { .. } | CycleEdit::Resume { .. });
        if waiting && self.iteration_clock.is_none() && self.ctx.is_none() {
            ensure_ctx(self)?;
        }
        Ok(self.cycle_admit(edit, &bus))
    }
}
