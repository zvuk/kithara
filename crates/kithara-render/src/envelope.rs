use kithara_signal::SessionFrame;
use kithara_sync::{SessionAnchor, SessionBeat, TempoTrajectory};

use crate::{CrossfadeLength, CrossfadeSettings};

/// The actual outgoing envelope's terminal frame or beat.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum FadeEnd {
    Frame(SessionFrame),
    Beat(SessionBeat),
}

impl FadeEnd {
    /// Whether the fade still sounds at `at` on the accepted tempo map.
    #[must_use]
    pub fn is_after(self, at: SessionFrame, tempo: &TempoTrajectory) -> bool {
        match self {
            Self::Frame(end) => at < end,
            Self::Beat(end) => tempo.anchor_at(at).beat_at(at).is_ok_and(|at| at < end),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MusicalInterval {
    start: SessionBeat,
    end: SessionBeat,
    length: f64,
}

/// One immutable profile and its admitted musical interval, shared by both voices.
#[derive(Clone, Copy, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct CrossfadeEnvelope {
    #[field(get, copy)]
    settings: CrossfadeSettings,
    interval: Option<MusicalInterval>,
}

impl CrossfadeEnvelope {
    pub(crate) const fn physical(settings: CrossfadeSettings) -> Self {
        Self {
            settings,
            interval: None,
        }
    }

    /// The admitted musical `(start, end)` beat interval, or `None` for seconds.
    #[must_use]
    pub fn beats(&self) -> Option<(SessionBeat, SessionBeat)> {
        self.interval.map(|interval| (interval.start, interval.end))
    }

    pub(crate) fn rebase_at(
        self,
        anchor: SessionAnchor,
        at: SessionFrame,
    ) -> Option<(Self, SessionFrame)> {
        let interval = self.interval?;
        let start = anchor.beat_at(at).ok()?;
        let end = SessionBeat::new(f64::from(start) + interval.length).ok()?;
        if end <= start {
            return None;
        }
        let endpoint = beat_endpoint(anchor, end)?;
        Some((
            Self {
                settings: self.settings,
                interval: Some(MusicalInterval {
                    start,
                    end,
                    length: interval.length,
                }),
            },
            endpoint,
        ))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MusicalDeadline {
    envelope: CrossfadeEnvelope,
    anchor: Option<SessionAnchor>,
}

impl MusicalDeadline {
    pub(crate) fn new(envelope: CrossfadeEnvelope) -> Option<Self> {
        envelope.interval.is_some().then_some(Self {
            envelope,
            anchor: None,
        })
    }

    pub(crate) fn project(
        &mut self,
        anchor: SessionAnchor,
        at: SessionFrame,
    ) -> Option<SessionFrame> {
        match self.anchor {
            None => {
                let (rebased, end) = self.envelope.rebase_at(anchor, at)?;
                self.envelope = rebased;
                self.anchor = Some(anchor);
                Some(end)
            }
            Some(previous) if previous == anchor => None,
            Some(_) => {
                let (_, beat) = self.envelope.beats()?;
                let end = beat_endpoint(anchor, beat)?;
                self.anchor = Some(anchor);
                Some(end)
            }
        }
    }
}

impl CrossfadeSettings {
    /// Admits bars on the session meter and exact start frame; seconds need no beat law.
    /// Returns `None` for invalid settings or unavailable musical geometry.
    #[must_use]
    pub fn admit(
        self,
        at: SessionFrame,
        tempo: Option<&TempoTrajectory>,
    ) -> Option<CrossfadeEnvelope> {
        self.validate().ok()?;
        let interval = match self.duration {
            CrossfadeLength::Seconds(_) => None,
            CrossfadeLength::Bars(bars) => {
                let tempo = tempo?;
                let length = f64::from(bars.get()) * f64::from(tempo.beats_per_bar().get());
                let start = tempo.anchor_at(at).beat_at(at).ok()?;
                let end = SessionBeat::new(f64::from(start) + length).ok()?;
                if end <= start {
                    return None;
                }
                let projected = tempo.try_frame_at(end)?;
                beat_endpoint(tempo.anchor_at(projected), end)?;
                Some(MusicalInterval { start, end, length })
            }
        };
        Some(CrossfadeEnvelope {
            interval,
            settings: self,
        })
    }
}

pub(crate) fn beat_endpoint(anchor: SessionAnchor, beat: SessionBeat) -> Option<SessionFrame> {
    let frame = anchor.frame_at(beat).ok()?;
    if anchor.beat_at(frame).ok()? < beat {
        i64::from(frame).checked_add(1).map(SessionFrame::new)
    } else {
        Some(frame)
    }
}
