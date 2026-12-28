use kithara_command::{Due, LevelInbox, ScopeId, Seq};
use kithara_effects::{FxParamDescriptor, FxParamMapping};
use kithara_signal::{SessionEpoch, SessionFrame};

use super::{
    super::processor::Deck,
    parameter::{ManualGlide, ParameterState, ProgramState},
};
use crate::{
    bridge::{
        DeckEqChange, DeckFxChange, DeckMixSettingsChange, DeckParameter, DeckPart, DeckProgram,
        DeckProtocol, DeckRefusal, DeckSnapshot, FxSlotAddress, FxTarget, LayoutRevision,
        ParameterCurve, ParameterSnapshot, ProgramVerdict, Returned,
    },
    rt::FxSlotStore,
};

/// Layout of each deck parameter's program state.
/// Order: fixed controls, EQ bands, unit routes, then unit effect parameters.
/// Each unit reserves width for the effect declaring the most parameters.
#[derive(Clone, Copy)]
struct Slots {
    bands: usize,
    units: usize,
    params: usize,
}

impl Slots {
    const fn count(self) -> usize {
        self.params_start() + self.units * self.params
    }

    const fn eq(self, index: usize) -> bool {
        index >= DeckParameter::EQ_START && index < self.fx_start()
    }

    const fn fx_start(self) -> usize {
        DeckParameter::eq_index(self.bands)
    }

    fn of(self, parameter: DeckParameter) -> Option<usize> {
        match parameter {
            DeckParameter::EqBand { band, .. } => {
                (band < self.bands).then(|| DeckParameter::eq_index(band))
            }
            DeckParameter::Fx {
                unit,
                target: FxTarget::Route,
                ..
            } => self.route(unit),
            DeckParameter::Fx {
                unit,
                target: FxTarget::Param(index),
                ..
            } => self.param(unit, index),
            fixed => fixed.fixed(),
        }
    }

    fn param(self, unit: usize, index: usize) -> Option<usize> {
        (unit < self.units && index < self.params)
            .then(|| self.params_start() + unit * self.params + index)
    }

    const fn params_start(self) -> usize {
        DeckParameter::eq_index(self.bands) + self.units
    }

    fn route(self, unit: usize) -> Option<usize> {
        (unit < self.units).then(|| self.fx_start() + unit)
    }
}

pub(in crate::rt) struct DeckPrograms {
    scope: ScopeId,
    layout: Option<Seq>,
    slots: Slots,
    fields: Vec<ParameterState>,
    values: Vec<Vec<f64>>,
}

