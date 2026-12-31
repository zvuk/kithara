use kithara_command::Batch;
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};

use super::{
    consts::{MAX_BINDINGS, MAX_EVENTS},
    event::{Binding, CycleId, CycleRevision, PreparedEvent},
    snapshot::CycleSnapshot,
};
use crate::session::queue::{HostPart, HostProtocol};

/// What one cycle edit does when it reaches its target frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    Install,
    Replace,
    Pause,
    Resume,
    Clear,
}

/// The identity, the target and the shape of one cycle edit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EditHeader {
    pub operation: Operation,
    pub cycle: CycleId,
    pub generation: u32,
    pub epoch: SessionEpoch,
    /// The revision the edit installs. A lifecycle edit repeats the active one.
    pub revision: CycleRevision,
    /// The first target frame the edit owns.
    pub target: SessionFrame,
    pub period: f64,
    pub origin: f64,
    pub events: u16,
    pub bindings: u8,
}

/// One part of the root batch that carries a cycle edit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CyclePart {
    Header(EditHeader),
    Event(PreparedEvent),
    Binding(Binding),
}

impl Operation {
    /// Whether the edit carries a snapshot and its bindings.
    pub(crate) const fn carries_snapshot(self) -> bool {
        matches!(self, Self::Install | Self::Replace)
    }
}

/// The frame the transport stages an edit at: a leaded dispatch runs `lead`
/// frames before its target.
pub(crate) fn stage_frame(target: SessionFrame, lead: u32) -> SessionFrame {
    target - FrameCount::new(usize::from(lead))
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
    let mut commands =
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
    if events > MAX_EVENTS || bindings > MAX_BINDINGS || rest.len() != events + bindings {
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
        Operation::Pause | Operation::Resume | Operation::Clear => events == 0 && bindings == 0,
    };
    (shaped && counted).then_some(*header)
}
