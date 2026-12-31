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
        dispatch,
        queue::{HostPart, HostProtocol},
        state::{SessionState, ensure_ctx},
        transport::TransportProcessError,
    },
};

/// What a caller asks the owner to do with one cycle.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum CycleEdit {
    Install {
        snapshot: CycleSnapshot,
        bindings: Vec<Binding>,
        origin: f64,
        grid: Option<f64>,
    },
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
#[non_exhaustive]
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
    Clearing(SessionFrame),
    Faulted,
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
    limits: CycleLimits,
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
    limits: CycleLimits,
    bus: EventBus,
    pending: Option<Pending>,
    reported: Option<(CycleState, CycleRevision, Option<CycleRevision>)>,
    reported_fault: Option<CycleFault>,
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

#[derive(Default)]
pub(crate) struct CycleLedger {
    records: Vec<Record>,
    deferred: Vec<Deferred>,
    reservation: Reservation,
    next_id: u32,
    next_generation: u32,
    cutoff: Option<triple_buffer::Input<u32>>,
}

impl CycleLedger {
    fn observe(&mut self, observation: CycleObservation) {
        let summaries = observation.summaries();
        let Self {
            records,
            reservation,
            ..
        } = self;
        records.retain_mut(|record| {
            let Some(summary) = summaries.iter().find(|item| item.cycle == record.cycle) else {
                let cleared = matches!(record.phase, Phase::Clearing(at) if observation.frame > at);
                if !cleared && observation.epoch == record.epoch {
                    return true;
                }
                reservation.release(
                    record.limits,
                    record.period,
                    record.events,
                    &record.bindings,
                );
                return false;
            };
            let state = (summary.state, summary.revision, summary.pending);
            if record.reported.replace(state) != Some(state) {
                record
                    .bus
                    .publish(CycleEvent::Observed { summary: *summary });
            }
            if let Some(fault) = summary.last_fault
                && record.reported_fault.replace(fault) != Some(fault)
            {
                record.phase = Phase::Faulted;
                record.bus.publish(CycleEvent::Faulted {
                    cycle: record.cycle,
                    revision: record.revision,
                    fault,
                });
            }
            true
        });
    }

    pub(crate) fn connect(&mut self) -> triple_buffer::Output<u32> {
        let (input, output) = triple_buffer::triple_buffer(&self.next_generation);
        self.cutoff = Some(input);
        output
    }

    pub(crate) fn retained(&self) -> bool {
        !self.records.is_empty() || !self.deferred.is_empty()
    }

    fn unreserve(&mut self, launch: &Launch) {
        let events = launch.snapshot.events().len();
        self.reservation.release(
            launch.limits,
            launch.snapshot.period(),
            events,
            &launch.bindings,
        );
    }

    pub(crate) fn demand(&self) -> usize {
        self.deferred.len()
            + self
                .records
                .iter()
                .filter(|record| {
                    record.phase != Phase::Paused || record.pending.is_some() || record.stopping
                })
                .count()
    }