impl DeckPrograms {
    /// Room for `bands` EQ bands and for every parameter `fx` declare, one
    /// unit per effect, each row `capacity` frames long.
    pub(in crate::rt) fn new<'a>(
        scope: ScopeId,
        bands: usize,
        fx: impl IntoIterator<Item = &'a [FxParamDescriptor]>,
        capacity: usize,
    ) -> Self {
        let fx: Vec<&[FxParamDescriptor]> = fx.into_iter().collect();
        let slots = Slots {
            bands,
            units: fx.len(),
            params: fx.iter().map(|params| params.len()).max().unwrap_or(0),
        };
        let count = slots.count();
        let mut fields = vec![ParameterState::default(); count];
        for (unit, params) in fx.iter().enumerate() {
            for (index, descriptor) in params.iter().enumerate() {
                if let Some(field) = slots.param(unit, index).and_then(|at| fields.get_mut(at)) {
                    field.logarithmic = descriptor.mapping() == Some(FxParamMapping::Log);
                }
            }
        }
        Self {
            scope,
            layout: None,
            slots,
            fields,
            values: (0..count).map(|_| Vec::with_capacity(capacity)).collect(),
        }
    }

    pub(in crate::rt) fn any_applied(&self) -> bool {
        self.values.iter().any(|row| !row.is_empty())
            || self
                .fields
                .iter()
                .any(|field| field.program.applied().is_some())
    }

    pub(in crate::rt) fn begin(&mut self, parameter: DeckParameter, seq: Seq) {
        if let Some(field) = self
            .slots
            .of(parameter)
            .and_then(|index| self.fields.get_mut(index))
        {
            field.begin(seq);
        }
    }

    pub(in crate::rt) fn eq_values(&self) -> &[Vec<f64>] {
        self.values
            .get(DeckParameter::EQ_START..self.slots.fx_start())
            .unwrap_or_default()
    }

    pub(in crate::rt) fn has_seq(&self, seq: Seq) -> bool {
        self.fields
            .iter()
            .any(|field| field.program.active() == Some(seq))
    }

    pub(in crate::rt) fn is_manual_param(&self, unit: usize, index: usize) -> bool {
        self.slots.param(unit, index).is_some_and(|slot| {
            let field = &self.fields[slot];
            field.program.is_manual() && field.manual.is_none() && self.values[slot].is_empty()
        })
    }

    pub(in crate::rt) fn owner(&self, parameter: DeckParameter) -> Option<Seq> {
        self.slots
            .of(parameter)
            .and_then(|index| self.fields.get(index))
            .and_then(|field| field.program.applied())
    }

    pub(in crate::rt) fn param_field_mut(
        &mut self,
        unit: usize,
        index: usize,
    ) -> Option<&mut ParameterState> {
        let slot = self.slots.param(unit, index)?;
        self.fields.get_mut(slot)
    }

    /// The value a program prepared for effect parameter `index` of `unit`
    /// over the next `frames` frames.
    pub(in crate::rt) fn param_values(
        &self,
        unit: usize,
        index: usize,
        frames: usize,
    ) -> Option<&[f64]> {
        self.slots
            .param(unit, index)
            .and_then(|slot| self.values(slot, frames))
    }

    pub(in crate::rt) fn publish(
        &self,
        snapshot: &mut DeckSnapshot,
        epoch: Option<SessionEpoch>,
        channels: [f64; DeckParameter::CHANNELS],
        knob: f64,
        mut routes: impl Iterator<Item = f64>,
        delivered: impl Fn(usize, usize) -> Option<f64>,
    ) {
        snapshot.epoch = epoch;
        let layout = epoch.map(|_| LayoutRevision::new(self.scope, self.layout));
        snapshot.eq.set_layout(layout);
        for (index, field) in self.fields.iter().enumerate() {
            let program = field.program.applied();
            let authority = field.authority;
            if let Some(channel) = snapshot.channels.get_mut(index) {
                *channel = ParameterSnapshot::new(Some(channels[index]), program, authority);
            } else if index == DeckParameter::FILTER {
                snapshot.filter.publish(knob, program, authority);
            } else if self.slots.eq(index) {
                let band = index - DeckParameter::EQ_START;
                snapshot.eq.publish_program(band, program, authority);
            } else if index < self.slots.params_start() {
                if let (Some(unit), Some(route)) = (
                    snapshot.fx.get_mut(index - self.slots.fx_start()),
                    routes.next(),
                ) {
                    unit.route = ParameterSnapshot::new(Some(route), program, authority);
                }
            } else {
                let offset = index - self.slots.params_start();
                let (unit, param) = (offset / self.slots.params, offset % self.slots.params);
                if let Some(entry) = snapshot
                    .fx
                    .get_mut(unit)
                    .and_then(|fx| fx.params.get_mut(param))
                {
                    *entry = ParameterSnapshot::new(delivered(unit, param), program, authority);
                }
            }
        }
    }

    /// The route a program prepared for `unit` over the next `frames` frames.
    pub(in crate::rt) fn route_values(&self, unit: usize, frames: usize) -> Option<&[f64]> {
        self.slots
            .route(unit)
            .and_then(|index| self.values(index, frames))
    }

    pub(in crate::rt) fn values(&self, index: usize, frames: usize) -> Option<&[f64]> {
        self.values
            .get(index)
            .filter(|values| !values.is_empty())
            .and_then(|values| values.get(..frames))
    }

    pub(in crate::rt) fn update_sample_rate(&mut self, rate: std::num::NonZeroU32) {
        let glides = self
            .fields
            .iter_mut()
            .filter_map(|field| field.manual.as_mut());
        for manual in glides {
            manual.smoother.update_sample_rate(rate);
        }
    }

    pub(in crate::rt) fn write(
        &mut self,
        level: &LevelInbox<'_, DeckProtocol>,
        at: SessionFrame,
        frames: usize,
    ) {
        for index in 0..self.fields.len() {
            let seq = self
                .fields
                .get(index)
                .and_then(|field| field.program.active());
            if let Some(curve) = seq
                .and_then(|seq| level.committed(seq))
                .and_then(|commands| program_in(self.slots, commands, index))
                .map(DeckProgram::curve)
            {
                self.write_curve(index, curve, at, frames);
            } else if let Some(values) = self.values.get_mut(index) {
                values.clear();
                let field = &mut self.fields[index];
                if let Some(manual) = &mut field.manual
                    && frames <= values.capacity()
                {
                    values.resize(frames, 0.0);
                    manual.write(values);
                    if manual.smoother.has_settled() {
                        field.manual = None;
                    }
                }
            }
        }
    }

    pub(in crate::rt) fn write_curve(
        &mut self,
        index: usize,
        curve: &ParameterCurve,
        at: SessionFrame,
        frames: usize,
    ) {
        if let (Some(field), Some(values)) =
            (self.fields.get_mut(index), self.values.get_mut(index))
            && frames <= values.capacity()
        {
            values.resize(frames, 0.0);
            field.write(curve, at, values);
        }
    }
}

