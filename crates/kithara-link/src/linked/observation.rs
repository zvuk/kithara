use kithara_command::Seq;
use kithara_play::{Outbox, Settled, SyncObservation, Track, TrackSnapshot, TrackStatus};
use kithara_signal::{FrameCount, SegmentId};

use super::{
    Linked, LinkedPlayer, SyncMode, SyncStatus,
    state::{CorrectionState, Entry, EntryAdmission, Program, RunningCorrection},
};

impl<P: Track> Linked<P> {
    pub(super) fn reset_progress(&mut self) {
        self.entries.clear();
        self.correction = None;
        self.speeds.clear();
        self.tempo = None;
    }

    pub(super) fn pending_start(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry.admission, EntryAdmission::Play(..)))
    }

    pub(super) fn record_entry(&mut self, admission: EntryAdmission, out: &Outbox<'_>) {
        let segment = self.inner.snapshot().as_ref().segment;
        match admission {
            EntryAdmission::StagedPlay(_) | EntryAdmission::StagedFade(_) => {
                if !out.is_grouped() {
                    return;
                }
                if let Some(index) = self.staged_entry() {
                    if matches!(admission, EntryAdmission::StagedFade(_))
                        && matches!(self.entries[index].admission, EntryAdmission::StagedPlay(_))
                    {
                        return;
                    }
                    self.entries.remove(index);
                }
            }
            EntryAdmission::Play(..) => self.supersede_start(segment),
            _ => {}
        }
        self.entries.push(Entry {
            program: Program::sent(out),
            segment,
            admission,
        });
    }

    fn staged_entry(&self) -> Option<usize> {
        self.entries.iter().position(|entry| {
            matches!(
                entry.admission,
                EntryAdmission::StagedPlay(_) | EntryAdmission::StagedFade(_)
            )
        })
    }

    fn supersede_start(&mut self, segment: SegmentId) {
        if matches!(
            self.inner.snapshot().as_ref().status,
            TrackStatus::Playing { .. } | TrackStatus::Faded { .. }
        ) {
            return;
        }
        let current = self
            .entries
            .iter_mut()
            .rev()
            .filter(|entry| entry.segment == segment);
        for entry in current {
            let seq = match entry.admission {
                EntryAdmission::Play(seq, _)
                | EntryAdmission::Sent(seq, _)
                | EntryAdmission::Chain(seq) => seq,
                _ => continue,
            };
            entry.admission = EntryAdmission::Replaced(seq);
            break;
        }
    }

    pub(super) fn bind_entry(&mut self, seq: Option<Seq>) {
        let Some(index) = self.staged_entry() else {
            return;
        };
        let mut entry = self.entries.remove(index);
        let Some(seq) = seq else {
            return;
        };
        let frame = match entry.admission {
            EntryAdmission::StagedPlay(at) => {
                self.supersede_start(entry.segment);
                Some(at)
            }
            EntryAdmission::StagedFade(at) => at,
            _ => return,
        };
        entry.admission = EntryAdmission::Sent(seq, frame);
        self.entries.push(entry);
    }

    pub(super) fn settle_entry(&mut self, settled: &Settled) {
        let seq = match settled {
            Settled::Applied { seq, .. } | Settled::Rejected { seq, .. } => *seq,
            Settled::Pending => return,
        };
        let index = self.entries.iter().position(|entry| {
            matches!(
                entry.admission,
                EntryAdmission::Sent(sent, _)
                    | EntryAdmission::Chain(sent)
                    | EntryAdmission::Play(sent, _)
                    | EntryAdmission::Replaced(sent) if sent == seq
            )
        });
        let Some(index) = index else {
            return;
        };
        let mut entry = self.entries.remove(index);
        let Settled::Applied { at, .. } = *settled else {
            return;
        };
        let TrackStatus::Playing { since } = self.inner.snapshot().as_ref().status else {
            return;
        };
        if at != since && !matches!(entry.admission, EntryAdmission::Chain(_)) {
            return;
        }
        self.entries.retain(
            |prior| !matches!(prior.admission, EntryAdmission::Applied(frame) if frame == at),
        );
        entry.admission = EntryAdmission::Applied(at);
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
            && mark.session >= since
        {
            self.entries.retain(
                |entry| !matches!(entry.admission, EntryAdmission::Applied(at) if at < since),
            );
        }
        let reached = self.speeds.iter().filter_map(|(seq, speed)| {
            let CorrectionState::Applied(op) = speed.state() else {
                return None;
            };
            (mark.session >= op.at).then_some((*seq, *op))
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
        let mut observation = SyncObservation {
            requested: self.sync_requested(),
            status: SyncStatus::Preparing,
            accepted: None,
        };
        observation.status = match self.mode {
            SyncMode::Off => SyncStatus::Off,
            SyncMode::Unsyncable | SyncMode::NoGrid => SyncStatus::Unsyncable,
            SyncMode::On => {
                if let Some(waiting) = self.waiting
                    && self.grid.as_ref().is_none_or(|grid| {
                        !super::core::resolves(waiting, grid, waiting.required())
                    })
                {
                    SyncStatus::WaitingForGrid {
                        required: waiting.required(),
                    }
                } else if self.grid.is_none() {
                    SyncStatus::WaitingForGrid {
                        required: track.position,
                    }
                } else if let Some((op, elapsed)) = self.reached(track) {
                    observation.accepted = op.program.revision;
                    let frames = op.frames.get().saturating_sub(elapsed);
                    if frames == 0 {
                        SyncStatus::On
                    } else {
                        SyncStatus::Correcting {
                            remaining: FrameCount::new(frames),
                        }
                    }
                } else {
                    self.scheduled(track)
                }
            }
        };
        observation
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
            let EntryAdmission::Applied(at) = entry.admission else {
                return None;
            };
            Some(RunningCorrection {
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
                    && (op.at >= since || mark.session < since)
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
                EntryAdmission::Play(_, at) => Some(at),
                EntryAdmission::Sent(_, at) => at,
                EntryAdmission::Applied(at)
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
