use core::mem;

use kithara_command::{LevelInbox, When};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::SessionAnchor;

use super::{event::CycleFault, launch::lead_frames};
use crate::{
    rt::{AppliedSpans, Span},
    session::{queue::HostProtocol, transport::TransportState},
};

#[derive(Debug)]
pub(super) struct Frontier {
    pub(super) laws: Vec<(SessionFrame, SessionAnchor)>,
    sealed: Vec<(SessionFrame, SessionAnchor)>,
    sealed_until: Option<SessionFrame>,
    sealed_anchor: Option<SessionAnchor>,
}

impl Frontier {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            laws: Vec::with_capacity(capacity),
            sealed: Vec::with_capacity(capacity),
            sealed_until: None,
            sealed_anchor: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.laws.clear();
        self.sealed.clear();
        self.sealed_until = None;
        self.sealed_anchor = None;
    }

    pub(super) fn drifts_into(
        &self,
        spans: &AppliedSpans,
        start: SessionFrame,
        end: SessionFrame,
    ) -> bool {
        let Some(until) = self.sealed_until else {
            return false;
        };
        let limit = until.min(end);
        let mut previous = self.sealed_anchor;
        let actual = spans
            .closed
            .iter()
            .chain(std::iter::once(&spans.current))
            .filter_map(|span| {
                let anchor = span.anchor?;
                let stepped = previous.replace(anchor) != Some(anchor);
                let frame = start + FrameCount::new(span.offset);
                (stepped && frame < limit).then_some((frame, anchor))
            });
        let expected = self
            .laws
            .iter()
            .copied()
            .filter(|(at, _)| *at >= start && *at < limit);
        !expected.eq(actual)
    }

    pub(super) fn seal(
        &mut self,
        root: &mut LevelInbox<'_, HostProtocol>,
        current: Span,
        end: SessionFrame,
        lead: u32,
        epoch: SessionEpoch,
    ) -> Result<(), CycleFault> {
        let bound = end + lead_frames(lead);
        root.abort_undecided(bound);
        self.sealed_anchor = current.anchor();
        mem::swap(&mut self.laws, &mut self.sealed);
        self.laws.clear();
        Self::collect(root, current, bound, epoch, &mut self.laws)?;
        let drifted = self
            .sealed_until
            .is_some_and(|until| self.drifts(end, until.min(bound)));
        self.sealed_until = Some(bound);
        if drifted {
            return Err(CycleFault::SealedTempo);
        }
        Ok(())
    }

    pub(super) fn collect(
        root: &LevelInbox<'_, HostProtocol>,
        mut current: Span,
        bound: SessionFrame,
        epoch: SessionEpoch,
        laws: &mut Vec<(SessionFrame, SessionAnchor)>,
    ) -> Result<(), CycleFault> {
        for (when, committed, commands) in root.scheduled() {
            let When::At(at) = when else {
                continue;
            };
            if at >= bound {
                break;
            }
            let foreign = !committed
                || commands
                    .iter()
                    .any(|part| part.validate_epoch(epoch).is_err());
            if foreign {
                continue;
            }
            let staged = TransportState::stage(commands, at, current, Ok(()))
                .map_err(|_| CycleFault::Timing)?;
            current = Span::new(0, staged.settings, staged.anchor);
            if !staged.retargeted {
                continue;
            }
            let anchor = staged.anchor.ok_or(CycleFault::Timing)?;
            if let Some((frame, previous)) = laws.last_mut()
                && *frame == at
            {
                *previous = anchor;
                continue;
            }
            if laws.len() == laws.capacity() {
                return Err(CycleFault::Capacity);
            }
            laws.push((at, anchor));
        }
        Ok(())
    }

    fn drifts(&self, end: SessionFrame, until: SessionFrame) -> bool {
        let inside = |(at, _): &(SessionFrame, SessionAnchor)| *at >= end && *at < until;
        !self
            .sealed
            .iter()
            .filter(|law| inside(law))
            .eq(self.laws.iter().filter(|law| inside(law)))
    }
}
