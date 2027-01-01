use kithara_command::{Due, LevelInbox, Seq, Target};
use kithara_signal::SessionFrame;
use kithara_sync::SessionAnchor;

use super::{
    super::{
        processor::Deck,
        track::{PlayerTrack, ReadPcm},
    },
    state::{Armed, EndAction, RenderClock, shifted_slot},
};
use crate::bridge::{
    DeckFxChange, DeckParameter, DeckPart, DeckProtocol, DeckRefusal, FxTarget, Returned, Slot,
};

fn validate_program_starts(commands: &[DeckPart], at: SessionFrame) -> Result<(), DeckRefusal> {
    let mut result = Ok(());
    for part in commands {
        match part {
            DeckPart::Program { program, .. } if program.start() != at => {
                return Err(DeckRefusal::ProgramClock {
                    parameter: program.parameter(),
                });
            }
            DeckPart::GainProgram { slot, program, .. }
                if result.is_ok() && program.manual_target().is_some() && program.start() != at =>
            {
                result = Err(DeckRefusal::Outdated { slot: *slot });
            }
            _ => {}
        }
    }
    result
}

impl Deck {
    pub(crate) fn arrivals(&mut self, level: &mut LevelInbox<'_, DeckProtocol>) {
        self.release_armed(level);
        while let Some(deferred) = level.next_deferred() {
            let (from, action) = match deferred.commands() {
                [DeckPart::Chain { from, to }]
                | [DeckPart::Chain { from, to }, DeckPart::SourceGuard(_)] => {
                    (*from, EndAction::Chain { to: *to })
                }
                [DeckPart::Adopt { slot, segment }]
                | [DeckPart::Adopt { slot, segment }, DeckPart::SourceGuard(_)] => {
                    (*slot, EndAction::Adopt { segment: *segment })
                }
                _ => {
                    deferred.refuse(DeckRefusal::Deferral);
                    continue;
                }
            };
            if let Err(reason) = self.validate(deferred.commands()) {
                deferred.refuse(reason);
                continue;
            }
            if self.armed[from.index()].is_some() {
                deferred.refuse(DeckRefusal::Occupied { slot: from });
                continue;
            }
            if let Some(seq) = deferred.park() {
                self.armed[from.index()] = Some(Armed { seq, action });
            }
        }
    }

    pub(crate) fn fire_ended(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        start: SessionFrame,
        at: SessionFrame,
        context_valid: bool,
        read_pcm: ReadPcm,
    ) {
        loop {
            let next = self
                .armed
                .iter()
                .enumerate()
                .filter_map(|(index, armed)| {
                    let armed = (*armed)?;
                    let from = Slot::new(u16::try_from(index).ok()?);
                    (!matches!(
                        armed.action,
                        EndAction::ContinueSource { .. } | EndAction::MaterialCut { .. }
                    ) && self
                        .tracks
                        .at(from)
                        .is_some_and(|track| track.state() == crate::bridge::SlotState::Ended))
                    .then_some((index, armed))
                })
                .min_by_key(|(_, armed)| armed.seq);
            let Some((index, armed)) = next else { break };
            self.armed[index] = None;
            let Some(mut due) = level.resume(armed.seq, start, at) else {
                continue;
            };
            if let Err(refusal) = self.validate(due.commands()) {
                due.refuse(refusal);
                continue;
            }
            let seq = due.seq();
            let part = due.commands_mut().remove(0);
            self.interrupt_output(&mut due, &part);
            match &part {
                DeckPart::Chain { from, to } => {
                    self.interrupt_stop(&mut due, *from, 0);
                    if to != from {
                        self.interrupt_stop(&mut due, *to, 0);
                    }
                }
                _ => {
                    if let Some(slot) = shifted_slot(&part) {
                        self.interrupt_stop(&mut due, slot, 0);
                    }
                }
            }
            if let Some(returned) = self.apply(part, at, seq, context_valid, read_pcm, None) {
                due.commands_mut().push(returned);
            }
            due.apply(());
            self.resolve_armed(level, start, at);
        }
    }

