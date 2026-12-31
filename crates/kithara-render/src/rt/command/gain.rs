use kithara_command::{Due, LevelInbox, Seq};
use kithara_signal::{SessionEpoch, SessionFrame};

use super::super::{processor::Deck, track::PlayerTrack};
use crate::bridge::{
    DeckPart, DeckProtocol, DeckRefusal, ParameterCurve, ProgramVerdict, Returned, Slot,
    SlotGainProgram, SlotState,
};

fn gain_program(commands: &mut [DeckPart], slot: Slot) -> &mut SlotGainProgram {
    commands
        .iter_mut()
        .find_map(|part| match part {
            DeckPart::Returned(Returned::GainProgram {
                slot: target,
                program,
                ..
            }) if *target == slot => Some(program),
            _ => None,
        })
        .expect("invariant: active output owns its slot program")
}

pub(in crate::rt) fn output_curve<'block>(
    level: &'block mut LevelInbox<'_, DeckProtocol>,
    seq: Option<Seq>,
    slot: Slot,
) -> Option<&'block ParameterCurve> {
    let commands = level
        .committed_mut(seq?)
        .expect("invariant: active output owns its committed batch");
    Some(gain_program(commands, slot).curve())
}

fn invalidates_output(part: &DeckPart, slot: Slot) -> bool {
    matches!(part,
        DeckPart::Stop { slot: target, .. }
        | DeckPart::Adopt { slot: target, .. }
        | DeckPart::Detach { slot: target }
        | DeckPart::Replace { slot: target, .. }
        | DeckPart::Attach { slot: target, .. } if *target == slot)
}

impl Deck {
    pub(in crate::rt) fn complete_output(
        &self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        seq: Seq,
    ) {
        if level
            .committed_mut(seq)
            .is_some_and(|commands| self.output_finished(commands, seq))
        {
            level.complete(seq, ());
        }
    }

    pub(in crate::rt) fn finish_gain(
        &self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        seq: Seq,
        slot: Slot,
        until: SessionFrame,
    ) {
        if let Some(commands) = level.committed_mut(seq) {
            let program = gain_program(commands, slot);
            if program.end() < until {
                program.set_verdict(ProgramVerdict::Completed);
            }
        }
        self.complete_output(level, seq);
    }

    pub(in crate::rt) fn interrupt_output(
        &mut self,
        due: &mut Due<'_, DeckProtocol>,
        part: &DeckPart,
    ) {
        let slot = match part {
            DeckPart::GainProgram { slot, .. }
            | DeckPart::Stop { slot, .. }
            | DeckPart::Adopt { slot, .. }
            | DeckPart::Detach { slot }
            | DeckPart::Replace { slot, .. } => *slot,
            _ => return,
        };
        let Some(track) = self.tracks.at_mut(slot) else {
            return;
        };
        let at = due.at();
        let current = due.seq();
        let curve = if let Some(seq) = track.output_program() {
            let commands = due
                .committed_mut(seq)
                .expect("invariant: active output owns its committed batch");
            Some(gain_program(commands, slot).curve())
        } else {
            None
        };
        let previous = if matches!(part, DeckPart::GainProgram { .. }) {
            track.supersede_output(curve, at)
        } else {
            track.revoke_output(current, curve, at)
        };
        if let Some(seq) = previous
            && let Some(commands) = due.committed_mut(seq)
            && self.output_finished(commands, seq)
        {
            due.complete(seq, ());
        }
    }

    pub(in crate::rt) fn observe_output_epoch(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        epoch: SessionEpoch,
    ) {
        if self.epoch == Some(epoch) {
            return;
        }
        self.cancel_program_epoch(level);
        for slot in self.tracks.slots() {
            let previous = self
                .tracks
                .at_mut(slot)
                .and_then(PlayerTrack::cancel_output);
            if let Some(seq) = previous {
                self.complete_output(level, seq);
            }
        }
        self.epoch = Some(epoch);
        self.output_meter.reset();
    }

    pub(in crate::rt) fn output_finished(&self, commands: &[DeckPart], seq: Seq) -> bool {
        !self.programs.has_seq(seq)
            && !self
                .tracks
                .slots()
                .any(|slot| self.tracks.at(slot).and_then(PlayerTrack::output_program) == Some(seq))
            && !commands
                .iter()
                .any(|part| matches!(part, DeckPart::Stop { .. }))
    }

    pub(in crate::rt) fn validate_output_programs(
        &self,
        commands: &[DeckPart],
    ) -> Result<(), DeckRefusal> {
        for (index, part) in commands.iter().enumerate() {
            let DeckPart::GainProgram {
                slot,
                binding,
                authority,
                ..
            } = part
            else {
                continue;
            };
            let track = self
                .tracks
                .at(*slot)
                .ok_or(DeckRefusal::Empty { slot: *slot })?;
            if self.epoch != Some(binding.epoch()) {
                return Err(DeckRefusal::AxisRestarted);
            }
            if track.slot_binding(binding.epoch()) != Some(*binding)
                || track.output_snapshot().authority() != *authority
                || track.state() == SlotState::Ended
                || commands.iter().any(|part| invalidates_output(part, *slot))
            {
                return Err(DeckRefusal::Outdated { slot: *slot });
            }
            if commands[..index].iter().any(|part| {
                matches!(part,
                DeckPart::GainProgram { slot: target, .. } if *target == *slot)
            }) {
                return Err(DeckRefusal::Occupied { slot: *slot });
            }
        }
        Ok(())
    }
}
