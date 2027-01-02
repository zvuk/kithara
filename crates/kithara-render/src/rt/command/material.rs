use kithara_command::{Due, LevelInbox, Target};
use kithara_signal::{FrameCount, SessionFrame};

use super::{
    super::{processor::Deck, track::ReadPcm},
    state::{Armed, EndAction, RenderClock},
};
use crate::bridge::{
    DeckPart, DeckProtocol, DeckRefusal, SlotState, protocol::MATERIAL_CUT_SECONDS,
};

pub(super) fn validate_cuts(commands: &[DeckPart]) -> Result<(), DeckRefusal> {
    let cut = matches!(commands.first(), Some(DeckPart::MaterialCut { .. }));
    if commands.iter().skip(1).any(|part| {
        matches!(part, DeckPart::MaterialCut { .. })
            || cut && matches!(part, DeckPart::ContinueSource { .. })
    }) {
        return Err(DeckRefusal::Deferral);
    }
    Ok(())
}

impl Deck {
    pub(super) fn start_material_cut<'a>(
        &mut self,
        mut due: Due<'a, DeckProtocol>,
    ) -> Option<Due<'a, DeckProtocol>> {
        let Some(&DeckPart::MaterialCut { from, entry }) = due.commands().first() else {
            return Some(due);
        };
        let index = from.index();
        if self.armed[index].is_some() {
            due.refuse(DeckRefusal::Occupied { slot: from });
            return None;
        }
        due.commands_mut().remove(0);
        let frames = FrameCount::for_seconds(MATERIAL_CUT_SECONDS, self.sample_rate);
        if entry != due.at() + frames {
            due.refuse(DeckRefusal::AxisRestarted);
            return None;
        }
        self.tails[index].limit(frames.get());
        if frames.get() == 0 {
            self.tails[index].clear();
            return Some(due);
        }
        if let Some(track) = self.tracks.at_mut(from)
            && track.state() == SlotState::Playing
        {
            track.material_cut();
        }
        let action = EndAction::MaterialCut {
            deadline: entry,
            epoch: self.epoch,
        };
        let seq = due.defer();
        self.armed[index] = Some(Armed { seq, action });
        None
    }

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
        for slot in self.tracks.slots() {
            let index = slot.index();
            let Some(armed) = self.armed[index] else {
                continue;
            };
            let EndAction::MaterialCut { deadline, epoch } = armed.action else {
                continue;
            };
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
