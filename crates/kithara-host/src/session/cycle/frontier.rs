use core::mem;

use kithara_command::{LevelInbox, When};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::SessionAnchor;

use super::{event::CycleFault, launch::lead_frames};
use crate::{rt::AppliedSpans, session::queue::HostProtocol};

/// The committed tempo laws that follow the block. The transport seals them
/// once per block over the lookahead window, so a leaded projection never
/// sees a law that a later admission can still change.
#[derive(Debug)]
pub(super) struct Frontier {
    pub(super) laws: Vec<(SessionFrame, SessionAnchor)>,
    sealed: Vec<(SessionFrame, SessionAnchor)>,
    sealed_until: Option<SessionFrame>,
    /// The law that held at the block end of the last seal.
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

    /// Forgets the seal: the axis restarted or no cycle leads any more.
    pub(super) fn reset(&mut self) {
        self.laws.clear();
        self.sealed.clear();
        self.sealed_until = None;
        self.sealed_anchor = None;
    }

    /// Whether a tempo step that applied inside the block `start..` lands
    /// before the bound of the last seal with a law the seal did not hold.
    pub(super) fn drifts_into(&self, spans: &AppliedSpans, start: SessionFrame) -> bool {
        let mut previous = self.sealed_anchor;
        spans
            .closed
            .iter()
            .chain(std::iter::once(&spans.current))
            .any(|span| {
                let Some(anchor) = span.anchor else {
                    return false;
                };
                let stepped = previous != Some(anchor);
                previous = Some(anchor);
                let frame = start + FrameCount::new(span.offset);
                stepped
                    && self.sealed_until.is_some_and(|until| frame < until)
                    && !self
                        .sealed
                        .iter()
                        .any(|(sealed, law)| *sealed == frame && *law == anchor)
            })
    }

    /// Seals the tempo laws through `end + lead`. An undecided proposal inside
    /// the window aborts first, so a later vote cannot change a law that a
    /// leaded projection saw.
    pub(super) fn seal(
        &mut self,
        root: &mut LevelInbox<'_, HostProtocol>,
        current: SessionAnchor,
        end: SessionFrame,
        lead: u32,
        epoch: SessionEpoch,
    ) -> Result<(), CycleFault> {
        let bound = end + lead_frames(lead);
        root.abort_undecided(bound);
        self.sealed_anchor = Some(current);
        mem::swap(&mut self.laws, &mut self.sealed);
        self.laws.clear();
        let mut anchor = current;
        for (when, committed, commands) in root.scheduled() {
            let When::At(at) = when else {
                continue;
            };
            if at >= bound {
                break;
            }
            let Some(tempo) = commands.iter().find_map(|part| part.tempo_step()) else {
                continue;
            };
            if !committed
                || commands
                    .iter()
                    .any(|part| part.validate_epoch(epoch).is_err())
            {
                continue;
            }
            if self.laws.len() == self.laws.capacity() {
                return Err(CycleFault::Capacity);
            }
            anchor = anchor
                .retarget_tempo(at, tempo.beats_per_second())
                .map_err(|_| CycleFault::Timing)?;
            self.laws.push((at, anchor));
        }
        let drifted = self
            .sealed_until
            .is_some_and(|until| self.drifts(end, until));
        self.sealed.clear();
        self.sealed.extend_from_slice(&self.laws);
        self.sealed_until = Some(bound);
        if drifted {
            return Err(CycleFault::SealedTempo);
        }
        Ok(())
    }

    /// Whether a law sealed for `end..until` is absent from or differs in the
    /// laws that follow it.
    fn drifts(&self, end: SessionFrame, until: SessionFrame) -> bool {
        let mut laws = self.laws.iter();
        self.sealed
            .iter()
            .filter(|(frame, _)| *frame >= end && *frame < until)
            .any(|sealed| {
                !laws
                    .by_ref()
                    .take_while(|law| law.0 <= sealed.0)
                    .any(|law| law == sealed)
            })
    }
}
