use kithara_command::{LevelInbox, When};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::SessionAnchor;

use super::event::CycleFault;
use crate::session::queue::HostProtocol;

/// The committed tempo laws that follow the block. The transport seals them
/// once per block over the lookahead window, so a leaded projection never
/// sees a law that a later admission can still change.
#[derive(Debug)]
pub(super) struct Frontier {
    laws: Vec<(SessionFrame, SessionAnchor)>,
    steps: Vec<SessionFrame>,
    sealed: Vec<SessionFrame>,
    sealed_until: Option<SessionFrame>,
}

impl Frontier {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            laws: Vec::with_capacity(capacity),
            steps: Vec::with_capacity(capacity),
            sealed: Vec::with_capacity(capacity),
            sealed_until: None,
        }
    }

    /// The sealed laws at or after the block end, in frame order.
    pub(super) fn laws(&self) -> &[(SessionFrame, SessionAnchor)] {
        &self.laws
    }

    /// Seals the tempo laws through `end + lead`. An undecided proposal inside
    /// the window aborts. Only a published tempo step on the session axis
    /// counts, and a published step inside the window the previous block
    /// sealed faults.
    pub(super) fn seal(
        &mut self,
        root: &mut LevelInbox<'_, HostProtocol>,
        current: SessionAnchor,
        end: SessionFrame,
        lead: u32,
        epoch: SessionEpoch,
    ) -> Result<(), CycleFault> {
        self.laws.clear();
        self.steps.clear();
        let bound = end + FrameCount::new(lead as usize);
        root.abort_undecided(bound);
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
            if self
                .sealed_until
                .is_some_and(|until| at < until && !self.sealed.contains(&at))
            {
                return Err(CycleFault::SealedTempo);
            }
            if self.laws.len() == self.laws.capacity() {
                return Err(CycleFault::Capacity);
            }
            anchor = anchor
                .retarget_tempo(at, tempo.beats_per_second())
                .map_err(|_| CycleFault::Timing)?;
            self.laws.push((at, anchor));
            self.steps.push(at);
        }
        core::mem::swap(&mut self.steps, &mut self.sealed);
        self.sealed_until = Some(bound);
        Ok(())
    }
}
