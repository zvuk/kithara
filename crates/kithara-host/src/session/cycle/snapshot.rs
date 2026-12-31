use super::event::{CycleReject, MusicalEvent, NoteId, Pairing, PreparedEvent, TimedEvent};
use crate::consts::MIDI_MAX;

/// An immutable compiled snapshot of the events of one period.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct CycleSnapshot {
    period: f64,
    events: Vec<PreparedEvent>,
}

impl CycleSnapshot {
    /// Compiles the events of one period of `period` beats. Each note-off
    /// names the note-on it ends, also when it wraps into the next iteration.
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
        if events.len() > crate::consts::CYCLE_MAX_EVENTS {
            return Err(CycleReject::Events);
        }
        validate_offsets(period, events)?;
        validate_payloads(events)?;
        let note_ons = collect_note_ons(events)?;
        let mut note_offs: Vec<NoteId> = Vec::with_capacity(events.len());
        let compiled: Result<Vec<PreparedEvent>, CycleReject> = events
            .iter()
            .enumerate()
            .map(|(index, timed)| prepare(index, *timed, &note_ons, &mut note_offs))
            .collect();
        Ok(Self {
            period,
            events: compiled?,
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
    if period < crate::consts::CYCLE_MIN_PERIOD_BEATS {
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
        let valid = match timed.event {
            MusicalEvent::NoteOn { note, velocity, .. } => note <= MIDI_MAX && velocity <= MIDI_MAX,
            MusicalEvent::NoteOff { .. } => true,
            MusicalEvent::ControlChange { controller, value } => {
                controller <= MIDI_MAX && value <= MIDI_MAX
            }
        };
        if !valid {
            return Err(CycleReject::Payload);
        }
    }
    Ok(())
}

fn collect_note_ons(events: &[TimedEvent]) -> Result<Vec<(NoteId, f64, u16)>, CycleReject> {
    let mut note_ons: Vec<(NoteId, f64, u16)> = Vec::with_capacity(events.len());
    for (index, timed) in events.iter().enumerate() {
        let MusicalEvent::NoteOn { id, .. } = timed.event else {
            continue;
        };
        let ordinal = u16::try_from(index).map_err(|_| CycleReject::Events)?;
        if note_ons.iter().any(|&(seen, _, _)| seen == id) {
            return Err(CycleReject::Duplicate(id));
        }
        note_ons.push((id, timed.offset, ordinal));
    }
    Ok(note_ons)
}

fn prepare(
    index: usize,
    timed: TimedEvent,
    note_ons: &[(NoteId, f64, u16)],
    note_offs: &mut Vec<NoteId>,
) -> Result<PreparedEvent, CycleReject> {
    let pairing = match timed.event {
        MusicalEvent::NoteOff { id } => {
            if note_offs.contains(&id) {
                return Err(CycleReject::Duplicate(id));
            }
            note_offs.push(id);
            let Some(&(_, attack, ordinal)) = note_ons.iter().find(|&&(seen, _, _)| seen == id)
            else {
                return Err(CycleReject::Unpaired(id));
            };
            Pairing {
                ordinal,
                back: u8::from(timed.offset < attack),
            }
        }
        MusicalEvent::NoteOn { .. } | MusicalEvent::ControlChange { .. } => Pairing {
            ordinal: u16::try_from(index).map_err(|_| CycleReject::Events)?,
            back: 0,
        },
    };
    Ok(PreparedEvent::new(timed.offset, timed.event, pairing))
}
