use std::{marker::PhantomData, mem::take, num::NonZeroU32, ops::Range};

use firewheel::{
    StreamInfo,
    mask::SilenceMask,
    node::{AudioNodeProcessor, ProcBuffers, ProcExtra, ProcInfo, ProcStreamCtx, ProcessStatus},
};
use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_command::{LevelInbox, ScopeId, Target};
use kithara_dsp::param::SmootherConfig;
use kithara_effects::eq::{EqError, GainShapeError};
use kithara_signal::{FrameCount, SegmentId, SessionEpoch, SessionFrame};
use kithara_sync::SessionAnchor;
use kithara_test_utils::kithara;
use kithara_warp::RenderContext;
use ringbuf::HeapProd;
use triple_buffer::Input;

use super::{
    super::{
        command::{Armed, DeckPrograms, RenderClock, answer_stop, output_curve},
        context::read_render_context,
        tail::SlotTail,
        track::{PlayerResource, PlayerTrack, RtSink, TrackBuffers},
    },
    output_meter::OutputMeter,
    shape::StreamShape,
};
use crate::{
    bridge::{
        DeckEvent, DeckProtocol, DeckSnapshot, RtMetrics, SessionInbox, Slot, SlotSnapshot,
        SlotState,
    },
    rt::{FxSlotStore, MixerInputs, RenderPass, TrackSlots, put_fx_slots, take_fx_slots},
};

#[derive(Clone, Copy)]
pub(in crate::rt) struct BlockTurn<'a> {
    pub(in crate::rt) context: Option<&'a RenderContext<'a>>,
    pub(in crate::rt) fx_slots: Option<&'a FxSlotStore>,
    pub(in crate::rt) start: SessionFrame,
    pub(in crate::rt) frames: usize,
}

/// The realtime executor of one generation of a session's deck scope.
pub struct DeckMixer<E: SessionInbox> {
    pub(crate) scope: ScopeId,
    pub(crate) deck: Deck,
    scratch: [SampleBuffer; crate::consts::MIN_STEREO],
    tempos: Vec<SessionAnchor>,
    pub(crate) capacity: usize,
    snapshot: Input<DeckSnapshot>,
    blocks: u64,
    recycle_per_block: usize,
    pub(crate) retired: bool,
    session: PhantomData<fn() -> E>,
}

pub(crate) struct Deck {
    pub(crate) tracks: TrackSlots,
    pub(in crate::rt) armed: Vec<Option<Armed>>,
    pub(in crate::rt) tails: Vec<SlotTail>,
    pub(in crate::rt) held: Vec<Option<SegmentId>>,
    pub(crate) recycle: Vec<usize>,
    pub(in crate::rt) declick_frames: usize,
    pub(in crate::rt) evict_frames: usize,
    pub(in crate::rt) render: RenderPass,
    pub(in crate::rt) programs: DeckPrograms,
    events: HeapProd<DeckEvent>,
    pub(in crate::rt) metrics: RtMetrics,
    pub(in crate::rt) sample_rate: NonZeroU32,
    pub(in crate::rt) declick: SmootherConfig,
    pub(in crate::rt) epoch: Option<SessionEpoch>,
    pub(in crate::rt) fx_store_revision: u64,
    pub(in crate::rt) output_meter: OutputMeter,
}

pub(crate) struct PreparedDeck {
    pub(crate) shape: StreamShape,
    scratch: [SampleBuffer; crate::consts::MIN_STEREO],
    tempos: Vec<SessionAnchor>,
    tracks: TrackSlots,
    armed: Vec<Option<Armed>>,
    tails: Vec<SlotTail>,
    held: Vec<Option<SegmentId>>,
    recycle: Vec<usize>,
    render: RenderPass,
    programs: DeckPrograms,
}

