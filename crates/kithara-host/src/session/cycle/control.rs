use kithara_bufpool::HasPool;
use kithara_command::{Batch, Outcome, Port as _, Receipt, Rejection, SendError, Seq, When};
use kithara_config::ConfigOwner;
use kithara_events::EventBus;
use kithara_play::PlayError;
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_warp::SessionAxis;

use super::{
    capacity::{CycleLimits, Reservation},
    command::{Cutoff, EditHeader, Operation, encode, stage_frame},
    event::{
        Binding, CycleEvent, CycleFault, CycleId, CycleObservation, CycleReject, CycleRevision,
        CycleState,
    },
    launch::{launch_window, resolve_launch, validate_bindings},
    snapshot::CycleSnapshot,
};
use crate::{
    PassClock,
    api::CycleEnvelope,
    consts::CYCLE_MAX_BLOCK_FALLBACK,
    session::{
        dispatch,
        queue::{HostPart, HostProtocol, settle_root_receipts},
        state::{SessionState, ensure_ctx},
        transport::TransportProcessError,
    },
};

/// What a caller asks the owner to do with one cycle.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum CycleEdit {
    /// Launch at `origin` without a grid. With a grid, use the first admissible
    /// `origin + k * grid` for integer `k >= 0`.
    Install {
        snapshot: CycleSnapshot,
        bindings: Vec<Binding>,
        origin: f64,
        grid: Option<f64>,
    },
    /// Replace `expected` at one fence. Keep the period, phase and bindings.
    Replace {
        cycle: CycleId,
        expected: CycleRevision,
        snapshot: CycleSnapshot,
    },
    /// Hold the next unplayed event of `expected`.
    Pause {
        cycle: CycleId,
        expected: CycleRevision,
    },
    /// Resume `expected` from its held event.
    Resume {
        cycle: CycleId,
        expected: CycleRevision,
    },
    /// Stop `expected` and release its notes at the fence.
    Clear {
        cycle: CycleId,
        expected: CycleRevision,
    },
}

type Encode = fn(EditHeader, Option<&CycleSnapshot>, &[Binding]) -> Batch<HostProtocol>;

/// Bind the processor and event channel at request construction so hosts that
/// never construct requests can omit both from the binary.
#[derive(Clone)]
struct CyclePort {
    events: EventBus,
    notify: fn(&EventBus, CycleEvent),
    encode: Encode,
}

impl CyclePort {
    fn publish(&self, event: CycleEvent) {
        (self.notify)(&self.events, event);
    }
}

/// One cycle request with the bus that reports its outcome.
#[non_exhaustive]
pub struct CycleRequest {
    edit: CycleEdit,
    bus: CyclePort,
}

impl CycleRequest {
    /// A request whose outcome the owner reports on `bus`.
    #[must_use]
    pub fn new(edit: CycleEdit, bus: EventBus) -> Self {
        let bus = CyclePort {
            events: bus,
            notify: EventBus::publish,
            encode,
        };
        Self { edit, bus }
    }

    fn refuse(self) {
        let cycle = match self.edit {
            CycleEdit::Install { .. } => None,
            CycleEdit::Replace { cycle, .. }
            | CycleEdit::Pause { cycle, .. }
            | CycleEdit::Resume { cycle, .. }
            | CycleEdit::Clear { cycle, .. } => Some(cycle),
        };
        report(&self.bus, cycle, Err(CycleReject::Refused));
    }
}

