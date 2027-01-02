use std::mem;

use kithara_bufpool::HasPool;
use kithara_command::{Outcome, Port as _, Receipt, Rejection, ScopedSender, SendError, Seq, When};
use kithara_config::ConfigOwner;
use kithara_events::EventBus;
use kithara_play::PlayError;
use kithara_render::bridge::DeckProtocol;
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_warp::SessionAxis;
use triple_buffer::{Input, Output, triple_buffer};

use super::{
    capacity::{CycleLimits, Reservation},
    command::{Cutoff, EditHeader, Operation, encode, stage_frame},
    event::{
        Binding, CycleEvent, CycleFault, CycleId, CycleObservation, CycleReject,
        CycleRevision as Revision, CycleState,
    },
    launch::{launch_window, resolve_launch, validate_bindings},
    runtime::CycleRuntime,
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
        timeline::SessionTimeline,
        transport::{TransportObservation, TransportProcessError},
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
        expected: Revision,
        snapshot: CycleSnapshot,
    },
    /// Hold the next unplayed event of `expected`.
    Pause { cycle: CycleId, expected: Revision },
    /// Resume `expected` from its held event.
    Resume { cycle: CycleId, expected: Revision },
    /// Stop `expected` and release its notes at the fence.
    Clear { cycle: CycleId, expected: Revision },
}

/// One cycle request with the bus that reports its outcome.
#[non_exhaustive]
pub struct CycleRequest {
    edit: CycleEdit,
    bus: EventBus,
    /// Bind admission and refusal here so hosts without requests can omit both.
    submit: fn(Self, Option<CyclePass<'_>>),
}

impl CycleRequest {
    /// A request whose outcome the owner reports on `bus`.
    #[must_use]
    pub fn new(edit: CycleEdit, bus: EventBus) -> Self {
        Self {
            edit,
            bus,
            submit: Self::submit,
        }
    }