impl<E: SessionInbox> DeckMixer<E> {
    /// Allocates every slot tail and the fixed render scratch before stream processing.
    /// The scope snapshot is published by the first actual render.
    ///
    /// # Errors
    /// Returns an EQ error for an invalid crossover design or an allocation failure.
    pub fn new<S>(
        inputs: MixerInputs,
        shape: StreamShape,
        pools: &PoolRegion<S>,
    ) -> Result<Self, EqError>
    where
        S: HasPool<f32>,
    {
        let prepared = Self::prepare(&inputs, shape, pools)?;
        Ok(Self::assemble(inputs, prepared))
    }

    pub(crate) fn assemble(inputs: MixerInputs, prepared: PreparedDeck) -> Self {
        let shape = prepared.shape;
        let MixerInputs {
            scope,
            events,
            snapshot,
            config,
            fx,
        } = inputs;
        let mut render = prepared.render;
        render.hold_fx(fx, shape.sample_rate);
        let capacity = usize::try_from(shape.max_block_frames.get()).unwrap_or(usize::MAX);
        let declick_frames = config.declick_frames(shape.sample_rate).get();
        let evict_frames = config.evict_fade().get();
        Self {
            scope,
            snapshot,
            scratch: prepared.scratch,
            tempos: prepared.tempos,
            capacity,
            blocks: 0,
            recycle_per_block: config.recycle_per_block().get(),
            retired: false,
            session: PhantomData,
            deck: Deck {
                tracks: prepared.tracks,
                armed: prepared.armed,
                tails: prepared.tails,
                held: prepared.held,
                recycle: prepared.recycle,
                declick_frames,
                evict_frames,
                render,
                programs: prepared.programs,
                events,
                metrics: RtMetrics::default(),
                sample_rate: shape.sample_rate,
                declick: config.declick(),
                epoch: None,
                fx_store_revision: 0,
                output_meter: OutputMeter::default(),
            },
        }
    }

    pub(crate) fn prepare<S>(
        inputs: &MixerInputs,
        shape: StreamShape,
        pools: &PoolRegion<S>,
    ) -> Result<PreparedDeck, EqError>
    where
        S: HasPool<f32>,
    {
        let config = inputs.config;
        let slots = config.slots();
        let capacity = usize::try_from(shape.max_block_frames.get()).unwrap_or(usize::MAX);
        let tail_frames = FrameCount::new(
            config
                .declick_frames(shape.sample_rate)
                .get()
                .max(config.evict_fade().get()),
        );
        Ok(PreparedDeck {
            shape,
            tempos: Vec::with_capacity(capacity.saturating_add(1)),
            tails: (0..slots.get())
                .map(|_| SlotTail::new(pools, tail_frames))
                .collect::<Result<Vec<_>, _>>()?,
            scratch: [
                pools.get_with_len::<f32>(capacity)?,
                pools.get_with_len::<f32>(capacity)?,
            ],
            render: RenderPass::new(pools, shape, config)?,
            programs: DeckPrograms::new(inputs.scope, config.eq_bands(), &inputs.fx, capacity),
            tracks: TrackSlots::new(slots),
            armed: vec![None; slots.get()],
            held: vec![None; slots.get()],
            recycle: vec![0; slots.get()],
        })
    }

    pub(super) fn publish(&mut self, at: SessionFrame) {
        let snapshot = self.snapshot.input_buffer_mut();
        for (entry, slot) in snapshot.slots.iter_mut().zip(self.deck.tracks.slots()) {
            *entry = if self.retired {
                SlotSnapshot::default()
            } else {
                self.deck
                    .tracks
                    .at(slot)
                    .map_or_else(SlotSnapshot::default, |track| {
                        slot_snapshot(track, at, self.deck.epoch)
                    })
            };
        }
        snapshot.at = at;
        snapshot.sample_rate = self.deck.sample_rate.get();
        snapshot.blocks = self.blocks;
        snapshot.metrics = self.deck.metrics.snapshot();
        snapshot.output_meter = self.deck.output_meter.report;
        let active = self.deck.render.eq_bands();
        for (band, record) in snapshot.eq.bands_mut().iter_mut().enumerate().take(active) {
            if let Some(gain) = self.deck.render.eq_target_gain(band) {
                record.gain = gain;
            }
            record.killed = self.deck.render.eq_killed(band).unwrap_or(false);
        }
        snapshot.eq.set_active(active);
        self.deck.programs.publish(
            snapshot,
            if self.retired { None } else { self.deck.epoch },
            self.deck.render.control_values(),
            self.deck.render.filter_knob(),
            self.deck.render.fx_routes(),
            |unit, index| self.deck.render.fx_delivered(unit, index),
        );
        self.snapshot.publish();
    }