fn program_in(slots: Slots, commands: &[DeckPart], index: usize) -> Option<&DeckProgram> {
    commands.iter().find_map(|part| match part {
        DeckPart::Program { program, .. } | DeckPart::Returned(Returned::Program(program))
            if slots.of(program.parameter()) == Some(index) =>
        {
            Some(program)
        }
        _ => None,
    })
}

fn supersede(
    slots: Slots,
    commands: &mut [DeckPart],
    index: usize,
    field: &mut ParameterState,
    at: SessionFrame,
) -> Option<(DeckParameter, f64)> {
    let program = commands.iter_mut().find_map(|part| match part {
        DeckPart::Returned(Returned::Program(program))
            if slots.of(program.parameter()) == Some(index) =>
        {
            Some(program)
        }
        _ => None,
    })?;
    program.set_verdict(ProgramVerdict::Superseded);
    let value = field.takeover_value(program.curve(), at, 0.0);
    Some((program.parameter(), value))
}

fn cancels(slots: Slots, part: &DeckPart, index: usize) -> bool {
    let parameter = match part {
        DeckPart::Eq(DeckEqChange::Layout(_) | DeckEqChange::Reset) => {
            return slots.eq(index);
        }
        DeckPart::Eq(DeckEqChange::Gain { band, .. }) => {
            return slots.eq(index) && index == DeckParameter::eq_index(*band);
        }
        DeckPart::Fx(DeckFxChange::Route { unit, .. }) => return slots.route(*unit) == Some(index),
        DeckPart::Program { program, .. } => return slots.of(program.parameter()) == Some(index),
        DeckPart::Mix(DeckMixSettingsChange::Trim(_)) => DeckParameter::TRIM,
        DeckPart::Mix(DeckMixSettingsChange::Volume(_)) => DeckParameter::VOLUME,
        DeckPart::Mix(DeckMixSettingsChange::Crossfader(_)) => DeckParameter::CROSSFADER,
        DeckPart::Mix(DeckMixSettingsChange::Filter(_)) => DeckParameter::FILTER,
        _ => return false,
    };
    parameter == index
}

impl Deck {
    pub(in crate::rt) fn begin_fx_block(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        fx_slots: Option<&FxSlotStore>,
        frames: usize,
        start: SessionFrame,
    ) -> bool {
        let Some(store) = fx_slots else {
            return false;
        };
        if self.fx_store_revision != store.before_revision() {
            self.sync_fx_before_block(level, store, start);
        }
        let dirty = store.has_block_changes() || self.fx_store_revision != store.revision();
        if frames == 0 && dirty {
            self.render.sync_fx_slots(store, &self.programs, 0);
            self.fx_store_revision = store.revision();
        }
        dirty
    }

    pub(in crate::rt) fn finish_fx_block(&mut self, fx: Option<&FxSlotStore>, dirty: bool) {
        if let Some(store) = fx.filter(|_| dirty) {
            self.fx_store_revision = store.revision();
        }
    }

    pub(in crate::rt) fn apply_fx_changes_at(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        fx_slots: Option<&FxSlotStore>,
        offset: usize,
        at: SessionFrame,
    ) {
        let Some(store) = fx_slots.filter(|s| s.has_block_changes()) else {
            return;
        };
        for e in store.changes_at(offset) {
            let FxSlotAddress::Rack(s) = e.change.slot else {
                continue;
            };
            self.take_fx_param(level, s, e.change.change.index, e.change.change.value, at);
            if let Some(field) = self.programs.param_field_mut(s, e.change.change.index) {
                (field.authority, field.seen_revision) = (Some(e.seq), e.revision);
            }
        }
    }

    fn take_fx_param(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        unit: usize,
        param: usize,
        target: f64,
        at: SessionFrame,
    ) {
        let slots = self.programs.slots;
        let Some(index) = slots.param(unit, param) else {
            return;
        };
        self.programs.values[index].clear();
        let field = &mut self.programs.fields[index];
        let previous = field.program.active();
        let origin = previous
            .and_then(|seq| level.committed_mut(seq))
            .and_then(|commands| supersede(slots, commands, index, field, at))
            .map(|(_, value)| value)
            .or_else(|| field.manual.as_ref().map(ManualGlide::current_value));
        field.manual = origin.map(|value| ManualGlide::effect(value, target, self.sample_rate));
        field.program = ProgramState::Manual;
        field.origin = None;
        if let Some(seq) = previous {
            self.complete_output(level, seq);
        }
    }