    fn submit(self, mut pass: Option<CyclePass<'_>>) {
        if let Some(pass) = &mut pass {
            pass.cycles.drive = Some(drive);
        }
        let pass = pass.ok_or(CycleReject::Refused);
        let bus = &self.bus;
        let (cycle, expected, operation, snapshot) = match self.edit {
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
                let outcome = pass.and_then(|mut pass| {
                    pass.cycle_install(launch, bus, None, pass.launch_clock())
                });
                report(bus, None, outcome);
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
        let outcome = pass.and_then(|mut pass| {
            pass.cycle_change(cycle, expected, operation, snapshot.as_ref(), bus)
        });
        report(bus, Some(cycle), outcome);
    }
}

impl Drop for CycleEnvelope {
    fn drop(&mut self) {
        if let Some(request) = self.take::<CycleRequest>() {
            (request.submit)(request, None);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Launching,
    Running,
    Paused(SessionFrame),
    Clearing(SessionFrame),
    Faulted,
}

struct Pending {
    seq: Seq,
    header: EditHeader,
    bus: EventBus,
}

struct Launch {
    snapshot: CycleSnapshot,
    bindings: Vec<Binding>,
    origin: f64,
    grid: Option<f64>,
}

struct Record {
    current: EditHeader,
    prior: Vec<(SessionFrame, usize)>,
    phase: Phase,
    bindings: Vec<Binding>,
    lead: u32,
    limits: CycleLimits,
    bus: EventBus,
    pending: Option<Pending>,
    reported: Option<(CycleState, Revision, Option<Revision>)>,
    stopping: bool,
}

impl Record {
    fn check_phase(&self, operation: Operation) -> Result<(), CycleReject> {
        let paused = matches!(self.phase, Phase::Paused(_));
        match operation {
            Operation::Pause | Operation::Replace if paused => Err(CycleReject::Paused),
            Operation::Resume if !paused => Err(CycleReject::State),
            _ => Ok(()),
        }
    }

    fn drain(&mut self, end: SessionFrame, reservation: &mut Reservation) {
        for (_, events) in self.prior.extract_if(.., |(at, _)| *at <= end) {
            reservation.shrink(self.limits, self.current.period, events, &self.bindings);
        }
    }

    fn release(&mut self, reservation: &mut Reservation) {
        self.drain(SessionFrame::new(i64::MAX), reservation);
        let events = usize::from(self.current.events);
        reservation.release(self.limits, self.current.period, events, &self.bindings);
    }
}

impl Pending {
    fn new(seq: Seq, header: EditHeader, bus: &EventBus) -> Self {
        let bus = bus.clone();
        Self { seq, header, bus }
    }
}

enum Waiting {
    Launch(Launch, CycleLimits),
    Resume(Revision),
}

struct Deferred {
    cycle: CycleId,
    lead: u32,
    bus: EventBus,
    edit: Waiting,
}

#[derive(Default)]
pub(crate) struct CycleLedger {
    drive: Option<fn(&mut CyclePass<'_>, Work<'_>)>,
    records: Vec<Record>,
    deferred: Vec<Deferred>,
    reservation: Reservation,
    completed: Option<(SessionEpoch, SessionFrame)>,
    next_id: u32,
    next_generation: u32,
    cutoff: Option<Input<Cutoff>>,
    retired: u32,
}

impl CycleLedger {
    pub(crate) fn connect(&mut self) -> Output<Cutoff> {
        let (input, output) = triple_buffer(&Cutoff::default());
        self.cutoff = Some(input);
        output
    }

    pub(crate) fn demand(&self) -> usize {
        let active = self.records.iter().filter(|record| {
            let idle = matches!(record.phase, Phase::Paused(at)
                if self.completed >= Some((record.current.epoch, at)));
            !idle || record.pending.is_some() || record.stopping
        });
        self.deferred.len() + active.count()
    }

    fn observe(&mut self, observation: CycleObservation) {
        self.completed = Some((observation.epoch, observation.frame));
        let summaries = observation.summaries();
        self.records.retain_mut(|record| {
            if observation.epoch == record.current.epoch {
                record.drain(observation.frame, &mut self.reservation);
            }
            let cycle = record.current.cycle;
            let Some(&summary) = summaries.iter().find(|item| item.cycle == cycle) else {
                if let Phase::Clearing(at) = record.phase
                    && (observation.epoch, observation.frame) > (record.current.epoch, at)
                {
                    record.release(&mut self.reservation);
                    return false;
                }
                return true;
            };
            let state = (summary.state, summary.revision, summary.pending);
            if record.reported.replace(state) != Some(state) {
                record.bus.publish(CycleEvent::Observed { summary });
            }
            if let Some(fault) = summary.last_fault
                && record.phase != Phase::Faulted
            {
                record.phase = Phase::Faulted;
                record.bus.publish(CycleEvent::Faulted {
                    cycle,
                    revision: summary.revision,
                    fault,
                });
            }
            true
        });
    }

    pub(crate) fn retained(&self) -> bool {
        !self.records.is_empty() || !self.deferred.is_empty()
    }

    fn settle(&mut self, index: usize, header: EditHeader, applied: bool) -> bool {
        let record = &mut self.records[index];
        let faulted = record.phase == Phase::Faulted;
        if header.operation == Operation::Replace {
            let removed = if applied {
                mem::replace(&mut record.current, header)
            } else {
                header
            };
            let events = usize::from(removed.events);
            if applied && self.completed < Some((header.epoch, header.target)) {
                record.prior.push((header.target, events));
            } else {
                self.reservation
                    .shrink(record.limits, header.period, events, &record.bindings);
            }
        } else if applied && !faulted {
            record.phase = match header.operation {
                Operation::Install | Operation::Resume => Phase::Running,
                Operation::Pause => Phase::Paused(header.target),
                Operation::Clear => Phase::Clearing(stage_frame(header.target, record.lead)),
                Operation::Replace | Operation::Ack => record.phase,
            };
        }
        (header.operation == Operation::Ack && applied)
            || (header.operation == Operation::Install && !applied && !faulted)
    }

    pub(crate) fn tempo_lead(&self) -> u32 {
        let deferred = self.deferred.iter().map(|edit| edit.lead);
        let active = self.records.iter().filter_map(|record| {
            let live = matches!(record.phase, Phase::Launching | Phase::Running);
            let pending = record.pending.as_ref().map(|p| p.header.operation);
            (live || pending == Some(Operation::Resume)).then_some(record.lead)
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
        Rejection::Refused(TransportProcessError::CycleStaleProjection) => {
            CycleReject::StaleProjection
        }
        Rejection::Refused(_) => CycleReject::Refused,
        Rejection::Stale => CycleReject::StaleRevision,
    }
}

pub(crate) fn settle_cycle_receipt<T, S>(
    state: &mut SessionState<T, S>,
    receipt: &Receipt<HostProtocol>,
) -> bool {
    let commands = &receipt.batch().commands;
    let cycle = |part: &HostPart| matches!(part, HostPart::Cycle(_));
    let owned = !commands.is_empty() && commands.iter().all(cycle);
    if owned {
        state.cycle_work(Work::Receipt(receipt));
    }
    owned
}

fn settle_receipt(state: &mut CyclePass<'_>, receipt: &Receipt<HostProtocol>) {
    let seq = receipt.seq();
    let records = &mut state.cycles.records;
    let settled = records.iter_mut().enumerate().find_map(|(index, record)| {
        let pending = record.pending.take_if(|pending| pending.seq == seq)?;
        Some((index, pending))
    });
    let Some((index, pending)) = settled else {
        return;
    };
    let outcome = match receipt.outcome() {
        Outcome::Applied { .. } => Ok(pending.header.target),
        Outcome::Rejected(reason) => Err(rejected(*reason)),
    };
    if state.cycles.settle(index, pending.header, outcome.is_ok()) {
        let mut record = state.cycles.records.remove(index);
        record.release(&mut state.cycles.reservation);
    }
    if pending.header.operation == Operation::Ack {
        return;
    }
    if pending.header.operation == Operation::Clear {
        state.pump_cycles();
    }
    pending.bus.publish(CycleEvent::Settled {
        cycle: pending.header.cycle,
        revision: pending.header.revision,
        outcome,
    });
}

type Attempt = (CycleId, Option<Seq>);

fn report(bus: &EventBus, cycle: Option<CycleId>, outcome: Result<Attempt, CycleReject>) {
    bus.publish(match outcome {
        Ok((cycle, seq)) => CycleEvent::Admitted { cycle, seq },
        Err(reason) => CycleEvent::Refused { cycle, reason },
    });
}

/// Borrow the session resources for one owner operation without specializing
/// cycle admission on the stream or pool type.
struct CyclePass<'a> {
    cycles: &'a mut CycleLedger,
    channel: &'a mut Option<ScopedSender<HostProtocol, DeckProtocol>>,
    cycle_observation: &'a mut Option<Output<CycleObservation>>,
    transport: &'a mut Option<Output<TransportObservation>>,
    timeline: &'a SessionTimeline,
    reserved: Option<SessionEpoch>,
    clock: Option<PassClock>,
    limits: CycleLimits,
    scope: u64,
}

#[derive(Clone, Copy)]
enum Work<'a> {
    Receipt(&'a Receipt<HostProtocol>),
    Pump,
    Ack,
    Interrupt,
    Retire,
}

fn drive(pass: &mut CyclePass<'_>, work: Work<'_>) {
    match work {
        Work::Receipt(receipt) => settle_receipt(pass, receipt),
        Work::Pump => pass.pump_cycles(),
        Work::Ack => pass.post_acks(),
        Work::Interrupt => pass.interrupt_cycles(),
        Work::Retire => pass.retire(),
    }
}

impl<T, S> SessionState<T, S> {
    fn cycle_limits(&self) -> CycleLimits {
        if let Some(shape) = dispatch::stream_shape(self) {
            return CycleLimits::new(shape.sample_rate.get(), shape.max_block_frames.get());
        }
        let rate = self.settings.config().sample_rate().get();
        CycleLimits::new(rate, CYCLE_MAX_BLOCK_FALLBACK)
    }

    fn cycle_pass(&mut self) -> CyclePass<'_> {
        CyclePass {
            limits: self.cycle_limits(),
            cycles: &mut self.cycles,
            channel: &mut self.channel,
            cycle_observation: &mut self.cycle_observation,
            transport: &mut self.transport_observation,
            timeline: &self.timeline,
            reserved: self.reserved_session_grid.map(|grid| grid.epoch()),
            clock: self.iteration_clock,
            scope: u64::from(self.root.id()),
        }
    }

    fn cycle_work(&mut self, work: Work<'_>) {
        if let Some(drive) = self.cycles.drive
            && self.cycles.retained()
        {
            drive(&mut self.cycle_pass(), work);
        }
    }

    pub(crate) fn interrupt_cycles(&mut self) {
        self.cycle_work(Work::Interrupt);
    }

    pub(crate) fn pump_cycles(&mut self) {
        self.cycle_work(Work::Pump);
    }

    pub(crate) fn post_acks(&mut self) {
        self.cycle_work(Work::Ack);
    }

    pub(crate) fn retire_runtime(&mut self) {
        self.iteration_clock = None;
        settle_root_receipts(self);
        self.cycle_work(Work::Retire);
    }
}

impl CyclePass<'_> {
    fn cycle_change(
        &mut self,
        cycle: CycleId,
        expected: Revision,
        operation: Operation,
        snapshot: Option<&CycleSnapshot>,
        bus: &EventBus,
    ) -> Result<Attempt, CycleReject> {
        let index = self.cycle_record(cycle, expected)?;
        let record = &self.cycles.records[index];
        record.check_phase(operation)?;
        let lead = record.lead;
        let Some(clock) = self.clock else {
            if operation != Operation::Resume {
                return Err(CycleReject::Untimed);
            }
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
        };
        let period = record.current.period;
        let mut next = self.cycles.reservation;
        let (revision, events) = if let Some(snapshot) = snapshot {
            if snapshot.period() != period {
                return Err(CycleReject::PeriodChanged);
            }
            let prior: usize = record.prior.iter().map(|&(_, events)| events).sum();
            let total = prior + usize::from(record.current.events) + snapshot.len();
            record.limits.charge(period, total)?;
            next.grow(record.limits, period, snapshot.len(), &record.bindings)?;
            (expected.checked_next()?, snapshot.len())
        } else {
            (expected, 0)
        };
        let target = launch_window(clock.now, clock.delivery, lead).start;
        let key = (cycle, record.current.generation, record.current.epoch);
        let shape = (period, record.current.origin, events, 0);
        let header = EditHeader::try_new(operation, key, revision, target, Some(shape))?;
        let seq = self.cycle_send(header, lead, snapshot, &[])?;
        self.cycles.reservation = next;
        self.cycles.records[index].pending = Some(Pending::new(seq, header, bus));
        Ok((cycle, Some(seq)))
    }

    fn cycle_install(
        &mut self,
        launch: Launch,
        bus: &EventBus,
        assigned: Option<CycleId>,
        clock: Option<(PassClock, SessionEpoch)>,
    ) -> Result<Attempt, CycleReject> {
        validate_bindings(&launch.bindings)?;
        let snapshot = &launch.snapshot;
        let limits = self.limits;
        let mut next = self.cycles.reservation;
        next.reserve(limits, snapshot.period(), snapshot.len(), &launch.bindings)?;
        let cycle = if let Some(cycle) = assigned {
            cycle
        } else {
            let id = self.cycles.next_id;
            self.cycles.next_id = id.checked_add(1).ok_or(CycleReject::Overflow)?;
            CycleId::scoped(self.scope, id)
        };
        let seq = if let Some(clock) = clock {
            Some(self.cycle_launch(clock, launch, bus, cycle)?)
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
        bus: &EventBus,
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
        self.cycles.next_generation = generation.checked_add(1).ok_or(CycleReject::Overflow)?;
        let revision = Revision::first();
        let (period, events) = (launch.snapshot.period(), launch.snapshot.len());
        let shape = (period, resolved.beat, events, launch.bindings.len());
        let key = (cycle, generation, epoch);
        let at = resolved.frame;
        let header = EditHeader::try_new(Operation::Install, key, revision, at, Some(shape))?;
        let seq = self.cycle_send(header, lead, Some(&launch.snapshot), &launch.bindings)?;
        self.cycles.records.push(Record {
            current: header,
            prior: Vec::new(),
            phase: Phase::Launching,
            bindings: launch.bindings,
            lead,
            limits: self.limits,
            bus: bus.clone(),
            pending: Some(Pending::new(seq, header, bus)),
            reported: None,
            stopping: false,
        });
        Ok(seq)
    }

    fn cycle_record(&mut self, cycle: CycleId, expected: Revision) -> Result<usize, CycleReject> {
        let epoch = self
            .transport
            .as_mut()
            .map(|view| view.read().session_grid().epoch());
        let mut records = self.cycles.records.iter().enumerate();
        let (index, record) = records
            .find(|(_, record)| record.current.cycle == cycle)
            .ok_or(CycleReject::Unknown)?;
        if record.phase == Phase::Faulted {
            return Err(CycleReject::Faulted);
        }
        if epoch != Some(record.current.epoch) {
            return Err(CycleReject::StaleEpoch);
        }
        if record.current.revision != expected {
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
        header: EditHeader,
        lead: u32,
        snapshot: Option<&CycleSnapshot>,
        bindings: &[Binding],
    ) -> Result<Seq, CycleReject> {
        let at = stage_frame(header.target, lead);
        if self.clock.is_none_or(|clock| at < clock.earliest()) {
            return Err(CycleReject::Late);
        }
        self.channel
            .as_mut()
            .ok_or(CycleReject::Unanswered)?
            .send(When::At(at), encode(header, snapshot, bindings))
            .map_err(|error| match error {
                SendError::Full(_) => CycleReject::Capacity {
                    resource: "root batches",
                    required: 1,
                    available: 0,
                },
                _ => CycleReject::Unanswered,
            })
    }

    fn interrupt_cycles(&mut self) {
        self.resolve_deferred(None);
        for record in &mut self.cycles.records {
            record.stopping = true;
        }
        if let Some(cutoff) = self.cycles.cutoff.as_mut() {
            cutoff.write(Cutoff {
                interrupted: self.cycles.next_generation,
                retired: self.cycles.retired,
                interrupt: Some(CycleRuntime::interrupt_pending),
            });
        }
    }

    fn launch_clock(&self) -> Option<(PassClock, SessionEpoch)> {
        let clock = self.clock?;
        let snapshot = self.transport.as_ref()?.output_buffer().snapshot()?;
        let epoch = snapshot.session_epoch();
        if self.reserved.is_some_and(|reserved| reserved != epoch) {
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

    fn post_acks(&mut self) {
        let Some(channel) = self.channel.as_mut() else {
            return;
        };
        for record in &mut self.cycles.records {
            if record.phase != Phase::Faulted || record.pending.is_some() {
                continue;
            }
            let header = EditHeader {
                operation: Operation::Ack,
                events: 0,
                bindings: 0,
                ..record.current
            };
            let Ok(seq) = channel.send(When::Next, encode(header, None, &[])) else {
                break;
            };
            record.pending = Some(Pending::new(seq, header, &record.bus));
        }
    }

    fn pump_cycles(&mut self) {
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
        } in mem::take(&mut self.cycles.deferred)
        {
            if let Waiting::Launch(launch, limits) = &edit {
                let snapshot = &launch.snapshot;
                let reservation = &mut self.cycles.reservation;
                reservation.release(*limits, snapshot.period(), snapshot.len(), &launch.bindings);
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

    fn retire(&mut self) {
        self.observe_cycles();
        if !self.cycles.retained() {
            return;
        }
        self.cycles.retired = self.cycles.next_generation;
        self.interrupt_cycles();
        for record in self.cycles.records.drain(..) {
            if let Some(pending) = record.pending
                && pending.header.operation != Operation::Ack
            {
                pending.bus.publish(CycleEvent::Settled {
                    cycle: record.current.cycle,
                    revision: pending.header.revision,
                    outcome: Err(CycleReject::Unanswered),
                });
            }
            if !matches!(record.phase, Phase::Faulted | Phase::Launching) {
                record.bus.publish(CycleEvent::Faulted {
                    cycle: record.current.cycle,
                    revision: record.current.revision,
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
            (request.submit)(request, None);
            return Err(error.into());
        }
        (request.submit)(request, Some(self.cycle_pass()));
        Ok(())
    }
}