    pub(super) fn render_block(
        &mut self,
        level: Option<LevelInbox<'_, DeckProtocol>>,
        context: Option<&RenderContext<'_>>,
        start: SessionFrame,
        buffers: &mut ProcBuffers,
        frames: usize,
    ) -> bool {
        self.render_block_with_fx(
            level,
            BlockTurn {
                context,
                fx_slots: None,
                start,
                frames,
            },
            buffers,
        )
    }

    pub(super) fn render_block_with_fx(
        &mut self,
        level: Option<LevelInbox<'_, DeckProtocol>>,
        turn: BlockTurn<'_>,
        buffers: &mut ProcBuffers,
    ) -> bool {
        let BlockTurn {
            context,
            frames,
            start,
            ..
        } = turn;
        for channel in buffers.outputs.iter_mut().take(crate::consts::MIN_STEREO) {
            channel.fill(0.0);
        }
        let mut sounded = false;
        if !self.retired {
            if let Some(mut level) = level {
                sounded = if let Ok(sounded) = self.render_block_in(&mut level, turn, buffers) {
                    sounded
                } else {
                    for channel in buffers.outputs.iter_mut().take(crate::consts::MIN_STEREO) {
                        channel.fill(0.0);
                    }
                    false
                };
                if level.is_closing() && self.deck.tails_quiet() {
                    self.deck.cancel_program_epoch(&mut level);
                    level.retire();
                    self.retired = true;
                }
            } else {
                self.retired = true;
            }
            if self.retired {
                for (_, track) in self.deck.tracks.iter_mut() {
                    track.shut();
                }
            }
        }
        self.blocks = self.blocks.saturating_add(1);
        let end = SessionFrame::new(
            i64::from(start).saturating_add(i64::try_from(frames).unwrap_or(i64::MAX)),
        );
        match buffers.outputs.first_chunk::<2>() {
            Some([left, right])
                if !self.retired
                    && context.is_some()
                    && output_covers(buffers, frames, self.capacity) =>
            {
                self.deck.output_meter.measure(
                    start,
                    &left[..frames],
                    &right[..frames],
                    self.deck.sample_rate,
                );
            }
            _ => self.deck.output_meter.reset(),
        }
        self.publish(end);
        sounded
    }