    pub(in crate::rt) fn release_armed(&mut self, level: &LevelInbox<'_, DeckProtocol>) {
        for (index, entry) in self.armed.iter_mut().enumerate() {
            if let Some(armed) = entry.filter(|armed| !level.is_parked(armed.seq)) {
                if matches!(armed.action, EndAction::MaterialCut { .. })
                    && let Some(track) = self
                        .tracks
                        .at_mut(Slot::new(u16::try_from(index).unwrap_or(u16::MAX)))
                {
                    track.recover_material();
                }
                *entry = None;
            }
        }
    }

    pub(crate) fn resolve_armed(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        start: SessionFrame,
        at: SessionFrame,
    ) {
        self.retire_stale_armed(level, start, at);
        self.release_armed(level);
        for index in 0..self.armed.len() {
            let Some(armed) = self.armed[index] else {
                continue;
            };
            let from = Slot::new(u16::try_from(index).unwrap_or(u16::MAX));
            let refusal = if self.tracks.at(from).is_none() {
                Some(DeckRefusal::Empty { slot: from })
            } else {
                match armed.action {
                    EndAction::Chain { to } if self.tracks.at(to).is_none() => {
                        Some(DeckRefusal::Empty { slot: to })
                    }
                    EndAction::Adopt { segment }
                        if self
                            .tracks
                            .at(from)
                            .is_some_and(|track| segment <= track.segment()) =>
                    {
                        Some(DeckRefusal::Outdated { slot: from })
                    }
                    _ => None,
                }
            };
            if let Some(refusal) = refusal {
                self.armed[index] = None;
                if let Some(due) = level.resume(armed.seq, start, at) {
                    due.refuse(refusal);
                }
            }
        }
    }

    /// Refuses the parked deferrals of a displaced source.
    fn retire_stale_armed(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        start: SessionFrame,
        at: SessionFrame,
    ) {
        for entry in &mut self.stale_armed {
            if let Some(armed) = entry.take()
                && let Some(due) = level.resume(armed.seq, start, at)
            {
                due.refuse(DeckRefusal::StaleGeneration);
            }
        }
    }

    /// Applies a standalone swap batch; the displaced state leaves in the receipt.
    fn swap_due(&mut self, mut due: Due<'_, DeckProtocol>) -> bool {
        let part = due.commands_mut().remove(0);
        match part {
            DeckPart::SwapSource {
                expected,
                next,
                mut prepared,
            } => {
                if let Err(reason) = self.swap_source(&mut due, &mut prepared, next) {
                    due.commands_mut().push(DeckPart::SwapSource {
                        expected,
                        next,
                        prepared,
                    });
                    due.refuse(reason);
                    return false;
                }
                due.commands_mut()
                    .push(DeckPart::Returned(Returned::Source(prepared)));
                due.apply(());
                true
            }
            other => {
                due.commands_mut().push(other);
                due.refuse(DeckRefusal::InvalidSource);
                false
            }
        }
    }

    pub(crate) fn take_due(
        &mut self,
        due: Due<'_, DeckProtocol>,
        clock: RenderClock<'_, '_>,
        read_pcm: ReadPcm,
    ) -> bool {
        self.take_due_with_prefix(due, clock, read_pcm, None)
    }