    pub(in crate::rt) fn cancel_program_epoch(&mut self, level: &mut LevelInbox<'_, DeckProtocol>) {
        self.fx_store_revision = 0;
        for index in 0..self.programs.fields.len() {
            self.programs.values[index].clear();
            let Some(field) = self.programs.fields.get_mut(index) else {
                continue;
            };
            let previous = field.program.active();
            field.program = ProgramState::Manual;
            field.origin = None;
            field.manual = None;
            if let Some(seq) = previous {
                self.complete_output(level, seq);
            }
        }
    }

    pub(in crate::rt) fn sync_fx_before_block(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        store: &FxSlotStore,
        at: SessionFrame,
    ) {
        let units = self.render.fx_units().min(store.rack_slots());
        for unit in 0..units {
            let slot = FxSlotAddress::Rack(unit);
            for idx in 0..store.param_count(slot) {
                let Some((target, auth, rev)) = store.before_param(slot, idx) else {
                    continue;
                };
                let Some(f) = self.programs.param_field_mut(unit, idx) else {
                    continue;
                };
                if f.seen_revision == rev {
                    continue;
                }
                let was_init = f.seen_revision != 0;
                (f.seen_revision, f.authority) = (rev, auth);
                if was_init {
                    self.take_fx_param(level, unit, idx, target, at);
                }
            }
        }
    }

    pub(in crate::rt) fn finish_programs(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        at: SessionFrame,
    ) {
        for index in 0..self.programs.fields.len() {
            let Some(field) = self.programs.fields.get_mut(index) else {
                continue;
            };
            let Some(seq) = field.program.active() else {
                continue;
            };
            let ended = level
                .committed(seq)
                .and_then(|commands| program_in(self.programs.slots, commands, index))
                .is_some_and(|program| at >= program.end());
            if ended {
                field.program = ProgramState::Held(seq);
                self.complete_output(level, seq);
            }
        }
    }

    pub(in crate::rt) fn interrupt_programs(
        &mut self,
        due: &mut Due<'_, DeckProtocol>,
        part: &DeckPart,
    ) {
        for index in 0..self.programs.fields.len() {
            if !cancels(self.programs.slots, part, index) {
                continue;
            }
            let Some(field) = self.programs.fields.get_mut(index) else {
                continue;
            };
            let previous = field.program.active();
            let at = due.at();
            let origin = previous
                .and_then(|seq| due.committed_mut(seq))
                .and_then(|commands| supersede(self.programs.slots, commands, index, field, at))
                .or_else(|| match part {
                    DeckPart::Mix(DeckMixSettingsChange::Filter(_)) => field
                        .manual
                        .as_ref()
                        .map(|glide| (DeckParameter::Filter, glide.current_value())),
                    _ => None,
                });
            field.program = ProgramState::Manual;
            let replacing = matches!(part, DeckPart::Program { .. });
            field.origin = origin.map(|(_, value)| (at, value)).filter(|_| replacing);
            field.manual = None;
            if !replacing {
                field.authority = Some(due.seq());
                if let Some((parameter, value)) = origin {
                    self.seed_manual(parameter, value, part);
                }
            }
            if let Some(seq) = previous
                && due
                    .committed_mut(seq)
                    .is_some_and(|commands| self.output_finished(commands, seq))
            {
                due.complete(seq, ());
            }
        }
        if let DeckPart::Eq(DeckEqChange::Layout(_)) = part {
            self.programs.layout = Some(due.seq());
            let eq = DeckParameter::EQ_START..self.programs.slots.fx_start();
            if let Some(fields) = self.programs.fields.get_mut(eq) {
                fields.fill(ParameterState::default());
            }
        }
    }

    fn seed_manual(&mut self, parameter: DeckParameter, value: f64, part: &DeckPart) {
        match (parameter, part) {
            (DeckParameter::Filter, DeckPart::Mix(DeckMixSettingsChange::Filter(target))) => {
                self.programs.fields[DeckParameter::FILTER].manual = Some(ManualGlide::native(
                    value,
                    f64::from(*target),
                    self.sample_rate,
                ));
            }
            (
                DeckParameter::EqBand { band, .. },
                DeckPart::Eq(DeckEqChange::Gain { .. } | DeckEqChange::Reset),
            ) => {
                let bands = DeckParameter::EQ_START..self.programs.slots.fx_start();
                let rows = &mut self.programs.values[bands];
                for row in &mut *rows {
                    row.clear();
                }
                rows[band].push(value);
                self.render.seed_eq(rows);
            }
            (
                DeckParameter::Fx {
                    unit,
                    target: FxTarget::Route,
                },
                _,
            ) => self.render.seed_route(unit, value),
            (_, DeckPart::Mix(_)) => self.render.take_channel(parameter, value),
            _ => {}
        }
    }