    pub(super) fn render_block_in(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        turn: BlockTurn<'_>,
        buffers: &mut ProcBuffers,
    ) -> Result<bool, GainShapeError> {
        let BlockTurn {
            context,
            fx_slots,
            start,
            frames,
        } = turn;
        self.deck.recycle.fill(self.recycle_per_block);
        if let Some(context) = context {
            self.deck
                .observe_output_epoch(level, context.session_epoch(), start);
        }
        if let Some(store) = fx_slots
            && self.deck.fx_store_revision != store.before_revision()
        {
            self.deck.sync_fx_before_block(level, store);
        }
        let fx_dirty = fx_slots.is_some_and(|store| {
            store.has_block_changes() || self.deck.fx_store_revision != store.revision()
        });
        if frames == 0
            && let Some(store) = fx_slots
            && fx_dirty
        {
            self.deck
                .render
                .sync_fx_slots(store, &self.deck.programs, 0);
            self.deck.fx_store_revision = store.revision();
        }
        self.deck.arrivals(level);
        let mut sounded = false;
        let mut cursor = 0;
        while cursor < frames {
            let at = SessionFrame::new(
                i64::from(start).saturating_add(i64::try_from(cursor).unwrap_or(i64::MAX)),
            );
            if let Some(store) = fx_slots
                && store.has_block_changes()
            {
                self.deck.apply_fx_changes_at(level, store, cursor);
            }
            loop {
                let Some(due) = level.next_due(start, cursor.saturating_add(1)) else {
                    break;
                };
                self.deck
                    .take_due(due, RenderClock::Live(context), PlayerResource::read);
                self.deck.resolve_armed(level, start, at);
            }
            self.deck.maintain();
            if context.is_some() {
                self.deck.observe_ends(cursor, start, level);
            }
            self.deck
                .fire_ended(level, start, at, context.is_some(), PlayerResource::read);
            if cursor == 0 {
                self.deck.resume_continuations(level, start, context);
            }
            if let Some(context) = context {
                for (_, track) in self.deck.tracks.iter_mut() {
                    track.prepare_fade(context, at);
                }
            }
            let tempo_frames = context
                .and_then(|context| context.next_tempo(at))
                .and_then(|next| next.frames_since(at))
                .and_then(|count| usize::try_from(count).ok())
                .unwrap_or(frames - cursor);
            let command_frames = level
                .frames_until_due(at)
                .and_then(|count| usize::try_from(count).ok())
                .unwrap_or(frames - cursor);
            let fx_slot_frames = fx_slots.map_or(frames - cursor, |store| {
                store.frames_until_change(cursor, frames)
            });
            let span = self
                .deck
                .tracks
                .iter_mut()
                .filter_map(|(_, track)| track.frames_until_boundary(at))
                .fold(
                    (frames - cursor)
                        .min(command_frames)
                        .min(tempo_frames)
                        .min(fx_slot_frames),
                    usize::min,
                )
                .max(1);
            let end = cursor.saturating_add(span).min(frames);
            let end = if cursor < self.capacity {
                end.min(self.capacity)
            } else {
                end
            };
            sounded |= self.deck.render_range(
                (context, fx_slots.map(|store| (store, fx_dirty))),
                (buffers, &mut self.scratch),
                (start, cursor..end),
                level,
            )?;
            self.deck.advance(cursor..end, start, level);
            cursor = end;
        }
        if let Some(store) = fx_slots
            && fx_dirty
        {
            self.deck.fx_store_revision = store.revision();
        }
        self.deck.maintain();
        Ok(sounded)
    }

    #[must_use]
    pub fn track(&self, slot: Slot) -> Option<&PlayerTrack> {
        if self.retired {
            None
        } else {
            self.deck.tracks.at(slot)
        }
    }

    pub(crate) fn update_sample_rate(&mut self, rate: NonZeroU32) {
        self.deck.update_host_sample_rate(rate);
    }
}

fn slot_snapshot(
    track: &PlayerTrack,
    at: SessionFrame,
    epoch: Option<SessionEpoch>,
) -> SlotSnapshot {
    let position = track.position();
    SlotSnapshot {
        binding: epoch.and_then(|epoch| track.slot_binding(epoch)),
        output: track.output_snapshot(),
        state: track.state(),
        mark: track.mark(at),
        position,
        source: track.source_info(),
        frontier: track.decoded_frontier().max(position),
        gain: track.gain(),
        fade_end: track.fade_end(at),
    }
}

impl Deck {
    fn advance(
        &mut self,
        range: Range<usize>,
        start: SessionFrame,
        level: &mut LevelInbox<'_, DeckProtocol>,
    ) {
        let at = range.end.checked_sub(1).map(|last| {
            SessionFrame::new(
                i64::from(start).saturating_add(i64::try_from(last).unwrap_or(i64::MAX)),
            )
        });
        for slot in self.tracks.slots() {
            let Some(track) = self.tracks.at_mut(slot) else {
                continue;
            };
            let mut sink = RtSink::new(&mut self.events, &self.metrics, slot, start);
            track.advance(range.clone(), &mut sink);
            let completed = track.output_program().zip(at).and_then(|(seq, at)| {
                let curve =
                    output_curve(level, Some(seq), slot).expect("the output program is active");
                track.advance_output(curve, at)
            });
            let stopped = track.take_stop();
            if let Some((seq, resume)) = stopped
                && level
                    .committed_mut(seq)
                    .is_some_and(|commands| answer_stop(commands, slot, resume))
            {
                self.complete_output(level, seq);
            }
            if let Some(seq) = completed {
                self.complete_output(level, seq);
            }
        }
    }

