use kithara_command::Batch;
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};

use super::{
    event::{Binding, CycleId, CycleReject, CycleRevision, PreparedEvent},
    snapshot::CycleSnapshot,
};
use crate::{
    consts::{CYCLE_MAX_BINDINGS, CYCLE_MAX_EVENTS},
    session::queue::{HostPart, HostProtocol},
};

/// What one cycle edit does when it reaches the owner or the transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    Install,
    Replace,
    Pause,
    Resume,
    Clear,
    /// Retires a faulted cycle on the transport. It has no target frame.
    Ack,
    /// Stops one cycle for an output interruption. It has no target frame.
    Interrupt,
}

impl Operation {
    /// Whether the edit carries a snapshot and its bindings.
    pub(crate) const fn carries_snapshot(self) -> bool {
        matches!(self, Self::Install | Self::Replace)
    }

    /// Whether the edit waits for no target frame.
    pub(crate) const fn untargeted(self) -> bool {
        matches!(self, Self::Ack | Self::Interrupt)
    }
}

/// The identity, the target and the shape of one cycle edit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EditHeader {
    pub(crate) operation: Operation,
    pub(crate) cycle: CycleId,
    pub(crate) generation: u32,
    pub(crate) epoch: SessionEpoch,
    /// The revision the edit installs. A lifecycle edit repeats the active one.
    pub(crate) revision: CycleRevision,
    /// The first target frame the edit owns.
    pub(crate) target: SessionFrame,
    pub(crate) period: f64,
    pub(crate) origin: f64,
    pub(crate) events: u16,
    pub(crate) bindings: u8,
}

impl EditHeader {
    /// The header of one edit, or the rejection of a shape above its bounds.
    /// `shape` holds the period, the origin beat and
    /// the event and binding counts of a snapshot edit, or `None` for a
    /// lifecycle edit whose counts stay zero.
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

/// One part of the root batch that carries a cycle edit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CyclePart {
    Header(EditHeader),
    Event(PreparedEvent),
    Binding(Binding),
}

/// The frame the transport stages an edit at: a leaded dispatch runs `lead`
/// frames before its target.
pub(crate) fn stage_frame(target: SessionFrame, lead: u32) -> SessionFrame {
    target - FrameCount::new(usize::try_from(lead).unwrap_or(usize::MAX))
}

/// One root batch with a cycle edit and nothing else: the header, then the
/// events, then the bindings.
pub(crate) fn encode(
    header: EditHeader,
    snapshot: Option<&CycleSnapshot>,
    bindings: &[Binding],
) -> Batch<HostProtocol> {
    let snapshot = snapshot.filter(|_| header.operation.carries_snapshot());
    let bindings: &[Binding] = if snapshot.is_some() { bindings } else { &[] };
    let mut commands: Vec<HostPart> =
        Vec::with_capacity(1 + snapshot.map_or(0, |s| s.events().len()) + bindings.len());
    commands.push(HostPart::Cycle(CyclePart::Header(header)));
    if let Some(snapshot) = snapshot {
        commands.extend(
            snapshot
                .events()
                .iter()
                .map(|&event| HostPart::Cycle(CyclePart::Event(event))),
        );
    }
    commands.extend(
        bindings
            .iter()
            .map(|&binding| HostPart::Cycle(CyclePart::Binding(binding))),
    );
    Batch {
        basis: Vec::new(),
        commands,
    }
}

/// The header of a well-formed cycle batch: one header, the events and the
/// bindings the header counts, and no other part.
pub(crate) fn decode(parts: &[HostPart]) -> Option<EditHeader> {
    let [HostPart::Cycle(CyclePart::Header(header)), rest @ ..] = parts else {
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
        Operation::Replace => events > 0,
        _ => events == 0 && bindings == 0,
    };
    (shaped && counted).then_some(*header)
}
