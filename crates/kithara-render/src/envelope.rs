use kithara_signal::SessionFrame;
use kithara_sync::{SessionAnchor, SessionBeat, TempoTrajectory};

use crate::{CrossfadeLength, CrossfadeSettings};

/// One immutable profile and its admitted musical interval, shared by both voices.
#[derive(Clone, Copy, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get)]
pub struct CrossfadeEnvelope {
    #[field(get, copy)]
    settings: CrossfadeSettings,
    #[field(get, copy)]
    beats: Option<(SessionBeat, SessionBeat)>,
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
        let beats = match self.duration {
            CrossfadeLength::Seconds(_) => None,
            CrossfadeLength::Bars(bars) => {
                let tempo = tempo?;
                let start = tempo.anchor_at(at).beat_at(at).ok()?;
                let end = SessionBeat::new(
                    f64::from(start) + f64::from(bars.get()) * tempo.beats_per_bar(),
                )
                .ok()?;
                if end <= start {
                    return None;
                }
                let projected = tempo.try_frame_at(end)?;
                beat_endpoint(tempo.anchor_at(projected), end)?;
                Some((start, end))
            }
        };
        Some(CrossfadeEnvelope {
            settings: self,
            beats,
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
