use kithara_command::Seq;
use kithara_play::{Outbox, Settled, SyncObservation, Track, TrackSnapshot, TrackStatus};
use kithara_signal::{FrameCount, SegmentId};

use super::{
    Linked, LinkedPlayer, SyncMode, SyncStatus, Waiting,
    state::{
        CorrectionState, Entry,
        EntryAdmission::{self, Applied, Chain, Play, Replaced, Sent, StagedFade, StagedPlay},
        Program, RunningCorrection, SpeedOperation,
    },
};

impl<P: Track> Linked<P> {
    pub(super) fn reset_progress(&mut self) {
        self.entries.clear();
        self.staged = None;
        self.correction = None;
        self.speeds.clear();
        self.tempo = None;
    }

    pub(super) fn pending_start(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry.admission, Play(..)))
    }

    pub(super) fn record_entry(&mut self, admission: EntryAdmission, out: &Outbox<'_>) {
        let entry = Entry {
            program: Program::sent(out),
            segment: self.inner.snapshot().as_ref().segment,
            admission,
        };
        match admission {
            StagedPlay(_) | StagedFade(_) => {
                let staged = self.staged.map(|entry| entry.admission);
                if out.is_grouped()
                    && !matches!((staged, admission), (Some(StagedPlay(_)), StagedFade(_)))
                {
                    self.staged = Some(entry);
                }
            }
            Play(..) => {
                self.supersede_start(entry.segment);
                self.entries.push(entry);
            }
            _ => self.entries.push(entry),
        }
    }

    fn supersede_start(&mut self, segment: SegmentId) {
        if matches!(
            self.inner.snapshot().as_ref().status,
            TrackStatus::Playing { .. } | TrackStatus::Faded { .. }
        ) {
            return;
        }
        let entries = self.entries.iter_mut().rev();
        let current = entries.filter(|entry| entry.segment == segment);
        for entry in current {
            let (Play(seq, _) | Sent(seq, _) | Chain(seq)) = entry.admission else {
                continue;
            };
            entry.admission = Replaced(seq);
            break;
        }
    }

    pub(super) fn bind_entry(&mut self, seq: Option<Seq>) {
        let (Some(mut entry), Some(seq)) = (self.staged.take(), seq) else {
            return;
        };
        let frame = match entry.admission {
            StagedPlay(at) => {
                self.supersede_start(entry.segment);
                Some(at)
            }
            StagedFade(at) => at,
            _ => return,
        };
        entry.admission = Sent(seq, frame);
        self.entries.push(entry);
    }

    pub(super) fn settle_entry(&mut self, settled: &Settled, adopted: Option<SegmentId>) {
        let seq = match settled {
            Settled::Applied { seq, .. } | Settled::Rejected { seq, .. } => *seq,
            Settled::Pending => return,
        };
        let Some(index) = self.entries.iter().position(|entry| match entry.admission {
            Sent(id, _) | Chain(id) | Play(id, _) | Replaced(id) => id == seq,
            _ => false,
        }) else {
            return;
        };
        let mut entry = self.entries.remove(index);
        let Settled::Applied { at, .. } = *settled else {
            return;
        };
        let TrackStatus::Playing { since } = self.inner.snapshot().as_ref().status else {
            return;
        };
        if matches!(entry.admission, Chain(_)) {
            if let Some(segment) = adopted {
                entry.segment = segment;
            }
        } else if at != since {
            return;
        }
        self.entries
            .retain(|prior| !matches!(prior.admission, Applied(frame) if frame == at));
        entry.admission = Applied(at);
        self.entries.push(entry);
    }

    pub(super) fn update_correction(&mut self, out: &Outbox<'_>) {
        let snapshot = self.inner.snapshot();
        let track = snapshot.as_ref();
        let epoch = out.pass().and_then(|pass| pass.deck.epoch);
        let current =
            |op: RunningCorrection| op.segment == track.segment && op.program.epoch == epoch;
        self.entries
            .retain(|entry| entry.segment == track.segment && entry.program.epoch == epoch);
        self.correction = self.correction.filter(|(_, op)| current(*op));
        self.speeds
            .retain(|(_, speed)| current(speed.state().operation()));
        let Some(mark) = track.mark.filter(|mark| {
            mark.lane.segment == track.segment && epoch.is_some() && track.consumed_epoch == epoch
        }) else {
            return;
        };
        if let TrackStatus::Playing { since } = track.status
            && mark.session > since
        {
            self.entries
                .retain(|entry| !matches!(entry.admission, Applied(at) if at < since));
        }
        let reached = self.speeds.iter().filter_map(|(seq, speed)| {
            let CorrectionState::Applied(op, start) = speed.state() else {
                return None;
            };
            let landed = match speed {
                SpeedOperation::Correction { .. } => true,
                SpeedOperation::Alignment { declick, .. }
                | SpeedOperation::Relocation { declick, .. } => {
                    mark.lane.frame.checked_sub(*start)? > u64::try_from(declick.get()).ok()?
                }
            };
            (landed && mark.session >= op.at).then_some((*seq, *op))
        });
        self.correction = reached
            .chain(self.correction)
            .max_by_key(|(seq, op)| (op.at, *seq));
        if let Some((id, prior)) = self.correction {
            self.speeds
                .retain(|(seq, speed)| (speed.state().operation().at, *seq) > (prior.at, id));
        }
    }

    pub(super) fn observation(&self, track: &TrackSnapshot) -> SyncObservation {
        let mut accepted = None;
        let status = match self.mode {
            SyncMode::Off => SyncStatus::Off,
            SyncMode::Unsyncable | SyncMode::NoGrid => SyncStatus::Unsyncable,
            SyncMode::On => {
                let required = self.waiting.map_or(track.position, Waiting::required);
                if self.grid.as_ref().is_none_or(|grid| {
                    self.waiting
                        .is_some_and(|wait| !super::core::resolves(wait, grid, required))
                }) {
                    SyncStatus::WaitingForGrid { required }
                } else if let Some((op, elapsed)) = self.reached(track) {
                    accepted = op.program.revision;
                    match op.frames.get().saturating_sub(elapsed) {
                        0 => SyncStatus::On,
                        frames => SyncStatus::Correcting {
                            remaining: FrameCount::new(frames),
                        },
                    }
                } else {
                    self.scheduled(track)
                }
            }
        };
        SyncObservation {
            status,
            accepted,
            requested: self.sync_requested(),
        }
    }

    fn reached(&self, track: &TrackSnapshot) -> Option<(RunningCorrection, usize)> {
        let TrackStatus::Playing { since } = track.status else {
            return None;
        };
        let epoch = track.consumed_epoch?;
        let mark = track
            .mark
            .filter(|mark| mark.lane.segment == track.segment)?;
        let entries = self.entries.iter().filter_map(|entry| {
            let Applied(at) = entry.admission else {
                return None;
            };
            (mark.session > at).then_some(RunningCorrection {
                program: entry.program,
                at,
                frames: FrameCount::new(0),
                segment: entry.segment,
            })
        });
        let op = entries
            .chain(self.correction.map(|(_, op)| op))
            .filter(|op| {
                op.program.epoch == Some(epoch)
                    && op.segment == track.segment
                    && (op.at >= since || mark.session <= since)
                    && op.at <= mark.session
            })
            .max_by_key(|op| op.at)?;
        let elapsed = usize::try_from(mark.session.frames_since(op.at)?).ok()?;
        Some((op, elapsed))
    }

    fn scheduled(&self, track: &TrackSnapshot) -> SyncStatus {
        let entries = self.entries.iter().filter_map(|entry| {
            if entry.segment != track.segment {
                return None;
            }
            match entry.admission {
                Play(_, at) => Some(at),
                Sent(_, at) => at,
                Applied(at)
                    if matches!(track.status, TrackStatus::Playing { since } if since <= at)
                        && track.mark.is_none_or(|mark| mark.session <= at) =>
                {
                    Some(at)
                }
                _ => None,
            }
        });
        self.speeds
            .iter()
            .map(|(_, speed)| speed.state().operation())
            .filter(|op| op.segment == track.segment)
            .map(|op| op.at)
            .chain(entries)
            .min()
            .map_or(SyncStatus::Preparing, |at| SyncStatus::Scheduled { at })
    }
}
