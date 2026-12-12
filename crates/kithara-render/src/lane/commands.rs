use std::task::{Context, Poll};

use kithara_audio::{AudioSource, TrackFailureKind};
use kithara_bufpool::HasPool;
use kithara_command::{Due, Inbox, Seq};
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunk, AudioSpec, FrameCount, SegmentId};
use kithara_sync::SpeedCurve;
use kithara_warp::WarpRenderer;

use super::{
    Jump, Lane, LaneApplied, LaneChange, LaneCommand, LaneFrame, LaneState, Preload, Preparation,
    landing_position,
};

impl Lane {
    /// Shows the renderer the speed law of the next timed batch of this segment
    /// ahead of its frame, so that a live keylock engine can render through the
    /// step the law opens with, and returns whether the renderer's law changed.
    /// The batch stays in the inbox and applies whole on its frame; the
    /// renderer decides whether the lead lets it take the step.
    pub(crate) fn anticipate_speed<S: HasPool<f32>>(
        &self,
        warp: &mut WarpRenderer<S>,
    ) -> Result<bool, TrackFailureKind> {
        let cursor = self.state.cursor;
        let Some(timed) = self.inbox.next_timed() else {
            return Ok(false);
        };
        if !timed.published() {
            return Ok(false);
        }
        let at = timed.at();
        let lead = at.frame.saturating_sub(cursor.frame);
        let speed = timed
            .commands()
            .iter()
            .rev()
            .find_map(|command| match command {
                LaneCommand::SetSpeed(curve) => Some(curve),
                _ => None,
            });
        match speed {
            Some(curve) if at.segment == cursor.segment && lead > 0 => warp
                .anticipate_speed(curve, lead)
                .map_err(|_| TrackFailureKind::Render),
            _ => Ok(false),
        }
    }

    fn deferred_ready(&self) -> bool {
        self.state.ended
            && self
                .inbox
                .frames_until_due(self.state.cursor)
                .is_none_or(|frames| frames > 0)
    }

    fn drain_commands(&mut self) -> Result<(), TrackFailureKind> {
        loop {
            let next = match self.inbox.next_deferred() {
                Some(deferred) => deferred.park(),
                None => break,
            };
            let previous = self
                .state
                .deferred
                .replace(next.ok_or(TrackFailureKind::Render)?);
            if let Some(previous) = previous {
                drop(
                    self.inbox
                        .resume(previous, self.state.cursor, self.state.cursor),
                );
            }
        }
        Ok(())
    }

    /// Executes the batches due at the cursor. A control keeps the renderer on
    /// `spec`, the format the stage renders; only a new source entry takes the
    /// decoder's format.
    ///
    /// `rendering` says whether the lane produces after this service. A
    /// proposal that came due before its decision was published is expired
    /// only then: a lane that cannot produce has not crossed the frame, and
    /// keeps no refill waiting.
    pub(crate) fn execute_due<T, S>(
        &mut self,
        source: &mut T,
        warp: &mut WarpRenderer<S>,
        spec: AudioSpec,
        accepting: bool,
        rendering: bool,
    ) -> Result<LaneChange, TrackFailureKind>
    where
        T: AudioSource<Chunk = AudioChunk>,
        S: HasPool<f32>,
    {
        let prepared = self.prepare_proposal(warp, accepting);
        self.drain_commands()?;
        let mut changed = if prepared {
            LaneChange::Controls
        } else {
            LaneChange::None
        };
        let declick_frames = self.declick_frames(spec.sample_rate).get();
        loop {
            let deferred = self.deferred_ready();
            if self.stops_on_unpublished(rendering) {
                break;
            }
            let Some(due) = next_due(&mut self.inbox, &mut self.state, deferred)? else {
                break;
            };
            if changed == LaneChange::None {
                changed = LaneChange::Controls;
            }
            let at = due.at();
            let effects =
                match self
                    .state
                    .execute_commands(&due, source, warp, deferred, declick_frames)
                {
                    Ok(effects) => effects,
                    Err(failure) => {
                        due.refuse(failure);
                        return Err(failure);
                    }
                };
            let CommandEffects {
                segment,
                requested_entry,
                restored_same,
                cancelled_deferred,
                refusal,
            } = effects;
            if segment.is_some() {
                changed = LaneChange::Source;
            }
            if let Some(failure) = refusal {
                due.refuse(failure);
                return Err(failure);
            }
            let deferred = source.prepare_deferred();
            let next_spec = if segment.is_some() {
                deferred.unwrap_or(spec)
            } else {
                spec
            };
            let Ok(latency) = warp.prepare_engine_latency(next_spec) else {
                due.refuse(TrackFailureKind::Render);
                return Err(TrackFailureKind::Render);
            };
            if segment.is_some() {
                let seq = due.defer();
                self.finish_pending(None);
                self.state.preload = Preload::Filling(0);
                self.state.pending = Some(Preparation {
                    seq,
                    at,
                    entry: self.state.cursor,
                    source: None,
                    requested_entry,
                    render_revision: warp.render_revision(),
                    source_position: None,
                    latency,
                });
            } else {
                due.apply(self.state.controls_applied(
                    warp,
                    restored_same,
                    warp.render_revision(),
                    latency,
                ));
            }
            if let Some(seq) = cancelled_deferred {
                drop(self.inbox.resume(seq, self.state.cursor, self.state.cursor));
            }
        }
        if self.land_jump(source, warp, spec)? {
            changed = LaneChange::Source;
        }
        Ok(changed)
    }