    pub(in crate::rt) fn finish_underrun(&mut self, slot: Slot, at: SessionFrame) {
        if let Some(track) = self.tracks.at_mut(slot) {
            let mut sink = RtSink::new(&mut self.events, &self.metrics, slot, at);
            track.finish_underrun(0, &mut sink);
        }
    }

    pub(crate) fn maintain(&mut self) {
        for (slot, track) in self.tracks.iter_mut() {
            track.recycle_obsolete(&mut self.recycle[slot.index()]);
        }
    }

    pub(crate) fn observe_ends(
        &mut self,
        cursor: usize,
        start: SessionFrame,
        level: &mut LevelInbox<'_, DeckProtocol>,
    ) -> bool {
        let mut ended = false;
        for slot in self.tracks.slots() {
            let Some(track) = self.tracks.at_mut(slot) else {
                continue;
            };
            let mut sink = RtSink::new(&mut self.events, &self.metrics, slot, start);
            if track.poll_end(cursor, &mut self.recycle[slot.index()], &mut sink) {
                ended = true;
                let curve = output_curve(level, track.output_program(), slot);
                let completed = track.cancel_output(curve, sink.at(cursor));
                if let Some(seq) = completed {
                    self.complete_output(level, seq);
                }
            }
        }
        ended
    }

    fn render_range(
        &mut self,
        (context, fx_slots): (Option<&RenderContext<'_>>, Option<(&FxSlotStore, bool)>),
        (buffers, scratch): (
            &mut ProcBuffers,
            &mut [SampleBuffer; crate::consts::MIN_STEREO],
        ),
        (start, range): (SessionFrame, Range<usize>),
        level: &mut LevelInbox<'_, DeckProtocol>,
    ) -> Result<bool, GainShapeError> {
        let [scratch_left, scratch_right] = scratch;
        let capacity = scratch_left.len().min(scratch_right.len());
        if context.is_none() {
            if let Some((store, true)) = fx_slots {
                self.render
                    .sync_fx_slots(store, &self.programs, range.start);
            }
            for tail in &mut self.tails {
                tail.advance(range.len());
            }
            return Ok(false);
        }
        if !output_covers(buffers, range.end, capacity) {
            if let Some((store, true)) = fx_slots {
                self.render
                    .sync_fx_slots(store, &self.programs, range.start);
            }
            for tail in &mut self.tails {
                tail.advance(range.len());
            }
            return Ok(false);
        }
        if self.render.take_priming() {
            for (_, track) in self.tracks.iter_mut() {
                track.snap_gate();
            }
        }
        let mut read = [
            &mut scratch_left[..capacity],
            &mut scratch_right[..capacity],
        ];
        let (main, sends) = buffers.outputs.split_at_mut(crate::consts::MIN_STEREO);
        let [out_left, out_right] = main else {
            return Ok(false);
        };
        let mut bus = [&mut out_left[..], &mut out_right[..]];
        let mut sounded = false;
        for slot in self.tracks.slots() {
            let Some(track) = self.tracks.at_mut(slot) else {
                continue;
            };
            if track.state() != SlotState::Playing {
                continue;
            }
            let mut sink = RtSink::new(&mut self.events, &self.metrics, slot, start);
            let curve = output_curve(level, track.output_program(), slot);
            let outcome = track.render(
                context.map(|context| &**context),
                TrackBuffers {
                    scratch: &mut read,
                    bus: &mut bus,
                },
                range.clone(),
                &mut self.recycle[slot.index()],
                &mut sink,
                curve,
            );
            if let Some(seq) = track.poll_output_end(
                outcome.ended_at(&range),
                &mut self.recycle[slot.index()],
                &mut sink,
                curve,
            ) {
                self.complete_output(level, seq);
            }
            sounded = true;
        }
        let [left, right] = &mut bus;
        for tail in &mut self.tails {
            if tail.is_sounding() {
                tail.mix(left, right, range.clone());
                sounded = true;
            }
        }
        self.finish_range(
            level,
            (start, range.clone()),
            ([&mut left[range.clone()], &mut right[range]], sends),
            (sounded, fx_slots),
        )
    }

    fn tails_quiet(&self) -> bool {
        self.tails.iter().all(|tail| !tail.is_sounding())
    }

    fn update_host_sample_rate(&mut self, sample_rate: NonZeroU32) {
        if self.sample_rate == sample_rate {
            return;
        }
        self.sample_rate = sample_rate;
        self.output_meter.reset();
        self.declick_frames =
            FrameCount::for_seconds(self.declick.smooth_seconds, sample_rate).get();
        for (_, track) in self.tracks.iter_mut() {
            track.set_host_sample_rate(sample_rate);
        }
        self.render.update_sample_rate(sample_rate);
    }
}

impl<E: SessionInbox> AudioNodeProcessor for DeckMixer<E> {
    fn new_stream(&mut self, stream_info: &StreamInfo, _context: &mut ProcStreamCtx) {
        self.deck.update_host_sample_rate(stream_info.sample_rate);
    }