impl Drop for CycleEnvelope {
    fn drop(&mut self) {
        if let Some(request) = self.take::<CycleRequest>() {
            request.refuse();
        }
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

struct Pending {
    seq: Seq,
    header: EditHeader,
    bus: CyclePort,
}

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
    limits: CycleLimits,
    bus: CyclePort,
    pending: Option<Pending>,
    reported: Option<(CycleState, CycleRevision, Option<CycleRevision>)>,
    reported_fault: Option<CycleFault>,
    stopping: bool,
}

impl Record {
    fn release(&self, reservation: &mut Reservation) {
        reservation.release(self.limits, self.period, self.events, &self.bindings);
    }
}

impl Pending {
    fn new(seq: Seq, header: EditHeader, bus: &CyclePort) -> Self {
        Self {
            seq,
            header,
            bus: bus.clone(),
        }
    }
}

enum Waiting {
    Launch(Launch, CycleLimits),
    Resume(CycleRevision),
}

struct Deferred {
    cycle: CycleId,
    lead: u32,
    bus: CyclePort,
    edit: Waiting,
}

#[derive(Default)]
pub(crate) struct CycleLedger {
    records: Vec<Record>,
    deferred: Vec<Deferred>,
    reservation: Reservation,
    next_id: u32,
    next_generation: u32,
    cutoff: Option<triple_buffer::Input<Cutoff>>,
    retired: u32,
}

impl CycleLedger {
    pub(crate) fn connect(&mut self) -> triple_buffer::Output<Cutoff> {
        let (input, output) = triple_buffer::triple_buffer(&Cutoff::default());
        self.cutoff = Some(input);
        output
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

    fn observe(&mut self, observation: CycleObservation) {
        let summaries = observation.summaries();
        self.records.retain_mut(|record| {
            let Some(summary) = summaries.iter().find(|item| item.cycle == record.cycle) else {
                if let Phase::Clearing(at) = record.phase
                    && (observation.epoch, observation.frame) > (record.epoch, at)
                {
                    record.release(&mut self.reservation);
                    return false;
                }
                return true;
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

    pub(crate) fn retained(&self) -> bool {
        !self.records.is_empty() || !self.deferred.is_empty()
    }

    fn settle(
        &mut self,
        index: usize,
        pending: &Pending,
        outcome: Result<SessionFrame, CycleReject>,
    ) -> bool {
        let applied = outcome.is_ok();
        let record = &mut self.records[index];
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
                Operation::Ack => {}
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
            self.reservation
                .shrink(record.limits, record.period, events, &record.bindings);
        }
        match pending.header.operation {
            Operation::Ack => applied,
            Operation::Install => !applied && !faulted,
            _ => false,
        }
    }

    pub(crate) fn tempo_lead(&self) -> u32 {
        let deferred = self.deferred.iter().map(|edit| edit.lead);
        let active = self.records.iter().filter_map(|record| {
            let live = matches!(record.phase, Phase::Launching | Phase::Running);
            let resuming = record
                .pending
                .as_ref()
                .is_some_and(|pending| pending.header.operation == Operation::Resume);
            (live || resuming).then_some(record.lead)
        });
        deferred.chain(active).max().unwrap_or(0)
    }
}

fn cycle_lead(bindings: &[Binding]) -> u32 {
    bindings.iter().map(|b| b.lead).max().unwrap_or(0)
}

fn rejected(reason: Rejection<TransportProcessError>) -> CycleReject {
    match reason {
        Rejection::Late => CycleReject::Late,
        Rejection::Aborted => CycleReject::Aborted,
        Rejection::Unanswered => CycleReject::Unanswered,
        Rejection::Refused(TransportProcessError::CycleCapacity) => CycleReject::Capacity {
            resource: "release fences",
            required: 1,
            available: 0,
        },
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
    let seq = receipt.seq();
    let records = &mut state.cycles.records;
    let settled = records.iter_mut().enumerate().find_map(|(index, record)| {
        let pending = record.pending.take_if(|pending| pending.seq == seq)?;
        Some((index, pending))
    });
    let Some((index, pending)) = settled else {
        return true;
    };
    let outcome = match receipt.outcome() {
        Outcome::Applied { .. } => Ok(pending.header.target),
        Outcome::Rejected(reason) => Err(rejected(*reason)),
    };
    if state.cycles.settle(index, &pending, outcome) {
        let record = state.cycles.records.remove(index);
        record.release(&mut state.cycles.reservation);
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

type Attempt = (CycleId, Option<Seq>);

fn report(bus: &CyclePort, cycle: Option<CycleId>, outcome: Result<Attempt, CycleReject>) {
    bus.publish(match outcome {
        Ok((cycle, seq)) => CycleEvent::Admitted { cycle, seq },
        Err(reason) => CycleEvent::Refused { cycle, reason },
    });
}

impl<T, S> SessionState<T, S> {
    fn cycle_admit(&mut self, edit: CycleEdit, bus: &CyclePort) {
        let (cycle, expected, operation, snapshot) = match edit {
            CycleEdit::Install {
                snapshot,
                bindings,
                origin,
                grid,
            } => {
                let launch = Launch {
                    snapshot,
                    bindings,
                    origin,
                    grid,
                };
                let clock = self.launch_clock();
                report(bus, None, self.cycle_install(launch, bus, None, clock));
                return;
            }
            CycleEdit::Replace {
                cycle,
                expected,
                snapshot,
            } => (cycle, expected, Operation::Replace, Some(snapshot)),
            CycleEdit::Pause { cycle, expected } => (cycle, expected, Operation::Pause, None),
            CycleEdit::Resume { cycle, expected } => (cycle, expected, Operation::Resume, None),
            CycleEdit::Clear { cycle, expected } => (cycle, expected, Operation::Clear, None),
        };
        let outcome = self.cycle_change(cycle, expected, operation, snapshot.as_ref(), bus);
        report(bus, Some(cycle), outcome);
    }

    fn cycle_change(
        &mut self,
        cycle: CycleId,
        expected: CycleRevision,
        operation: Operation,
        snapshot: Option<&CycleSnapshot>,
        bus: &CyclePort,
    ) -> Result<Attempt, CycleReject> {
        let index = self.cycle_record(cycle, expected)?;
        let record = &self.cycles.records[index];
        let paused = record.phase == Phase::Paused;
        if paused && matches!(operation, Operation::Pause | Operation::Replace) {
            return Err(CycleReject::Paused);
        }
        let lead = record.lead;
        if operation == Operation::Resume {
            if !paused {
                return Err(CycleReject::State);
            }
            if self.iteration_clock.is_none() {
                if self.cycles.deferred.iter().any(|edit| edit.cycle == cycle) {
                    return Err(CycleReject::Busy);
                }
                self.cycles.deferred.push(Deferred {
                    cycle,
                    lead,
                    edit: Waiting::Resume(expected),
                    bus: bus.clone(),
                });
                return Ok((cycle, None));
            }
        }
        let clock = self.iteration_clock.ok_or(CycleReject::Untimed)?;
        let period = record.period;
        let mut next = self.cycles.reservation;
        let (revision, events) = if let Some(snapshot) = snapshot {
            if snapshot.period() != period {
                return Err(CycleReject::PeriodChanged);
            }
            next.grow(record.limits, period, snapshot.len(), &record.bindings)?;
            (expected.checked_next()?, snapshot.len())
        } else {
            (expected, 0)
        };
        let target = launch_window(clock.now, clock.delivery, lead).start;
        let key = (cycle, record.generation, record.epoch);
        let shape = (period, record.origin, events, 0);
        let header = EditHeader::try_new(operation, key, revision, target, Some(shape))?;
        let seq = self.cycle_send(bus, header, lead, snapshot, &[])?;
        self.cycles.reservation = next;
        self.cycles.records[index].pending = Some(Pending::new(seq, header, bus));
        Ok((cycle, Some(seq)))
    }

    fn cycle_epoch(&mut self) -> Option<SessionEpoch> {
        self.transport_observation
            .as_mut()
            .map(|view| view.read().session_grid().epoch())
    }

    fn cycle_install(
        &mut self,
        launch: Launch,
        bus: &CyclePort,
        assigned: Option<CycleId>,
        clock: Option<(PassClock, SessionEpoch)>,
    ) -> Result<Attempt, CycleReject> {
        validate_bindings(&launch.bindings)?;
        let snapshot = &launch.snapshot;
        let limits = self.cycle_limits();
        let mut next = self.cycles.reservation;
        next.reserve(limits, snapshot.period(), snapshot.len(), &launch.bindings)?;
        let cycle = if let Some(cycle) = assigned {
            cycle
        } else {
            let id = self.cycles.next_id;
            self.cycles.next_id = id.checked_add(1).ok_or(CycleReject::Overflow)?;
            CycleId::scoped(u64::from(self.root.id()), id)
        };
        let seq = if let Some(clock) = clock {
            Some(self.cycle_launch(clock, launch, limits, bus, cycle)?)
        } else {
            self.cycles.deferred.push(Deferred {
                cycle,
                lead: cycle_lead(&launch.bindings),
                edit: Waiting::Launch(launch, limits),
                bus: bus.clone(),
            });
            None
        };
        self.cycles.reservation = next;
        Ok((cycle, seq))
    }

    fn cycle_launch(
        &mut self,
        (clock, epoch): (PassClock, SessionEpoch),
        launch: Launch,
        limits: CycleLimits,
        bus: &CyclePort,
        cycle: CycleId,
    ) -> Result<Seq, CycleReject> {
        let lead = cycle_lead(&launch.bindings);
        let resolved = resolve_launch(
            self.timeline.trajectory(),
            launch.origin,
            launch.grid,
            launch_window(clock.now, clock.delivery, lead),
        )?;
        let generation = self.cycles.next_generation;
        let next = generation.checked_add(1).ok_or(CycleReject::Overflow)?;
        self.cycles.next_generation = next;
        let revision = CycleRevision::first();
        let (period, events) = (launch.snapshot.period(), launch.snapshot.len());
        let shape = (period, resolved.beat, events, launch.bindings.len());
        let key = (cycle, generation, epoch);
        let header = EditHeader::try_new(
            Operation::Install,
            key,
            revision,
            resolved.frame,
            Some(shape),
        )?;
        let seq = self.cycle_send(bus, header, lead, Some(&launch.snapshot), &launch.bindings)?;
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
            bindings: launch.bindings,
            lead,
            limits,
            bus: bus.clone(),
            pending: Some(pending),
            reported: None,
            reported_fault: None,
            stopping: false,
        });
        Ok(seq)
    }

    fn cycle_limits(&self) -> CycleLimits {
        if let Some(shape) = dispatch::stream_shape(self) {
            return CycleLimits::new(shape.sample_rate.get(), shape.max_block_frames.get());
        }
        CycleLimits::new(
            self.settings.config().sample_rate().get(),
            CYCLE_MAX_BLOCK_FALLBACK,
        )
    }

    fn cycle_record(
        &mut self,
        cycle: CycleId,
        expected: CycleRevision,
    ) -> Result<usize, CycleReject> {
        let epoch = self.cycle_epoch();
        let index = self
            .cycles
            .records
            .iter()
            .position(|record| record.cycle == cycle)
            .ok_or(CycleReject::Unknown)?;
        let record = &self.cycles.records[index];
        if record.phase == Phase::Faulted {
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

    fn cycle_send(
        &mut self,
        bus: &CyclePort,
        header: EditHeader,
        lead: u32,
        snapshot: Option<&CycleSnapshot>,
        bindings: &[Binding],
    ) -> Result<Seq, CycleReject> {
        let when = When::At(stage_frame(header.target, lead));
        if self.check_when(when).is_err() {
            return Err(CycleReject::Late);
        }
        self.channel
            .as_mut()
            .ok_or(CycleReject::Unanswered)?
            .send(when, (bus.encode)(header, snapshot, bindings))
            .map_err(|error| match error {
                SendError::Full(_) => CycleReject::Capacity {
                    resource: "root batches",
                    required: 1,
                    available: 0,
                },
                _ => CycleReject::Unanswered,
            })
    }

    pub(crate) fn interrupt_cycles(&mut self) {
        self.resolve_deferred(None);
        for record in &mut self.cycles.records {
            record.stopping = true;
        }
        if let Some(cutoff) = self.cycles.cutoff.as_mut() {
            cutoff.write(Cutoff {
                interrupted: self.cycles.next_generation,
                retired: self.cycles.retired,
            });
        }
    }

    fn launch_clock(&self) -> Option<(PassClock, SessionEpoch)> {
        let clock = self.iteration_clock?;
        let snapshot = self
            .transport_observation
            .as_ref()?
            .output_buffer()
            .snapshot()?;
        let epoch = snapshot.session_epoch();
        if self
            .reserved_session_grid
            .is_some_and(|grid| grid.epoch() != epoch)
        {
            return None;
        }
        let axis = SessionAxis::new(snapshot.anchor().sample_rate(), epoch);
        self.timeline.trajectory_on(axis)?;
        Some((clock, epoch))
    }

    fn observe_cycles(&mut self) {
        if let Some(output) = self.cycle_observation.as_mut() {
            self.cycles.observe(*output.read());
        }
    }

    pub(crate) fn post_acks(&mut self) {
        let Some(channel) = self.channel.as_mut() else {
            return;
        };
        for record in &mut self.cycles.records {
            if record.reported_fault.is_none() || record.pending.is_some() {
                continue;
            }
            let key = (record.cycle, record.generation, record.epoch);
            let zero = SessionFrame::new(0);
            let Ok(header) = EditHeader::try_new(Operation::Ack, key, record.revision, zero, None)
            else {
                break;
            };
            let Ok(seq) = channel.send(When::Next, (record.bus.encode)(header, None, &[])) else {
                break;
            };
            record.pending = Some(Pending::new(seq, header, &record.bus));
        }
    }

    pub(crate) fn pump_cycles(&mut self) {
        self.observe_cycles();
        self.post_acks();
        if !self.cycles.deferred.is_empty()
            && let Some(clock) = self.launch_clock()
        {
            self.resolve_deferred(Some(clock));
        }
    }

    fn resolve_deferred(&mut self, clock: Option<(PassClock, SessionEpoch)>) {
        for Deferred {
            cycle, bus, edit, ..
        } in std::mem::take(&mut self.cycles.deferred)
        {
            if let Waiting::Launch(launch, limits) = &edit {
                let snapshot = &launch.snapshot;
                self.cycles.reservation.release(
                    *limits,
                    snapshot.period(),
                    snapshot.len(),
                    &launch.bindings,
                );
            }
            let outcome = match edit {
                _ if clock.is_none() => Err(CycleReject::Aborted),
                Waiting::Launch(launch, _) => self.cycle_install(launch, &bus, Some(cycle), clock),
                Waiting::Resume(rev) => {
                    self.cycle_change(cycle, rev, Operation::Resume, None, &bus)
                }
            };
            report(&bus, Some(cycle), outcome);
        }
    }

    pub(crate) fn retire_runtime(&mut self) {
        self.iteration_clock = None;
        settle_root_receipts(self);
        self.observe_cycles();
        if !self.cycles.retained() {
            return;
        }
        self.cycles.retired = self.cycles.next_generation;
        self.interrupt_cycles();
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
}

impl<T, S: HasPool<f32> + Send + Sync + 'static> SessionState<T, S> {
    pub(crate) fn apply_cycle(&mut self, request: CycleRequest) -> Result<(), PlayError> {
        if self.stream.is_none()
            && matches!(
                request.edit,
                CycleEdit::Install { .. } | CycleEdit::Resume { .. }
            )
            && let Err(error) = ensure_ctx(self)
        {
            request.refuse();
            return Err(error.into());
        }
        self.cycle_admit(request.edit, &request.bus);
        Ok(())
    }
}