    pub(crate) fn poll_commands(&mut self, context: &mut Context<'_>) -> Poll<()> {
        self.inbox.poll_drain(context)
    }

    fn prepare_proposal<S: HasPool<f32>>(
        &mut self,
        warp: &WarpRenderer<S>,
        accepting: bool,
    ) -> bool {
        let cursor = self.state.cursor;
        let source_ready = accepting && self.is_preloaded() && self.state.input_basis.is_some();
        let changed = self.inbox.prepare_timed(cursor, |timed| {
            if !source_ready
                || warp.transition_pending()
                || timed.at().segment != cursor.segment
                || self.state.jump.is_some()
                || self.state.ended
            {
                return Err(TrackFailureKind::Render);
            }
            let [LaneCommand::SetSpeed(curve)] = timed.commands() else {
                return Err(TrackFailureKind::Render);
            };
            warp.validate_speed_at(curve, timed.at().frame.saturating_sub(cursor.frame))
                .map_err(|_| TrackFailureKind::Render)
        });
        if changed && !self.inbox.has_proposals() {
            let next = self
                .inbox
                .next_timed()
                .map(|timed| (timed.at(), timed.published(), timed.commands()));
            let due = self.inbox.frames_until_due(cursor);
            tracing::debug!(
                ?cursor,
                ?next,
                ?due,
                "lane rejected or cleared a proposal at preparation"
            );
        }
        changed
    }

    /// Whether the lane stands on a due proposal that came in before its
    /// decision was published, and the lane does not render past it.
    fn stops_on_unpublished(&self, rendering: bool) -> bool {
        !rendering
            && self
                .inbox
                .next_timed()
                .is_some_and(|timed| !timed.published() && timed.at() == self.state.cursor)
    }
}

#[derive(Default)]
struct CommandEffects {
    segment: Option<SegmentId>,
    requested_entry: Option<Duration>,
    restored_same: bool,
    cancelled_deferred: Option<Seq>,
    refusal: Option<TrackFailureKind>,
}

impl LaneState {
    fn controls_applied<S: HasPool<f32>>(
        &mut self,
        warp: &WarpRenderer<S>,
        restored_same: bool,
        revision: u64,
        latency: FrameCount,
    ) -> LaneApplied {
        if matches!(self.preload, Preload::Filling(0))
            && let Some(pending) = &mut self.pending
            && pending.entry == self.cursor
        {
            pending.source_position = pending
                .source
                .and_then(|source| warp.published_source_entry(source));
            pending.render_revision = revision;
            pending.latency = latency;
        }
        LaneApplied {
            source_basis: None,
            engine_latency: latency,
            ready: (restored_same && matches!(self.preload, Preload::Ready))
                .then_some(self.cursor.segment),
        }
    }