    pub(super) fn take_due_with_prefix(
        &mut self,
        mut due: Due<'_, DeckProtocol>,
        clock: RenderClock<'_, '_>,
        read_pcm: ReadPcm,
        prefix: Option<super::super::track::CutPrefix>,
    ) -> bool {
        let seq = due.seq();
        let at = match due.commands().first() {
            Some(DeckPart::MaterialCut { entry, .. }) => *entry,
            _ => due.at(),
        };
        let musical_anchor = match self.validate_due(due.commands(), seq, at, clock) {
            Ok(anchor) => anchor,
            Err(reason) => {
                due.refuse(reason);
                return false;
            }
        };
        if matches!(due.commands(), [DeckPart::SwapSource { .. }]) {
            return self.swap_due(due);
        }
        if let Some(DeckPart::MaterialCut { from, entry }) = due.commands().first() {
            let (from, entry) = (*from, *entry);
            if self.armed[from.index()].is_some() {
                due.refuse(DeckRefusal::Occupied { slot: from });
                return false;
            }
            due.commands_mut().remove(0);
            let frames = kithara_signal::FrameCount::for_seconds(
                crate::bridge::protocol::MATERIAL_CUT_SECONDS,
                self.sample_rate,
            );
            if entry != due.at() + frames {
                due.refuse(DeckRefusal::AxisRestarted);
                return false;
            }
            let playing = self
                .tracks
                .at(from)
                .is_some_and(|track| track.state() == crate::bridge::SlotState::Playing);
            self.tails[from.index()].limit(frames.get());
            if frames.get() > 0 {
                if playing && let Some(track) = self.tracks.at_mut(from) {
                    track.material_cut();
                }
                self.armed[from.index()] = Some(Armed {
                    seq: due.defer(),
                    action: EndAction::MaterialCut {
                        deadline: entry,
                        epoch: self.epoch,
                    },
                });
                return false;
            }
            self.tails[from.index()].clear();
        }
        let context_valid = clock.is_valid();
        let cut = match self.prepare_continuation(&mut due, context_valid, prefix) {
            Ok(super::continuation::Preparation::Ready(cut)) => cut,
            Ok(super::continuation::Preparation::Pending { from, prefix }) => {
                self.request_continuation_pcm(due.commands(), 0, |pcm, _, _| pcm.request_refill());
                let checked = due.at();
                self.armed[from.index()] = Some(Armed {
                    seq: due.defer(),
                    action: EndAction::ContinueSource {
                        checked,
                        prefix,
                        epoch: self.epoch,
                    },
                });
                return false;
            }
            Err(reason) => {
                due.refuse(reason);
                return false;
            }
        };
        let at = due.at();
        RenderClock::rebase_parts(musical_anchor, due.commands_mut(), at);
        let length = due.commands().len();
        for remaining in (0..length).rev() {
            let part = due.commands_mut().remove(0);
            self.interrupt_programs(&mut due, &part);
            if !cut.is_some_and(|cut| cut.carries(&part)) {
                self.interrupt_output(&mut due, &part);
            }
            if let Some(slot) = shifted_slot(&part) {
                self.interrupt_stop(&mut due, slot, remaining);
            }
            if let Some(returned) = self.apply(part, at, seq, context_valid, read_pcm, cut) {
                due.commands_mut().push(returned);
            }
        }
        if !self.output_finished(due.commands(), seq) {
            due.commit();
        } else {
            due.apply(());
        }
        true
    }

