use std::num::NonZeroU32;

use kithara_command::{Outcome, Port as _, Receipt, Rejection, SendError, Seq, When};
use kithara_events::EventBus;
use kithara_play::PlayError;
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_warp::MapAxis;

use super::{
    capacity::{CycleLimits, Reservation},
    command::{EditHeader, Operation, encode, stage_frame},
    consts::MAX_BLOCK_FALLBACK,
    event::{Binding, CycleEvent, CycleFault, CycleId, CycleReject, CycleRevision, CycleState},
    launch::{launch_window, resolve_launch, validate_bindings},
    observation::CycleObservation,
    snapshot::CycleSnapshot,
};
use crate::{
    PassClock,
    session::{
        queue::{HostPart, HostProtocol},
        state::SessionState,
    },
};

/// What a caller asks the owner to do with one cycle.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum CycleEdit {
    /// Starts a cycle at the first `origin + k * grid` frame that the
    /// admissible window holds.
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

/// One cycle request with the bus that reports its outcome.
pub struct CycleRequest {
    edit: CycleEdit,
    bus: EventBus,
}

impl CycleRequest {
    /// A request whose outcome the owner reports on `bus`. A subscriber
    /// MUST exist before the request is posted: the bus drops a publication
    /// that nobody subscribes to.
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
}

#[derive(Clone)]
struct Pending {
    cycle: CycleId,
    seq: Seq,
    operation: Operation,
    bus: EventBus,
    target: SessionFrame,
    revision: CycleRevision,
    period: f64,
    events: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    state: CycleState,
    revision: CycleRevision,
    pending: Option<CycleRevision>,
    faults: u32,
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
    seen: Option<Seen>,
}

struct Deferred {
    cycle: CycleId,
    snapshot: CycleSnapshot,
    bindings: Vec<Binding>,
    origin: f64,
    grid: Option<f64>,
    bus: EventBus,
}

#[derive(Clone, Copy)]
struct Admission {
    limits: CycleLimits,
    clock: Option<PassClock>,
    epoch: Option<SessionEpoch>,
}

struct Launch<'a> {
    cycle: CycleId,
    snapshot: &'a CycleSnapshot,
    bindings: &'a [Binding],
    origin: f64,
    grid: Option<f64>,
    bus: &'a EventBus,
}

enum Attempt {
    Deferred(CycleId),
    Sent(CycleId, Seq),
}

/// The cycles the owner tracks from admission to settlement.
#[derive(Default)]
pub(crate) struct CycleLedger {
    records: Vec<Record>,
    deferred: Vec<Deferred>,
    reservation: Reservation,
    next_id: u64,
    next_generation: u32,
}

impl CycleLedger {
    /// The cycles that need the output to run: the launching, the running
    /// and the ones that wait for a session clock.
    pub(crate) fn demand(&self) -> usize {
        self.deferred.len()
            + self
                .records
                .iter()
                .filter(|record| matches!(record.phase, Phase::Launching | Phase::Running))
                .count()
    }

    /// The greatest lead of the cycles that project, in frames.
    pub(crate) fn tempo_lead(&self) -> u32 {
        self.deferred
            .iter()
            .map(|deferred| cycle_lead(&deferred.bindings))
            .chain(
                self.records
                    .iter()
                    .filter(|record| !matches!(record.phase, Phase::Paused | Phase::Clearing))
                    .map(|record| record.lead),
            )
            .max()
            .unwrap_or(0)
    }

    fn generation(&mut self) -> Result<u32, CycleReject> {
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .ok_or(CycleReject::Overflow)?;
        Ok(self.next_generation)
    }
}

fn cycle_lead(bindings: &[Binding]) -> u32 {
    bindings
        .iter()
        .map(|binding| binding.lead)
        .max()
        .unwrap_or(0)
}

