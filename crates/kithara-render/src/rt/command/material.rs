use kithara_command::LevelInbox;
use kithara_signal::SessionFrame;

use super::{
    super::{processor::Deck, track::ReadPcm},
    state::{EndAction, RenderClock},
};
use crate::bridge::{DeckProtocol, DeckRefusal};

impl Deck {
    pub(crate) fn apply_boundary(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        start: SessionFrame,
        at: SessionFrame,
        clock: RenderClock<'_, '_>,
        read_pcm: ReadPcm,
    ) {
        if at == start {
            loop {
                let Some(due) = level.next_immediate(at) else {
                    break;
                };
                self.take_due(due, clock, read_pcm);
                self.resolve_armed(level, start, at);
            }
        }
        self.fire_material_cuts(level, start, at, clock, read_pcm);
    }

    fn fire_material_cuts(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        start: SessionFrame,
        at: SessionFrame,
        clock: RenderClock<'_, '_>,
        read_pcm: ReadPcm,
    ) {
        self.release_armed(level);
        for index in 0..self.armed.len() {
            let Some(armed) = self.armed[index] else {
                continue;
            };
            let EndAction::MaterialCut { deadline, epoch } = armed.action else {
                continue;
            };
            let slot = crate::bridge::Slot::new(u16::try_from(index).unwrap_or(u16::MAX));
            if epoch != self.epoch || !clock.is_valid() {
                self.armed[index] = None;
                if let Some(track) = self.tracks.at_mut(slot) {
                    track.recover_material();
                }
                if let Some(due) = level.resume(armed.seq, start, at) {
                    due.refuse(DeckRefusal::AxisRestarted);
                }
                continue;
            }
            if at < deadline {
                continue;
            }
            self.armed[index] = None;
            self.tails[index].clear();
            let applied = level
                .resume(armed.seq, start, at)
                .is_some_and(|due| self.take_due(due, clock, read_pcm));
            if !applied && let Some(track) = self.tracks.at_mut(slot) {
                track.recover_material();
            }
        }
    }

    pub(crate) fn material_cut_boundary(&self, at: SessionFrame) -> Option<usize> {
        self.armed
            .iter()
            .flatten()
            .filter_map(|armed| {
                let EndAction::MaterialCut { deadline, .. } = armed.action else {
                    return None;
                };
                Some(usize::try_from(deadline.frames_since(at).unwrap_or(0)).unwrap_or(usize::MAX))
            })
            .min()
    }
}