    pub(in crate::rt) fn validate(&mut self, commands: &[DeckPart]) -> Result<(), DeckRefusal> {
        self.generation.validate(commands)?;
        self.validate_output_programs(commands)?;
        self.validate_programs(commands)?;
        for (entry, slot) in self.held.iter_mut().zip(self.tracks.slots()) {
            *entry = self.tracks.at(slot).map(PlayerTrack::segment);
        }
        for part in commands {
            match part {
                DeckPart::Attach { slot, segment, .. } => {
                    let Some(entry) = self.held.get_mut(slot.index()) else {
                        return Err(DeckRefusal::Empty { slot: *slot });
                    };
                    if entry.is_some() {
                        return Err(DeckRefusal::Occupied { slot: *slot });
                    }
                    *entry = Some(*segment);
                }
                DeckPart::Detach { slot } => {
                    let Some(entry) = self
                        .held
                        .get_mut(slot.index())
                        .filter(|entry| entry.is_some())
                    else {
                        return Err(DeckRefusal::Empty { slot: *slot });
                    };
                    *entry = None;
                }
                DeckPart::Adopt { slot, segment } => {
                    let Some(entry) = self
                        .held
                        .get_mut(slot.index())
                        .filter(|entry| entry.is_some())
                    else {
                        return Err(DeckRefusal::Empty { slot: *slot });
                    };
                    if entry.is_some_and(|current| *segment <= current) {
                        return Err(DeckRefusal::Outdated { slot: *slot });
                    }
                    *entry = Some(*segment);
                }
                DeckPart::Replace { slot, segment, .. } => {
                    let Some(entry) = self.held.get_mut(slot.index()) else {
                        return Err(DeckRefusal::Empty { slot: *slot });
                    };
                    *entry = Some(*segment);
                }
                DeckPart::MaterialCut { from, .. } => {
                    if self.held.get(from.index()).is_none() {
                        return Err(DeckRefusal::Empty { slot: *from });
                    }
                }
                DeckPart::Start { slot, .. }
                | DeckPart::Stop { slot, .. }
                | DeckPart::Fade { slot, .. } => {
                    if !self.held.get(slot.index()).is_some_and(Option::is_some) {
                        return Err(DeckRefusal::Empty { slot: *slot });
                    }
                }
                DeckPart::Chain { from, to } => {
                    for slot in [*from, *to] {
                        if !self.held.get(slot.index()).is_some_and(Option::is_some) {
                            return Err(DeckRefusal::Empty { slot });
                        }
                    }
                }
                DeckPart::Fx(change) => {
                    self.validate_fx(change)?;
                }
                DeckPart::ContinueSource { .. }
                | DeckPart::SourceGuard(_)
                | DeckPart::SwapSource { .. }
                | DeckPart::Clock { .. }
                | DeckPart::Mix(_)
                | DeckPart::OutputMeter(_)
                | DeckPart::Eq(_)
                | DeckPart::GainProgram { .. }
                | DeckPart::Program { .. }
                | DeckPart::Returned(_) => {}
            }
        }
        Ok(())
    }

    fn validate_due(
        &mut self,
        commands: &[DeckPart],
        seq: Seq,
        at: SessionFrame,
        clock: RenderClock<'_, '_>,
    ) -> Result<Option<SessionAnchor>, DeckRefusal> {
        let musical_anchor = clock.musical_anchor(commands, at)?;
        if commands
            .iter()
            .any(|part| matches!(part, DeckPart::Chain { .. }))
        {
            return Err(DeckRefusal::Deferral);
        }
        self.validate(commands)?;
        if commands
            .iter()
            .skip(1)
            .any(|part| matches!(part, DeckPart::MaterialCut { .. }))
            || (matches!(commands.first(), Some(DeckPart::MaterialCut { .. }))
                && commands
                    .iter()
                    .any(|part| matches!(part, DeckPart::ContinueSource { .. })))
        {
            return Err(DeckRefusal::Deferral);
        }
        self.programs.validate_manual(commands, seq)?;
        validate_program_starts(commands, at)?;
        if !clock.is_valid()
            && commands.iter().any(|part| {
                matches!(
                    part,
                    DeckPart::GainProgram { .. }
                        | DeckPart::Program { .. }
                        | DeckPart::MaterialCut { .. }
                )
            })
        {
            return Err(DeckRefusal::AxisRestarted);
        }
        Ok(musical_anchor)
    }

    /// Check an FX change against the unit it names.
    fn validate_fx(&self, change: &DeckFxChange) -> Result<(), DeckRefusal> {
        let unit = change.unit();
        if unit >= self.render.fx_units() {
            return Err(DeckRefusal::MissingFxUnit { unit });
        }
        if let DeckFxChange::Param { change, .. } = change
            && !self.accepts_fx_range(unit, change.index, change.value..=change.value)
        {
            return Err(DeckRefusal::ParameterUnavailable {
                parameter: DeckParameter::Fx {
                    unit,
                    target: FxTarget::Param(change.index),
                },
            });
        }
        Ok(())
    }
}