fn reject(error: SendError<HostProtocol>) -> CycleReject {
    match error {
        SendError::Full(_) => CycleReject::Capacity {
            resource: "root batches",
            required: 1,
            available: 0,
        },
        _ => CycleReject::Unanswered,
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
    let Some(index) = state.cycles.records.iter().position(|record| {
        record
            .pending
            .as_ref()
            .is_some_and(|pending| pending.seq == receipt.seq())
    }) else {
        return true;
    };
    let limits = state.cycle_limits();
    let Some(pending) = state.cycles.records[index].pending.take() else {
        return true;
    };
    let outcome = match receipt.outcome() {
        Outcome::Applied { .. } => {
            match pending.operation {
                Operation::Install => state.cycles.records[index].phase = Phase::Running,
                Operation::Replace => {
                    let (period, events) = (pending.period, pending.events);
                    state.cycle_release(index, period, state.cycles.records[index].events);
                    state.cycles.records[index].events = events;
                    state.cycles.records[index].revision = pending.revision;
                }
                Operation::Pause => state.cycles.records[index].phase = Phase::Paused,
                Operation::Resume => state.cycles.records[index].phase = Phase::Running,
                Operation::Clear => state.cycles.records[index].phase = Phase::Clearing,
            }
            Ok(pending.target)
        }
        Outcome::Rejected(reason) => Err(match reason {
            Rejection::Late => CycleReject::Late,
            Rejection::Aborted => CycleReject::Aborted,
            Rejection::Unanswered => CycleReject::Unanswered,
            Rejection::Refused(_) => CycleReject::Refused,
            Rejection::Stale => CycleReject::StaleRevision,
        }),
    };
    let refused = outcome.is_err();
    if refused && pending.operation == Operation::Replace {
        state.cycle_release(index, pending.period, pending.events);
    }
    if (outcome.is_ok() && pending.operation == Operation::Clear)
        || (refused && pending.operation == Operation::Install)
    {
        state.cycle_retire(index);
    }
    pending.bus.publish(CycleEvent::Settled {
        cycle: pending.cycle,
        revision: pending.revision,
        outcome,
    });
    true
}

impl<T, S> SessionState<T, S> {
    /// Admits one cycle request on the owner. The bus of the request reports
    /// the admission or the typed refusal.
    pub(crate) fn apply_cycle(&mut self, request: CycleRequest) -> Result<Option<Seq>, PlayError> {
        let CycleRequest { edit, bus } = request;
        Ok(self.cycle_admit(edit, &bus))
    }

    fn cycle_admit(&mut self, edit: CycleEdit, bus: &EventBus) -> Option<Seq> {
        let admission = self.cycle_admission();
        let outcome = match edit {
            CycleEdit::Install {
                snapshot,
                bindings,
                origin,
                grid,
            } => self.cycle_install(admission, &snapshot, &bindings, origin, grid, bus),
            CycleEdit::Replace {
                cycle,
                expected,
                snapshot,
            } => self.cycle_replace(admission, cycle, expected, &snapshot, bus),
            CycleEdit::Pause { cycle, expected } => {
                self.cycle_lifecycle(admission, cycle, expected, Operation::Pause, bus)
            }
            CycleEdit::Resume { cycle, expected } => {
                self.cycle_lifecycle(admission, cycle, expected, Operation::Resume, bus)
            }
            CycleEdit::Clear { cycle, expected } => {
                self.cycle_lifecycle(admission, cycle, expected, Operation::Clear, bus)
            }
        };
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
                bus.publish(CycleEvent::Refused { reason });
                None
            }
        }
    }

    fn cycle_admission(&self) -> Admission {
        let sample_rate = self.settings.config().sample_rate().get();
        let max_block = self
            .requested_max_block_frames
            .map_or(MAX_BLOCK_FALLBACK, NonZeroU32::get);
        Admission {
            limits: CycleLimits::new(sample_rate, max_block),
            clock: self.iteration_clock,
            epoch: self
                .transport_observation
                .as_ref()
                .map(|view| view.read().session_grid().epoch()),
        }
    }

    fn cycle_limits(&self) -> CycleLimits {
        self.cycle_admission().limits
    }

    fn cycle_id(&mut self) -> Result<CycleId, CycleReject> {
        let next = self
            .cycles
            .next_id
            .checked_add(1)
            .ok_or(CycleReject::Overflow)?;
        let cycle = CycleId::new(next);
        self.cycles.next_id = next;
        Ok(cycle)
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
        if Some(record.epoch) != epoch {
            return Err(CycleReject::StaleEpoch);
        }
        if record.revision != expected {
            return Err(CycleReject::StaleRevision);
        }
        if record.pending.is_some() || record.phase == Phase::Clearing {
            return Err(CycleReject::Busy);
        }
        Ok(index)
    }

    /// Releases the storage of one snapshot of the cycle at `index`.
    fn cycle_release(&mut self, index: usize, period: f64, events: usize) {
        let bindings = self.cycles.records[index].bindings.clone();
        let limits = self.cycle_limits();
        self.cycles
            .reservation
            .release(limits, period, events, &bindings);
    }

    fn cycle_install(
        &mut self,
        admission: Admission,
        snapshot: &CycleSnapshot,
        bindings: &[Binding],
        origin: f64,
        grid: Option<f64>,
        bus: &EventBus,
    ) -> Result<Attempt, CycleReject> {
        validate_bindings(bindings)?;
        let (period, events) = (snapshot.period(), snapshot.events().len());
        self.cycles
            .reservation
            .reserve(admission.limits, period, events, bindings)?;
        let cycle = match self.cycle_id() {
            Ok(cycle) => cycle,
            Err(reason) => {
                self.cycles
                    .reservation
                    .release(admission.limits, period, events, bindings);
                return Err(reason);
            }
        };
        if admission.clock.is_none() {
            self.cycles.deferred.push(Deferred {
                cycle,
                snapshot: snapshot.clone(),
                bindings: bindings.to_vec(),
                origin,
                grid,
                bus: EventBus::clone(bus),
            });
            return Ok(Attempt::Deferred(cycle));
        }
        self.cycle_launch(
            admission,
            Launch {
                cycle,
                snapshot,
                bindings,
                origin,
                grid,
                bus,
            },
        )
        .map(|seq| Attempt::Sent(cycle, seq))
    }

    /// Resolves the launch on the committed tempo map and stages it. The
    /// reservation of the cycle MUST exist before this call.
    fn cycle_launch(
        &mut self,
        admission: Admission,
        launch: Launch<'_>,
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
        let lead = cycle_lead(launch.bindings);
        let window = launch_window(clock.now, clock.delivery, lead);
        let resolved = resolve_launch(trajectory, launch.origin, launch.grid, window)?;
        let generation = self.cycles.generation()?;
        let revision = CycleRevision::first();
        let (period, events) = (launch.snapshot.period(), launch.snapshot.events().len());
        let header = EditHeader {
            operation: Operation::Install,
            cycle: launch.cycle,
            generation,
            epoch,
            revision,
            target: resolved.frame,
            period,
            origin: resolved.beat,
            events: u16::try_from(events).map_err(|_| CycleReject::Events)?,
            bindings: u8::try_from(launch.bindings.len()).map_err(|_| CycleReject::Bindings)?,
        };
        let seq = self.cycle_send(header, Some(launch.snapshot), launch.bindings, lead)?;
        let pending = Pending {
            cycle: launch.cycle,
            seq,
            operation: Operation::Install,
            bus: EventBus::clone(launch.bus),
            target: resolved.frame,
            revision,
            period,
            events,
        };
        self.cycles.records.push(Record {
            cycle: launch.cycle,
            generation,
            epoch,
            phase: Phase::Launching,
            revision,
            period,
            origin: resolved.beat,
            events,
            bindings: launch.bindings.to_vec(),
            lead,
            bus: EventBus::clone(launch.bus),
            pending: Some(pending),
            seen: None,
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
        let record = &self.cycles.records[index];
        if record.phase == Phase::Paused {
            return Err(CycleReject::Paused);
        }
        if snapshot.period() != record.period {
            return Err(CycleReject::PeriodChanged);
        }
        let Some(clock) = admission.clock else {
            return Err(CycleReject::Untimed);
        };
        let (period, events) = (snapshot.period(), snapshot.events().len());
        let (lead, generation, epoch, origin, revision) = {
            let record = &self.cycles.records[index];
            (
                record.lead,
                record.generation,
                record.epoch,
                record.origin,
                record.revision.checked_next()?,
            )
        };
        self.cycles.reservation.reserve(
            admission.limits,
            period,
            events,
            &self.cycles.records[index].bindings,
        )?;
        let target = launch_window(clock.now, clock.delivery, lead).start;
        let header = EditHeader {
            operation: Operation::Replace,
            cycle,
            generation,
            epoch,
            revision,
            target,
            period,
            origin,
            events: u16::try_from(events).map_err(|_| CycleReject::Events)?,
            bindings: 0,
        };
        let seq = match self.cycle_send(header, Some(snapshot), &[], lead) {
            Ok(seq) => seq,
            Err(reason) => {
                self.cycle_release(index, period, events);
                return Err(reason);
            }
        };
        let record = &mut self.cycles.records[index];
        record.pending = Some(Pending {
            cycle,
            seq,
            operation: Operation::Replace,
            bus: EventBus::clone(bus),
            target,
            revision,
            period,
            events,
        });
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
        let (period, events) = (
            self.cycles.records[index].period,
            self.cycles.records[index].events,
        );
        let header = {
            let record = &self.cycles.records[index];
            EditHeader {
                operation,
                cycle,
                generation: record.generation,
                epoch: record.epoch,
                revision: record.revision,
                target: launch_window(clock.now, clock.delivery, record.lead).start,
                period: record.period,
                origin: record.origin,
                events: 0,
                bindings: 0,
            }
        };
        let lead = self.cycles.records[index].lead;
        let seq = self.cycle_send(header, None, &[], lead)?;
        let record = &mut self.cycles.records[index];
        record.pending = Some(Pending {
            cycle,
            seq,
            operation,
            bus: EventBus::clone(bus),
            target: header.target,
            revision: header.revision,
            period,
            events,
        });
        Ok(Attempt::Sent(cycle, seq))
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
            .map_err(reject)
    }

    /// Resolves the launches that waited for a session clock, then reports
    /// what the transport observed. One owner pass calls it once.
    pub(crate) fn pump_cycles(&mut self) {
        if self.iteration_clock.is_some() && !self.cycles.deferred.is_empty() {
            let admission = self.cycle_admission();
            for deferred in std::mem::take(&mut self.cycles.deferred) {
                let cycle = deferred.cycle;
                let bus = deferred.bus.clone();
                let launch = Launch {
                    cycle,
                    snapshot: &deferred.snapshot,
                    bindings: &deferred.bindings,
                    origin: deferred.origin,
                    grid: deferred.grid,
                    bus: &bus,
                };
                match self.cycle_launch(admission, launch) {
                    Ok(seq) => bus.publish(CycleEvent::Admitted {
                        cycle,
                        seq: Some(seq),
                    }),
                    Err(reason) => {
                        self.cycles.reservation.release(
                            admission.limits,
                            deferred.snapshot.period(),
                            deferred.snapshot.events().len(),
                            &deferred.bindings,
                        );
                        bus.publish(CycleEvent::Refused { reason });
                    }
                }
            }
        }
        let observation = self
            .cycle_observation
            .as_mut()
            .filter(|output| output.updated())
            .map(|output| *output.read());
        if let Some(observation) = observation {
            self.cycle_observe(observation);
        }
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
            let seen = Seen {
                state: summary.state,
                revision: summary.revision,
                pending: summary.pending,
                faults: summary.faults,
            };
            let (cycle, revision, bus, changed) = {
                let record = &self.cycles.records[index];
                (
                    record.cycle,
                    record.revision,
                    record.bus.clone(),
                    record.seen != Some(seen),
                )
            };
            self.cycles.records[index].seen = Some(seen);
            if summary.state == CycleState::Faulted {
                let fault = summary.last_fault.unwrap_or(CycleFault::Timing);
                self.cycle_retire(index);
                bus.publish(CycleEvent::Faulted {
                    cycle,
                    revision,
                    fault,
                });
            } else if changed {
                bus.publish(CycleEvent::Observed { summary: *summary });
            }
        }
    }

    fn cycle_retire(&mut self, index: usize) {
        let pending = self.cycles.records[index].pending.clone();
        if let Some(pending) = pending {
            self.cycle_release(index, pending.period, pending.events);
            self.cycles.records[index].pending = None;
        }
        let record = self.cycles.records.remove(index);
        self.cycles.reservation.release(
            self.cycle_limits(),
            record.period,
            record.events,
            &record.bindings,
        );
    }
}