    fn validate_eq_kill(
        &self,
        band: usize,
        layout: LayoutRevision,
        layout_changes: bool,
    ) -> Result<(), DeckRefusal> {
        self.validate_eq_revision(band, layout, layout_changes)?;
        if band >= self.render.eq_bands() {
            return Err(DeckRefusal::ParameterUnavailable {
                parameter: DeckParameter::EqBand { band, layout },
            });
        }
        Ok(())
    }

    fn validate_eq_revision(
        &self,
        band: usize,
        layout: LayoutRevision,
        layout_changes: bool,
    ) -> Result<(), DeckRefusal> {
        if layout_changes
            || layout != LayoutRevision::new(self.programs.scope, self.programs.layout)
        {
            return Err(DeckRefusal::ParameterOutdated {
                parameter: DeckParameter::EqBand { band, layout },
            });
        }
        Ok(())
    }

    pub(in crate::rt) fn validate_program_at(
        commands: &[DeckPart],
        at: SessionFrame,
    ) -> Result<(), DeckRefusal> {
        for part in commands {
            let DeckPart::Program { program, .. } = part else {
                continue;
            };
            if program.start() != at {
                return Err(DeckRefusal::ProgramClock {
                    parameter: program.parameter(),
                });
            }
        }
        Ok(())
    }

    /// Check that a band or unit program names the layout the deck holds.
    fn validate_program_scope(
        &self,
        program: &DeckProgram,
        layout_changes: bool,
    ) -> Result<(), DeckRefusal> {
        let parameter = program.parameter();
        let unavailable = DeckRefusal::ParameterUnavailable { parameter };
        match parameter {
            DeckParameter::EqBand { band, layout } => {
                self.validate_eq_revision(band, layout, layout_changes)?;
                if !self.render.accepts_eq_program(band) {
                    return Err(unavailable);
                }
            }
            DeckParameter::Fx { unit, target } => {
                if unit >= self.render.fx_units() {
                    return Err(unavailable);
                }
                if let FxTarget::Param(index) = target {
                    let range = program.curve().value_range();
                    let takes = self
                        .render
                        .fx_param(unit, index)
                        .filter(|descriptor| descriptor.mapping().is_some())
                        .is_some_and(|descriptor| {
                            descriptor.range().contains(range.start())
                                && descriptor.range().contains(range.end())
                        });
                    if !takes {
                        return Err(unavailable);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(in crate::rt) fn validate_programs(
        &self,
        commands: &[DeckPart],
    ) -> Result<(), DeckRefusal> {
        let bands = self.programs.eq_values().len();
        let slots = self.programs.slots;
        let mut layout_changes = false;
        for part in commands {
            if let DeckPart::Eq(DeckEqChange::Layout(layout)) = part {
                if layout.band_count() > bands {
                    return Err(DeckRefusal::EqLayoutCapacity);
                }
                layout_changes = true;
            }
        }
        for (index, part) in commands.iter().enumerate() {
            if let DeckPart::Eq(DeckEqChange::Kill { band, layout, .. }) = *part {
                self.validate_eq_kill(band, layout, layout_changes)?;
            }
            let DeckPart::Program {
                epoch,
                authority,
                program,
            } = part
            else {
                continue;
            };
            let parameter = program.parameter();
            if self.epoch != Some(*epoch) {
                return Err(DeckRefusal::AxisRestarted);
            }
            let unavailable = DeckRefusal::ParameterUnavailable { parameter };
            let slot = slots.of(parameter).ok_or(unavailable)?;
            let field = self.programs.fields.get(slot).ok_or(unavailable)?;
            self.validate_program_scope(program, layout_changes)?;
            if *authority != field.authority
                || commands.iter().any(|part| {
                    !matches!(part, DeckPart::Program { .. }) && cancels(slots, part, slot)
                })
                || commands
                    .get(..index)
                    .is_some_and(|prefix| prefix.iter().any(|part| cancels(slots, part, slot)))
            {
                return Err(DeckRefusal::ParameterOutdated { parameter });
            }
        }
        Ok(())
    }
}