    pub(crate) fn tempo_lead(&self) -> u32 {
        let resuming = |pending: &Pending| pending.header.operation == Operation::Resume;
        let projecting = |record: &Record| {
            record.pending.as_ref().is_some_and(resuming)
                || !matches!(
                    record.phase,
                    Phase::Paused | Phase::Clearing(_) | Phase::Faulted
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
    if pending.header.operation == Operation::Ack {
        return true;
    }
    if pending.header.operation == Operation::Clear {
        state.pump_cycles();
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

type Attempt = (CycleId, Option<Seq>);
fn report(
    bus: &EventBus,
    named: Option<CycleId>,
    outcome: Result<Attempt, CycleReject>,
) -> Option<Seq> {
    match outcome {
        Ok((cycle, seq)) => {
            bus.publish(CycleEvent::Admitted { cycle, seq });
            seq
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
        let (rate, block) = dispatch::stream_shape(self).map_or_else(
            || {
                (
                    self.settings.config().sample_rate().get(),
                    CYCLE_MAX_BLOCK_FALLBACK,
                )
            },
            |shape| (shape.sample_rate.get(), shape.max_block_frames.get()),
        );
        CycleLimits::new(rate, block)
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
        if record.reported_fault.is_some() || record.phase == Phase::Faulted {
            return Err(CycleReject::Faulted);
        }
        if epoch != Some(record.epoch) {
            return Err(CycleReject::StaleEpoch);
        }
        if record.revision != expected {
            return Err(CycleReject::StaleRevision);
        }
        let clearing = matches!(record.phase, Phase::Clearing(_));
        if record.pending.is_some() || record.stopping || clearing {
            return Err(CycleReject::Busy);
        }
        Ok(index)
    }

    fn cycle_retire(&mut self, index: usize) {
        let record = self.cycles.records.remove(index);
        self.cycles.reservation.release(
            record.limits,
            record.period,
            record.events,
            &record.bindings,
        );
    }

    pub(crate) fn interrupt_cycles(&mut self) {
        for deferred in std::mem::take(&mut self.cycles.deferred) {
            let (cycle, bus) = match deferred {
                Deferred::Launch { cycle, launch, bus } => {
                    self.cycles.unreserve(&launch);
                    (cycle, bus)
                }
                Deferred::Resume { cycle, bus, .. } => (cycle, bus),
            };
            report(&bus, Some(cycle), Err(CycleReject::Aborted));
        }
        for record in &mut self.cycles.records {
            record.stopping = true;
        }
        if let Some(cutoff) = self.cycles.cutoff.as_mut() {
            cutoff.write(self.cycles.next_generation);
        }
    }

    fn post_acks(&mut self) {
        let Some(channel) = self.channel.as_mut() else {
            return;
        };
        for index in 0..self.cycles.records.len() {
            let record = &mut self.cycles.records[index];
            if record.reported_fault.is_none() || record.pending.is_some() {
                continue;
            }
            let key = (record.cycle, record.generation, record.epoch);
            let zero = SessionFrame::new(0);
            let Ok(header) = EditHeader::try_new(Operation::Ack, key, record.revision, zero, None)
            else {
                break;
            };
            let Ok(seq) = channel.send(When::Next, encode(header, None, &[])) else {
                break;
            };
            record.pending = Some(Pending::new(seq, header, &record.bus));
        }
    }

    pub(crate) fn end_cycles(&mut self) {
        for record in self.cycles.records.drain(..) {
            let edit = record
                .pending
                .filter(|pending| pending.header.operation != Operation::Ack);
            if let Some(pending) = edit {
                pending.bus.publish(CycleEvent::Settled {
                    cycle: record.cycle,
                    revision: pending.header.revision,
                    outcome: Err(CycleReject::Unanswered),
                });
            }
            let live = record.reported_fault.is_none() && record.phase != Phase::Launching;
            if live {
                record.bus.publish(CycleEvent::Faulted {
                    cycle: record.cycle,
                    revision: record.revision,
                    fault: CycleFault::AxisRestarted,
                });
            }
        }
        self.cycles.reservation = Reservation::default();
    }
    fn cycle_settle(
        &mut self,
        index: usize,
        pending: &Pending,
        outcome: Result<SessionFrame, CycleReject>,
    ) -> bool {
        let applied = outcome.is_ok();
        let record_limits = self.cycles.records[index].limits;
        let record = &mut self.cycles.records[index];
        let replaced = (pending.header.operation == Operation::Replace).then_some(record.events);
        if applied {
            match pending.header.operation {
                Operation::Install | Operation::Resume => record.phase = Phase::Running,
                Operation::Pause => record.phase = Phase::Paused,
                Operation::Clear => {
                    record.phase = Phase::Clearing(stage_frame(pending.header.target, record.lead));
                }
                Operation::Replace => {
                    record.events = usize::from(pending.header.events);
                    record.revision = pending.header.revision;
                }
                _ => {}
            }
        }
        let faulted = record.reported_fault.is_some();
        if faulted {
            record.phase = Phase::Faulted;
        }
        if let Some(replaced) = replaced {
            let events = if applied {
                replaced
            } else {
                usize::from(pending.header.events)
            };
            let bindings = self.cycles.records[index].bindings.clone();
            self.cycles
                .reservation
                .shrink(record_limits, pending.header.period, events, &bindings);
        }
        let refused = outcome == Err(CycleReject::Refused);
        match pending.header.operation {
            Operation::Ack => applied || refused,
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
                    limits: admission.limits,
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
                self.cycle_lifecycle(admission, cycle, expected, Operation::Resume, bus)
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
                Ok((cycle, None))
            }
            Some(_) => {
                let sent = self.cycle_launch(admission, &launch, bus, cycle);
                if sent.is_err() {
                    self.cycles.unreserve(&launch);
                }
                sent.map(|seq| (cycle, Some(seq)))
            }
        }
    }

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
            limits: admission.limits,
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
        let limits = self.cycles.records[index].limits;
        let bindings = self.cycles.records[index].bindings.clone();
        self.cycles
            .reservation
            .grow(limits, period, events, &bindings)?;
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
                    .shrink(limits, period, events, &bindings);
                return Err(reason);
            }
        };
        let pending = Pending::new(seq, header, bus);
        self.cycles.records[index].pending = Some(pending);
        Ok((cycle, Some(seq)))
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
        if operation == Operation::Resume && admission.clock.is_none() {
            let waiting = self
                .cycles
                .deferred
                .iter()
                .any(|edit| matches!(edit, Deferred::Resume { cycle: id, .. } if *id == cycle));
            if waiting {
                return Err(CycleReject::Busy);
            }
            let record = &self.cycles.records[index];
            let resume = Deferred::Resume {
                cycle,
                revision: record.revision,
                lead: record.lead,
                bus: EventBus::clone(bus),
            };
            self.cycles.deferred.push(resume);
            return Ok((cycle, None));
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
        Ok((cycle, Some(seq)))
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

    pub(crate) fn pump_cycles(&mut self) {
        if let Some(output) = self.cycle_observation.as_mut() {
            self.cycles.observe(*output.read());
        }
        self.post_acks();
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
                    .map(|seq| (cycle, Some(seq)));
                if outcome.is_err() {
                    self.cycles.unreserve(&launch);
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
    pub(crate) fn apply_cycle(&mut self, request: CycleRequest) -> Result<Option<Seq>, PlayError> {
        let CycleRequest { edit, bus } = request;
        let waiting = matches!(edit, CycleEdit::Install { .. } | CycleEdit::Resume { .. });
        if waiting && self.iteration_clock.is_none() && self.ctx.is_none() {
            ensure_ctx(self)?;
        }
        Ok(self.cycle_admit(edit, &bus))
    }
}
