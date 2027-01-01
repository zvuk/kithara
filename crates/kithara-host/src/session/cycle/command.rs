use kithara_command::{Batch, Due, LevelInbox};
use kithara_signal::{SessionEpoch, SessionFrame};

use super::{
    event::{Binding, CycleId, CycleReject, CycleRevision, PreparedEvent},
    launch::lead_frames,
    runtime::{CycleRuntime, Finish},
    snapshot::CycleSnapshot,
};
use crate::{
    api::TransportRevision,
    consts::{CYCLE_MAX_BINDINGS, CYCLE_MAX_EVENTS},
    session::{
        queue::{HostPart, HostProtocol},
        transport::TransportProcessError,
    },
};

/// Generations below `interrupted` stop. Those below `retired` need no acknowledgement.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Cutoff {
    pub(crate) interrupted: u32,
    pub(crate) retired: u32,
    pub(crate) interrupt: Option<Interrupt>,
}

type Interrupt = fn(&mut CycleRuntime, &mut LevelInbox<'_, HostProtocol>, SessionFrame, Cutoff);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    Install,
    Replace,
    Pause,
    Resume,
    Clear,
    Ack,
}

impl Operation {
    pub(crate) const fn carries_snapshot(self) -> bool {
        matches!(self, Self::Install | Self::Replace)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EditHeader {
    pub(crate) operation: Operation,
    pub(crate) cycle: CycleId,
    pub(crate) generation: u32,
    pub(crate) epoch: SessionEpoch,
    pub(crate) revision: CycleRevision,
    pub(crate) target: SessionFrame,
    pub(crate) period: f64,
    pub(crate) origin: f64,
    pub(crate) events: u16,
    pub(crate) bindings: u8,
}

impl EditHeader {
    pub(crate) fn try_new(
        operation: Operation,
        (cycle, generation, epoch): (CycleId, u32, SessionEpoch),
        revision: CycleRevision,
        target: SessionFrame,
        shape: Option<(f64, f64, usize, usize)>,
    ) -> Result<Self, CycleReject> {
        let (period, origin, events, bindings) = shape.unwrap_or_default();
        Ok(Self {
            operation,
            cycle,
            generation,
            epoch,
            revision,
            target,
            period,
            origin,
            events: u16::try_from(events).map_err(|_| CycleReject::Events)?,
            bindings: u8::try_from(bindings).map_err(|_| CycleReject::Bindings)?,
        })
    }
}

type Execute =
    fn(&mut CycleRuntime, Due<'_, HostProtocol>, SessionEpoch, TransportRevision) -> Option<Finish>;

#[derive(Clone, Copy, Debug)]
pub(crate) enum CyclePart {
    Header(EditHeader, Execute),
    Event(PreparedEvent),
    Binding(Binding),
}

pub(crate) fn stage_frame(target: SessionFrame, lead: u32) -> SessionFrame {
    target - lead_frames(lead)
}

pub(crate) fn encode(
    header: EditHeader,
    snapshot: Option<&CycleSnapshot>,
    bindings: &[Binding],
) -> Batch<HostProtocol> {
    let snapshot = snapshot.filter(|_| header.operation.carries_snapshot());
    let bindings: &[Binding] = if snapshot.is_some() { bindings } else { &[] };
    let events: &[PreparedEvent] = snapshot.map_or(&[], CycleSnapshot::events);
    let mut commands: Vec<HostPart> = Vec::with_capacity(1 + events.len() + bindings.len());
    let first = CyclePart::Header(header, CycleRuntime::execute);
    commands.push(HostPart::Cycle(first));
    for &event in events {
        commands.push(HostPart::Cycle(CyclePart::Event(event)));
    }
    for &binding in bindings {
        commands.push(HostPart::Cycle(CyclePart::Binding(binding)));
    }
    Batch {
        commands,
        basis: Vec::new(),
    }
}

pub(crate) fn handler(parts: &[HostPart]) -> Result<Option<Execute>, TransportProcessError> {
    match parts.first() {
        Some(HostPart::Cycle(CyclePart::Header(_, execute))) => Ok(Some(*execute)),
        _ if parts.iter().any(|part| matches!(part, HostPart::Cycle(_))) => {
            Err(TransportProcessError::CycleEdit)
        }
        _ => Ok(None),
    }
}

pub(super) fn decode(parts: &[HostPart]) -> Option<(EditHeader, Execute)> {
    let [
        HostPart::Cycle(CyclePart::Header(header, execute)),
        rest @ ..,
    ] = parts
    else {
        return None;
    };
    let events = usize::from(header.events);
    let bindings = usize::from(header.bindings);
    if events > CYCLE_MAX_EVENTS || bindings > CYCLE_MAX_BINDINGS || rest.len() != events + bindings
    {
        return None;
    }
    let (event_parts, binding_parts) = rest.split_at_checked(events)?;
    let shaped = event_parts
        .iter()
        .all(|part| matches!(part, HostPart::Cycle(CyclePart::Event(_))))
        && binding_parts
            .iter()
            .all(|part| matches!(part, HostPart::Cycle(CyclePart::Binding(_))));
    let counted = match header.operation {
        Operation::Install => events > 0 && bindings > 0,
        Operation::Replace => events > 0 && bindings == 0,
        _ => events == 0 && bindings == 0,
    };
    (shaped && counted).then_some((*header, *execute))
}