    #[kithara::rtsan_forbid_blocking]
    fn process(
        &mut self,
        info: &ProcInfo,
        mut buffers: ProcBuffers,
        extra: &mut ProcExtra,
    ) -> ProcessStatus {
        let start = SessionFrame::new(info.clock_samples.0);
        let geometry_valid = output_covers(&buffers, info.frames, self.capacity)
            && self.deck.tails.iter().all(|tail| {
                tail.capacity() >= self.deck.declick_frames.max(self.deck.evict_frames)
            });
        let mut tempos = take(&mut self.tempos);
        tempos.clear();
        let output = read_render_context(&extra.store, info)
            .ok()
            .filter(|context| geometry_valid && context.tempos().len() <= tempos.capacity())
            .map(|context| {
                tempos.extend_from_slice(context.tempos());
                (*context).clone()
            });
        let context = output.and_then(|output| RenderContext::new(output, &tempos));
        let fx_slots = take_fx_slots(&mut extra.store);
        let level = extra
            .store
            .try_get_mut::<E>()
            .and_then(|session| session.scope(self.scope));
        let sounded = self.render_block_with_fx(
            level,
            BlockTurn {
                context: context.as_ref(),
                fx_slots: fx_slots.as_ref(),
                start,
                frames: info.frames,
            },
            &mut buffers,
        );
        if let Some(fx_slots) = fx_slots {
            put_fx_slots(&mut extra.store, fx_slots);
        }
        self.tempos = tempos;
        let silent = self.seal_sends(buffers.outputs, info.out_silence_mask);
        if sounded {
            ProcessStatus::outputs_modified_with_silence_mask(silent)
        } else {
            ProcessStatus::ClearAllOutputs
        }
    }
}

impl<E: SessionInbox> DeckMixer<E> {
    /// Clear each send pair no unit wrote in the block, unless the graph
    /// already holds it silent, and answer the silence of every send channel.
    pub(crate) fn seal_sends(
        &mut self,
        outputs: &mut [&mut [f32]],
        silent: SilenceMask,
    ) -> SilenceMask {
        let sent = self.deck.render.take_sent();
        let mut mask = SilenceMask::NONE_SILENT;
        for (channel, output) in outputs
            .iter_mut()
            .enumerate()
            .skip(crate::consts::MIN_STEREO)
        {
            let unit = (channel - crate::consts::MIN_STEREO) / crate::consts::MIN_STEREO;
            if sent & (1 << unit) == 0 {
                if !silent.is_channel_silent(channel) {
                    output.fill(0.0);
                }
                mask.set_channel(channel, true);
            }
        }
        mask
    }
}

fn output_covers(buffers: &ProcBuffers, end: usize, capacity: usize) -> bool {
    end <= capacity
        && buffers.outputs.len() >= crate::consts::MIN_STEREO
        && buffers.outputs.iter().all(|channel| channel.len() >= end)
}