    fn enter_segment<T, S>(
        &mut self,
        (id, from, speed): (SegmentId, Duration, &SpeedCurve),
        source: &mut T,
        warp: &mut WarpRenderer<S>,
        revision: u64,
        deferred: bool,
        effects: &mut CommandEffects,
    ) -> Result<(), TrackFailureKind>
    where
        T: AudioSource<Chunk = AudioChunk>,
        S: HasPool<f32>,
    {
        if id == self.cursor.segment && self.deferred.is_some() {
            effects.restored_same = true;
            effects.cancelled_deferred = self.deferred.take();
            return Ok(());
        }
        let restored = self.parked.filter(|(cursor, _)| cursor.segment == id);
        let from = match restored {
            Some((_, Some(position))) => position,
            Some((_, None)) => {
                effects.refusal = Some(TrackFailureKind::Render);
                return Ok(());
            }
            None => from,
        };
        if deferred {
            self.parked = Some((self.cursor, self.position));
        } else {
            self.parked = None;
        }
        effects.cancelled_deferred = self.deferred.take();
        self.cursor = restored.map_or(
            LaneFrame {
                segment: id,
                frame: 0,
            },
            |(cursor, _)| cursor,
        );
        effects.requested_entry = Some(from);
        self.position = landing_position(source.seek_for_render(from))?;
        self.input_basis = None;
        warp.reset();
        warp.set_speed(speed.clone(), revision)
            .map_err(|_| TrackFailureKind::Render)?;
        self.jump = None;
        self.ended = false;
        effects.segment = Some(id);
        Ok(())
    }

    fn execute_commands<T, S>(
        &mut self,
        due: &Due<'_, super::LaneProtocol>,
        source: &mut T,
        warp: &mut WarpRenderer<S>,
        deferred: bool,
        declick_frames: usize,
    ) -> Result<CommandEffects, TrackFailureKind>
    where
        T: AudioSource<Chunk = AudioChunk>,
        S: HasPool<f32>,
    {
        let revision = due.seq().get();
        let at = due.at();
        let mut effects = CommandEffects::default();
        for command in due.commands() {
            tracing::debug!(
                seq = revision,
                actual_apply_segment = at.segment.get(),
                actual_apply_frame = at.frame,
                current_segment = self.cursor.segment.get(),
                prepared_frontier = self.cursor.frame,
                command = ?command,
                "lane command executing"
            );
            match command {
                LaneCommand::SetSpeed(curve) => warp
                    .set_speed(curve.clone(), revision)
                    .map_err(|_| TrackFailureKind::Render)?,
                LaneCommand::Warp(change) => warp.apply(*change),
                LaneCommand::Jump { to } => {
                    let gain = self.jump.map_or(1.0, |jump| jump.gain(self.cursor.frame));
                    self.jump = Some(Jump::Down {
                        to: *to,
                        start: self.cursor.frame,
                        frames: declick_frames,
                        gain,
                    });
                }
                LaneCommand::Segment { id, from, speed } => {
                    self.enter_segment(
                        (*id, *from, speed),
                        source,
                        warp,
                        revision,
                        deferred,
                        &mut effects,
                    )?;
                    if effects.refusal.is_some() {
                        break;
                    }
                }
                LaneCommand::SetHostRate { id, rate } => {
                    effects.cancelled_deferred = self.deferred.take();
                    self.parked = None;
                    source.set_host_sample_rate(*rate);
                    self.input_basis = None;
                    warp.reset();
                    self.cursor = LaneFrame {
                        segment: *id,
                        frame: 0,
                    };
                    self.jump = None;
                    self.ended = false;
                    effects.segment = Some(*id);
                }
            }
        }
        Ok(effects)
    }
}

fn next_due<'a>(
    inbox: &'a mut Inbox<super::LaneProtocol>,
    state: &mut LaneState,
    deferred: bool,
) -> Result<Option<Due<'a, super::LaneProtocol>>, TrackFailureKind> {
    if deferred && state.deferred.is_some() {
        let seq = state.deferred.take().ok_or(TrackFailureKind::Render)?;
        Ok(inbox.resume(seq, state.cursor, state.cursor))
    } else {
        Ok(inbox.next_due(state.cursor, 1))
    }
}
