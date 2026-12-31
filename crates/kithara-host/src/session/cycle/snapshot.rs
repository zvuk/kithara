use super::{
    consts::{MAX_EVENTS, MIN_PERIOD_BEATS},
    event::{CycleReject, MusicalEvent, NoteId, PreparedEvent, TimedEvent},
};

/// An immutable compiled snapshot of the events of one period.
#[derive(Clone, Debug, PartialEq)]
pub struct CycleSnapshot {
    period: f64,
    events: Vec<PreparedEvent>,
}

impl CycleSnapshot {
    /// Compiles the events of one period of `period` beats.
    ///
    /// # Errors
    ///
    /// Returns the first of these faults: [`CycleReject::Empty`],
    /// [`CycleReject::NonFinite`], [`CycleReject::Period`],
    /// [`CycleReject::PeriodTooShort`], [`CycleReject::Events`],
    /// [`CycleReject::Offset`], [`CycleReject::Unordered`],
    /// [`CycleReject::Payload`], [`CycleReject::Duplicate`], or
    /// [`CycleReject::Unpaired`].
    pub fn compile(period: f64, events: &[TimedEvent]) -> Result<Self, CycleReject> {
        if events.is_empty() {
            return Err(CycleReject::Empty);
        }
        validate_period(period)?;
        if events.len() > MAX_EVENTS {
            return Err(CycleReject::Events);
        }
        validate_offsets(period, events)?;
        validate_payloads(events)?;
        let note_ons = collect_note_ons(events)?;
        Ok(Self {
            period,
            events: events
                .iter()
                .map(|timed| prepare_one(*timed, &note_ons))
                .collect::<Result<Vec<_>, _>>()?,
        })
    }

    /// The period in beats.
    #[must_use]
    pub const fn period(&self) -> f64 {
        self.period
    }

    /// The compiled events, ordered by offset.
    #[must_use]
    pub fn events(&self) -> &[PreparedEvent] {
        &self.events
    }

    /// The number of compiled events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether the snapshot holds no event.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

fn validate_period(period: f64) -> Result<(), CycleReject> {
    if !period.is_finite() {
        return Err(CycleReject::NonFinite);
    }
    if period <= 0.0 {
        return Err(CycleReject::Period);
    }
    if period < MIN_PERIOD_BEATS {
        return Err(CycleReject::PeriodTooShort);
    }
    Ok(())
}

fn validate_offsets(period: f64, events: &[TimedEvent]) -> Result<(), CycleReject> {
    let mut previous = None;
    for timed in events {
        if !timed.offset.is_finite() {
            return Err(CycleReject::NonFinite);
        }
        if timed.offset < 0.0 || timed.offset >= period {
            return Err(CycleReject::Offset);
        }
        if previous.is_some_and(|offset| timed.offset < offset) {
            return Err(CycleReject::Unordered);
        }
        previous = Some(timed.offset);
    }
    Ok(())
}

fn validate_payloads(events: &[TimedEvent]) -> Result<(), CycleReject> {
    for timed in events {
        validate_payload(timed.event)?;
    }
    Ok(())
}

fn validate_payload(event: MusicalEvent) -> Result<(), CycleReject> {
    match event {
        MusicalEvent::NoteOn { note, velocity, .. } => {
            if note > 127 || velocity > 127 {
                return Err(CycleReject::Payload);
            }
        }
        MusicalEvent::NoteOff { .. } => {}
        MusicalEvent::ControlChange { controller, value } => {
            if controller > 127 || value > 127 {
                return Err(CycleReject::Payload);
            }
        }
    }
    Ok(())
}

fn collect_note_ons(events: &[TimedEvent]) -> Result<Vec<(NoteId, f64)>, CycleReject> {
    let mut note_ons = Vec::with_capacity(events.len());
    for timed in events {
        let MusicalEvent::NoteOn { id, .. } = timed.event else {
            continue;
        };
        if note_ons.iter().any(|&(seen, _)| seen == id) {
            return Err(CycleReject::Duplicate(id));
        }
        note_ons.push((id, timed.offset));
    }
    Ok(note_ons)
}

fn prepare_one(
    timed: TimedEvent,
    note_ons: &[(NoteId, f64)],
) -> Result<PreparedEvent, CycleReject> {
    let wraps = match timed.event {
        MusicalEvent::NoteOff { id } => {
            let on_offset = note_on_offset(note_ons, id).ok_or(CycleReject::Unpaired(id))?;
            timed.offset < on_offset
        }
        MusicalEvent::NoteOn { .. } | MusicalEvent::ControlChange { .. } => false,
    };
    Ok(PreparedEvent {
        offset: timed.offset,
        event: timed.event,
        wraps,
    })
}

fn note_on_offset(note_ons: &[(NoteId, f64)], id: NoteId) -> Option<f64> {
    note_ons
        .iter()
        .find_map(|&(seen, offset)| (seen == id).then_some(offset))
}
