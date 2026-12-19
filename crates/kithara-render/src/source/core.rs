use std::{
    num::NonZeroU32,
    ops::ControlFlow,
    task::{Context, Poll},
};

use kithara_audio::{
    AudioReadError, AudioSource, Fetch, SeekOutcome, SourceDiscontinuity, SourceEnd,
    TrackFailureKind, TrackStep, WaitingReason,
};
use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, FrameCount};
use kithara_warp::WarpRenderError;

use super::range::resolve_held_source_range;
use crate::{
    LaneFrame, LaneSetup,
    lane::{Lane, LaneChange},
};

#[derive(Clone, Copy)]
pub(super) enum DrainState {
    Open,
    LiveWarp,
    /// The outgoing source drains to its physical end before the stage adopts
    /// the decoder's source clock change.
    Cut,
    Warp,
    Exhausted,
}

pub(super) struct PendingInput {
    pub(super) chunk: AudioChunk,
    pub(super) consumed_frames: usize,
}

/// The sole producer-side Warp stage before the play output ring.
pub struct WarpSource<T, S> {
    pub(super) spec: AudioSpec,
    pub(super) drain_state: DrainState,
    discontinuity: Option<SourceDiscontinuity>,
    lane: Lane,
    pub(super) pending_input: Option<PendingInput>,
    pub(super) prepared_frames: Option<usize>,
    pub(super) render_input: Option<SampleBuffer>,
    pub(super) retired_input: Option<AudioChunk>,
    staged_meta: Option<AudioChunkInfo>,
    pools: PoolRegion<S>,
    pub(super) source: T,
    pub(super) warp: kithara_warp::WarpRenderer<S>,
    pub(super) quantum_failed: bool,
    terminal_failure: Option<TrackFailureKind>,
}

impl<T, S> WarpSource<T, S>
where
    T: AudioSource<Chunk = AudioChunk>,
    S: HasPool<f32>,
{
    /// Builds the stage over a decoded source and its Warp renderer; `lane`
    /// brings the lane commands it runs at frames of its output.
    pub fn new(
        source: T,
        warp: kithara_warp::WarpRenderer<S>,
        spec: AudioSpec,
        pools: PoolRegion<S>,
        lane: LaneSetup,
    ) -> Self {
        let discontinuity = source.discontinuity();
        Self {
            source,
            warp,
            discontinuity,
            spec,
            pools,
            lane: Lane::new(lane.inbox, lane.preload_chunks, lane.declick),
            drain_state: DrainState::Open,
            pending_input: None,
            staged_meta: None,
            prepared_frames: None,
            render_input: None,
            retired_input: None,
            quantum_failed: false,
            terminal_failure: None,
        }
    }

    fn clear_staging(&mut self) {
        if let Some(input) = self.render_input.as_mut() {
            input.clear();
        }
        self.staged_meta = None;
        self.prepared_frames = None;
    }

    /// Output frames of this lane's Jump ramp at its current sample rate.
    #[must_use]
    pub fn declick_frames(&self) -> FrameCount {
        self.lane.declick_frames(self.spec.sample_rate)
    }

    fn discard_staged_input(&mut self) {
        self.retire_pending_input();
        self.clear_staging();
        self.quantum_failed = false;
    }

    /// Exact output latency of the prepared engine.
    #[must_use]
    pub fn engine_latency(&self) -> FrameCount {
        self.warp.engine_latency()
    }

    fn fail(&mut self, failure: TrackFailureKind) -> TrackStep<AudioChunk> {
        TrackStep::Failed(*self.terminal_failure.get_or_insert(failure))
    }

    pub(super) fn prepare_staging(&mut self) {
        if self.quantum_failed
            || self.lane.output_limit() == 0
            || matches!(self.drain_state, DrainState::Cut)
        {
            return;
        }
        let pending_span = self
            .pending_input
            .as_ref()
            .filter(|pending| pending.chunk.spec() == self.spec)
            .and_then(|pending| {
                let remaining = pending
                    .chunk
                    .frames()
                    .checked_sub(pending.consumed_frames)?;
                Some((
                    Self::span_meta(pending.chunk.meta, pending.consumed_frames, remaining)?,
                    remaining,
                ))
            });
        let staged = self.staged_frames();
        let span = self.staged_meta.map_or(pending_span, |meta| {
            Some((
                meta,
                staged.saturating_add(pending_span.map_or(0, |(_, remaining)| remaining)),
            ))
        });
        let Some((meta, remaining)) = span else {
            return;
        };
        let frames = match self.prepare_quantum(meta, remaining) {
            Ok(frames) => frames,
            Err(WarpRenderError::NeedsService) => {
                if self.warp.transition_pending() {
                    self.drain_state = DrainState::LiveWarp;
                }
                return;
            }
            Err(error) => {
                tracing::error!(%error, "decoded source cannot be prepared for Warp");
                self.quantum_failed = true;
                return;
            }
        };
        let frames = frames.get();
        let Some(required) = frames.checked_mul(usize::from(self.spec.channels().max(1))) else {
            self.quantum_failed = true;
            return;
        };

        let mut input = self
            .render_input
            .take()
            .unwrap_or_else(|| self.pools.get::<f32>());
        let staged_samples = input.len();
        if input.ensure_len(required.max(staged_samples)).is_err() {
            self.render_input = Some(input);
            self.quantum_failed = true;
            return;
        }
        input.truncate(staged_samples);
        self.render_input = Some(input);
        if frames == 0 && staged == 0 {
            self.staged_meta = Self::span_meta(meta, 0, 0);
        }
        self.prepared_frames = Some(frames);
    }

    fn retire_pending_input(&mut self) {
        let Some(pending) = self.pending_input.take() else {
            return;
        };
        if let Some(chunk) = self.retired_input.take() {
            self.source.retire_chunk(chunk);
        }
        self.retired_input = Some(pending.chunk);
    }

    /// Runs commands at the output cursor before producing more samples,
    /// then shows the renderer the speed law the next timed batch brings.
    /// Returns whether a command reset the decoded source.
    ///
    /// `rendering` says whether the source produces after this service.
    ///
    /// # Errors
    /// Returns the source's seek classification or a render failure.
    pub fn service_commands(&mut self, rendering: bool) -> Result<bool, TrackFailureKind> {
        self.warp.prepare(self.spec);
        if self.quantum_failed || self.terminal_failure.is_some() {
            self.lane
                .reject_preparation(self.terminal_failure.unwrap_or(TrackFailureKind::Render));
        }
        let accepting = matches!(self.drain_state, DrainState::Open)
            && self.clock_change().is_none()
            && self.terminal_failure.is_none()
            && !self.quantum_failed
            && self.warp.accepts_input();
        let changed = self.lane.execute_due(
            &mut self.source,
            &mut self.warp,
            self.spec,
            accepting,
            rendering,
        )?;
        let ahead = self.lane.anticipate_speed(&mut self.warp)?;
        if changed == LaneChange::Source {
            self.discard_staged_input();
            self.drain_state = DrainState::Open;
            self.discontinuity = self.source.discontinuity();
            self.spec = self.discontinuity.map_or(self.spec, |stamp| *stamp.spec());
        } else if changed == LaneChange::Controls || ahead {
            self.prepared_frames = None;
            self.warp.discard_quantum();
        }
        self.prepare_renderers(self.spec);
        Ok(changed == LaneChange::Source)
    }

    delegate::delegate! {
        to self.lane {
            /// Current segment-relative output frame.
            #[must_use]
            pub const fn cursor(&self) -> LaneFrame;
            /// Exact source position represented by the lane output cursor, when established.
            #[must_use]
            pub const fn position(&self) -> Option<Duration>;
            /// Checks the first PCM against its pending lane entry before publication.
            pub(crate) fn check_admission(&self, meta: &AudioChunkInfo) -> Result<(), TrackFailureKind>;
            pub(crate) fn reject_preparation(&mut self, failure: TrackFailureKind);
            /// Records successful admission of the current segment's chunk.
            pub fn admitted(&mut self);
            pub(crate) fn upstream_parked(&mut self);
            pub(crate) fn finish_preload(&mut self);
            /// Whether admission has made the current segment ready for playback.
            #[must_use]
            pub fn is_preloaded(&self) -> bool;
            /// Registers the owning task's wake for lane command arrivals.
            pub fn poll_commands(&mut self, context: &mut Context<'_>) -> Poll<()>;
        }
    }
}

impl<T, S> WarpSource<T, S>
where
    T: AudioSource<Chunk = AudioChunk>,
    S: HasPool<f32>,
{
    fn accept_source_chunk(&mut self, mut data: AudioChunk) -> TrackStep<AudioChunk> {
        let channels = usize::from(data.spec().channels());
        if channels == 0 || !data.samples.len().is_multiple_of(channels) {
            return self.fail(TrackFailureKind::Render);
        }
        let Some(geometry) = data.meta.source_geometry() else {
            tracing::error!("decoded source has invalid PCM geometry");
            return self.fail(TrackFailureKind::Render);
        };
        if !geometry.is_affine() {
            tracing::error!(error = %WarpRenderError::UnsupportedSourceGeometry,
                        "decoded source cannot enter Warp");
            return self.fail(TrackFailureKind::Render);
        }
        data.meta.source_span = Some(geometry);
        if data.spec() == self.spec
            && let Err(error) =
                self.lane
                    .observe_input(&mut self.warp, data.meta, self.source.visible_origin())
        {
            tracing::error!(%error, "decoded source misses the segment entry");
            return self.fail(TrackFailureKind::Render);
        }
        if data.spec() == self.spec
            && self.prepared_frames.is_none()
            && self
                .prepare_quantum(data.meta, data.frames())
                .is_ok_and(|frames| frames.get() == data.frames())
        {
            return self
                .render_source_quantum(data)
                .map_or(TrackStep::StateChanged, TrackStep::Produced);
        }
        self.pending_input = Some(PendingInput {
            chunk: data,
            consumed_frames: 0,
        });
        TrackStep::StateChanged
    }

    fn affine_span_meta(
        original: AudioChunkInfo,
        offset: u64,
        frames: u32,
    ) -> Option<AudioChunkInfo> {
        let mut meta = original;
        meta.frame_offset = original.frame_offset.checked_add(offset)?;
        meta.timestamp = original
            .timestamp
            .checked_add(original.spec.duration_for(offset).ok()?)?;
        meta.frames = frames;
        meta.end_timestamp = meta
            .timestamp
            .checked_add(original.spec.duration_for(u64::from(frames)).ok()?)?;
        meta.source_byte_offset = None;
        meta.source_bytes = 0;
        meta.end_of_track = original.end_of_track
            && offset.checked_add(u64::from(frames))? == u64::from(original.frames);
        Some(meta)
    }

    fn held_pending_frames(
        pending: &PendingInput,
        frames: usize,
    ) -> Option<super::range::HeldFrames> {
        if frames == 0 {
            return Some(super::range::HeldFrames {
                offset: pending.consumed_frames,
                count: 0,
            });
        }
        let start = u64::try_from(pending.consumed_frames).ok()?;
        let end = start.checked_add(u64::try_from(frames).ok()?)?;
        let geometry = pending.chunk.meta.source_geometry()?;
        let source = geometry.for_output_range(start..end)?;
        resolve_held_source_range(
            &pending.chunk,
            pending.chunk.meta.segment,
            pending.chunk.meta.source_revision,
            source.start()..source.end(),
        )?;
        Some(super::range::HeldFrames {
            offset: pending.consumed_frames,
            count: frames,
        })
    }

    fn span_meta(original: AudioChunkInfo, offset: usize, frames: usize) -> Option<AudioChunkInfo> {
        let offset = u64::try_from(offset).ok()?;
        let frames = u32::try_from(frames).ok()?;
        let mut meta = original;
        if let Some(span) = original.source_span {
            let end = offset.checked_add(u64::from(frames))?;
            let span = span.for_output_range(offset..end)?;
            meta.frame_offset = original.frame_offset.checked_add(offset)?;
            meta.timestamp = span.position_at(0)?;
            meta.end_timestamp = span.position_at(span.output_frames())?;
            meta.frames = frames;
            meta.source_span = Some(span);
            meta.source_byte_offset = None;
            meta.source_bytes = 0;
            meta.end_of_track = original.end_of_track && end == u64::from(original.frames);
            return Some(meta);
        }
        Self::affine_span_meta(meta, offset, frames)
    }

    pub(super) fn stage_pending(&mut self) -> bool {
        let channels = usize::from(self.spec.channels().max(1));
        let Some(capacity) = self
            .prepared_frames
            .and_then(|frames| frames.checked_mul(channels))
        else {
            return false;
        };
        let staged = self.render_input.as_ref().map_or(0, |input| input.len());
        let staged_frames = staged / channels;
        let Some(pending) = self.pending_input.as_mut() else {
            return false;
        };
        if pending.chunk.spec() != self.spec {
            tracing::error!(expected = ?self.spec, incoming = ?pending.chunk.meta,
                "staged decoded PCM has a different format");
            self.quantum_failed = true;
            return false;
        }

        let pending_frame = u64::try_from(pending.consumed_frames)
            .ok()
            .and_then(|consumed| pending.chunk.meta.frame_offset.checked_add(consumed));
        let expected_frame = self.staged_meta.and_then(|meta| {
            meta.frame_offset
                .checked_add(u64::try_from(staged_frames).ok()?)
        });
        if staged > 0
            && (expected_frame != pending_frame
                || self.staged_meta.is_some_and(|meta| {
                    meta.media_origin != pending.chunk.meta.media_origin
                        || meta.source_revision != pending.chunk.meta.source_revision
                }))
        {
            tracing::error!(?expected_frame, ?pending_frame, staged = ?self.staged_meta,
                incoming = ?pending.chunk.meta, "staged decoded PCM is not contiguous");
            self.quantum_failed = true;
            return false;
        }

        let remaining_frames = pending
            .chunk
            .frames()
            .checked_sub(pending.consumed_frames);
        let Some(remaining_frames) = remaining_frames else {
            self.quantum_failed = true;
            return false;
        };
        let Some(free_samples) = capacity.checked_sub(staged) else {
            self.quantum_failed = true;
            return false;
        };
        let frames = remaining_frames.min(free_samples / channels);
        let Some(held) = Self::held_pending_frames(pending, frames) else {
            self.quantum_failed = true;
            return false;
        };
        if held.offset != pending.consumed_frames || held.count != frames {
            self.quantum_failed = true;
            return false;
        }
        let Some(source_start) = held.offset.checked_mul(channels) else {
            self.quantum_failed = true;
            return false;
        };
        let Some(samples) = held.count.checked_mul(channels) else {
            self.quantum_failed = true;
            return false;
        };
        let Some(source_end) = source_start.checked_add(samples) else {
            self.quantum_failed = true;
            return false;
        };
        let Some(source) = pending.chunk.samples.get(source_start..source_end) else {
            self.quantum_failed = true;
            return false;
        };
        if staged == 0 {
            self.staged_meta = Self::span_meta(pending.chunk.meta, held.offset, held.count);
        } else if let Some(meta) = self.staged_meta.as_mut() {
            let Some(next) = Self::span_meta(pending.chunk.meta, held.offset, held.count) else {
                self.quantum_failed = true;
                return false;
            };
            if let Some(span) = meta.source_span {
                let Some(span) = next.source_span.and_then(|next| span.followed_by(next)) else {
                    tracing::error!(staged = ?meta, incoming = ?next,
                        "staged decoded PCM source mappings do not join");
                    self.quantum_failed = true;
                    return false;
                };
                meta.source_span = Some(span);
            }
            meta.end_timestamp = next.end_timestamp;
            meta.visible_origin = next.visible_origin;
            let Some(total_frames) = staged_frames.checked_add(held.count) else {
                self.quantum_failed = true;
                return false;
            };
            let Ok(total) = u32::try_from(total_frames) else {
                self.quantum_failed = true;
                return false;
            };
            meta.frames = total;
            meta.end_of_track = next.end_of_track;
        }
        let Some(input) = self.render_input.as_mut() else {
            self.quantum_failed = true;
            return false;
        };
        let Some(end) = staged.checked_add(samples) else {
            self.quantum_failed = true;
            return false;
        };
        if end > input.capacity() || input.try_extend_from_slice(source).is_err() {
            self.quantum_failed = true;
            return false;
        }
        let Some(consumed_frames) = pending.consumed_frames.checked_add(held.count) else {
            self.quantum_failed = true;
            return false;
        };
        pending.consumed_frames = consumed_frames;
        let consumed = pending.consumed_frames == pending.chunk.frames();
        if consumed {
            self.retire_pending_input();
        }
        consumed
    }

    fn staged_frames(&self) -> usize {
        let channels = usize::from(self.spec.channels().max(1));
        self.render_input.as_ref().map_or(0, |input| input.len()) / channels
    }

    fn step_buffered(&mut self) -> Option<TrackStep<AudioChunk>> {
        if matches!(self.drain_state, DrainState::Exhausted) {
            return Some(TrackStep::Eof);
        }
        if let Some(step) = self.drain_step() {
            return Some(step);
        }
        if let Some(step) = self.render_whole_pending() {
            return Some(step);
        }
        if let Some(step) = self.render_full_quantum() {
            return Some(step);
        }
        if self.pending_input.is_some() {
            if self.prepared_frames.is_none() {
                return Some(TrackStep::Blocked(WaitingReason::Waiting));
            }
            self.stage_pending();
            return Some(
                self.render_full_quantum()
                    .unwrap_or(TrackStep::StateChanged),
            );
        }
        None
    }

    fn step_source(&mut self) -> TrackStep<AudioChunk> {
        match self.source.step_track() {
            TrackStep::Produced(Fetch::Data { data, .. }) => self.accept_source_chunk(data),
            TrackStep::Produced(Fetch::Failure { failure }) | TrackStep::Failed(failure) => {
                self.fail(failure)
            }
            TrackStep::Eof | TrackStep::Produced(Fetch::NaturalEof) => {
                self.begin_drain();
                let frames = self.staged_frames();
                if frames == 0 {
                    TrackStep::StateChanged
                } else {
                    let Some(frames) = self.warp.prepare_terminal_quantum(frames) else {
                        self.quantum_failed = true;
                        return self.fail(TrackFailureKind::Render);
                    };
                    self.prepared_frames = Some(frames.get());
                    self.render_staged(frames.get())
                }
            }
            TrackStep::StateChanged => {
                self.sync_discontinuity();
                TrackStep::StateChanged
            }
            TrackStep::Blocked(reason) => TrackStep::Blocked(reason),
        }
    }
}

impl<T, S> WarpSource<T, S>
where
    T: AudioSource<Chunk = AudioChunk>,
    S: HasPool<f32>,
{
    fn begin_drain(&mut self) {
        self.lane.abort_proposals();
        self.drain_state = DrainState::Warp;
    }

    /// The decoder's stamp when it changes the source clock from the adopted one.
    fn clock_change(&self) -> Option<SourceDiscontinuity> {
        self.source
            .discontinuity()
            .filter(|next| self.discontinuity.is_none_or(|adopted| adopted != *next))
    }

    fn commit_quantum(&mut self) -> Result<bool, WarpRenderError> {
        let changed = self.lane.commit_quantum(&mut self.warp)?;
        if changed {
            self.prepared_frames = None;
            self.warp.discard_quantum();
        }
        Ok(changed)
    }

    fn drain_step(&mut self) -> Option<TrackStep<AudioChunk>> {
        if let DrainState::LiveWarp = self.drain_state {
            let Ok(chunk) = self.warp.drain(self.lane.output_limit()) else {
                self.quantum_failed = true;
                return Some(TrackStep::StateChanged);
            };
            if !self.warp.transition_pending() {
                self.drain_state = DrainState::Open;
            }
            return Some(
                chunk
                    .and_then(|chunk| self.fetch(chunk))
                    .map_or(TrackStep::StateChanged, TrackStep::Produced),
            );
        }

        if let DrainState::Warp = self.drain_state {
            let Ok(chunk) = self.warp.drain(self.lane.output_limit()) else {
                self.quantum_failed = true;
                return Some(TrackStep::StateChanged);
            };
            if let Some(chunk) = chunk {
                return Some(
                    self.fetch(chunk)
                        .map_or(TrackStep::StateChanged, TrackStep::Produced),
                );
            }
            self.drain_state = DrainState::Exhausted;
            return Some(TrackStep::Eof);
        }
        None
    }

    pub(super) fn emit_output(
        &mut self,
        mut output: AudioChunk,
        source_end: Option<SourceEnd>,
    ) -> Option<Fetch<AudioChunk>> {
        if output.frames() > self.lane.output_limit() {
            self.quantum_failed = true;
            return None;
        }
        if let Some(span) = output.meta.source_span {
            output.meta.timestamp = span.position_at(0)?;
            output.meta.end_timestamp = span.position_at(span.output_frames())?;
        }
        self.lane.stamp(&mut output);
        Some(match source_end {
            Some(end) => Fetch::rendered(output, end),
            None => Fetch::data(output),
        })
    }

    fn fetch(&mut self, data: AudioChunk) -> Option<Fetch<AudioChunk>> {
        let Some(span) = data.meta.source_span else {
            self.quantum_failed = true;
            return None;
        };
        let source_end = SourceEnd::new(span.end(), span.sample_rate())
            .with_mapping_revision(span.mapping_revision());
        self.emit_output(data, Some(source_end))
    }

    /// Plans a numeric source window at the lane cursor, bounded by its schedule.
    fn prepare_quantum(
        &mut self,
        meta: AudioChunkInfo,
        remaining: usize,
    ) -> Result<FrameCount, WarpRenderError> {
        self.lane.prepare_quantum(
            &mut self.warp,
            meta,
            remaining,
            self.source.visible_origin(),
        )
    }

    fn prepare_renderers(&mut self, spec: AudioSpec) {
        self.spec = spec;
        self.warp.prepare(spec);
        if self.warp.transition_pending() {
            match self.warp.prepare_engine_latency(spec) {
                Ok(_) | Err(WarpRenderError::NeedsService) => {}
                Err(_) => {
                    self.quantum_failed = true;
                    return;
                }
            }
        }
        if self.warp.transition_pending() && matches!(self.drain_state, DrainState::Open) {
            self.drain_state = DrainState::LiveWarp;
        }
        if !self.warp.transition_pending() {
            self.prepare_staging();
        }
    }

    fn render_full_quantum(&mut self) -> Option<TrackStep<AudioChunk>> {
        let frames = self.prepared_frames?;
        (self.staged_frames() >= frames).then(|| self.render_staged(frames))
    }

    fn render_quantum(
        &mut self,
        chunk: AudioChunk,
    ) -> ControlFlow<AudioChunk, Option<Fetch<AudioChunk>>> {
        let output = self.warp.render_quantum(chunk)?;
        if self.warp.transition_pending() && !matches!(self.drain_state, DrainState::Cut) {
            self.drain_state = DrainState::LiveWarp;
        }
        ControlFlow::Continue(output.and_then(|output| self.fetch(output)))
    }

    fn render_source_quantum(&mut self, chunk: AudioChunk) -> Option<Fetch<AudioChunk>> {
        match self.commit_quantum() {
            Ok(true) => {
                debug_assert!(self.pending_input.is_none());
                self.pending_input = Some(PendingInput {
                    chunk,
                    consumed_frames: 0,
                });
                self.prepare_staging();
                return None;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::error!(%error, "render boundary cannot be committed");
                self.retired_input = Some(chunk);
                self.quantum_failed = true;
                return None;
            }
        }
        match self.render_quantum(chunk) {
            ControlFlow::Continue(output) => output,
            ControlFlow::Break(input) => {
                debug_assert!(self.retired_input.is_none());
                self.retired_input = Some(input);
                self.quantum_failed = true;
                None
            }
        }
    }

    pub(super) fn render_staged(&mut self, frames: usize) -> TrackStep<AudioChunk> {
        if self.quantum_failed {
            return self.fail(TrackFailureKind::Render);
        }
        match self.commit_quantum() {
            Ok(true) => {
                self.prepare_staging();
                return TrackStep::StateChanged;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::error!(%error, "staged render boundary cannot be committed");
                self.quantum_failed = true;
                return self.fail(TrackFailureKind::Render);
            }
        }
        let channels = usize::from(self.spec.channels().max(1));
        let Some(samples) = frames.checked_mul(channels) else {
            self.quantum_failed = true;
            return self.fail(TrackFailureKind::Render);
        };
        let Some(staged_meta) = self.staged_meta else {
            self.quantum_failed = true;
            return self.fail(TrackFailureKind::Render);
        };
        let Some(meta) = Self::span_meta(staged_meta, 0, frames) else {
            self.quantum_failed = true;
            return self.fail(TrackFailureKind::Render);
        };
        let Some(mut input) = self.render_input.take() else {
            return TrackStep::StateChanged;
        };
        if input.len() < samples {
            self.render_input = Some(input);
            self.quantum_failed = true;
            return self.fail(TrackFailureKind::Render);
        }
        self.staged_meta = None;
        self.prepared_frames = None;
        if input.len() > samples {
            let mut prefix = self.pools.get::<f32>();
            if prefix.ensure_len(samples).is_err() {
                self.render_input = Some(input);
                self.quantum_failed = true;
                return self.fail(TrackFailureKind::Render);
            }
            prefix.copy_from_slice(&input[..samples]);
            drop(input.drain(..samples));
            self.staged_meta = Self::span_meta(staged_meta, frames, input.len() / channels);
            self.render_input = Some(input);
            input = prefix;
        }
        match self.render_quantum(AudioChunk::new(meta, input)) {
            ControlFlow::Continue(output) => {
                output.map_or(TrackStep::StateChanged, TrackStep::Produced)
            }
            ControlFlow::Break(input) => {
                self.render_input = Some(input.samples);
                self.quantum_failed = true;
                self.fail(TrackFailureKind::Render)
            }
        }
    }

    fn render_whole_pending(&mut self) -> Option<TrackStep<AudioChunk>> {
        if self.staged_frames() != 0 {
            return None;
        }
        let prepared = self.prepared_frames?;
        let pending = self.pending_input.as_ref()?;
        if pending.consumed_frames != 0 || pending.chunk.frames() != prepared {
            return None;
        }
        let pending = self.pending_input.take()?;
        self.prepared_frames = None;
        Some(
            self.render_source_quantum(pending.chunk)
                .map_or(TrackStep::StateChanged, TrackStep::Produced),
        )
    }

    fn reset_renderers(&mut self) {
        if self.lane.invalidate_proposals() {
            self.terminal_failure = Some(TrackFailureKind::Render);
        }
        self.warp.reset();
    }

    /// Drains the outgoing source to its end, one bounded packet per step,
    /// before adopting the new decoder source clock.
    /// The incoming revision starts at the phase left past that end.
    fn step_cut(&mut self) -> Option<TrackStep<AudioChunk>> {
        let Some(next) = self.clock_change() else {
            if matches!(self.drain_state, DrainState::Cut) {
                self.drain_state = DrainState::Open;
            }
            return None;
        };
        self.lane.abort_proposals();
        match self.drain_state {
            DrainState::Open => {
                if self
                    .pending_input
                    .as_ref()
                    .is_some_and(|pending| pending.chunk.spec() == self.spec)
                    || self.quantum_failed
                {
                    return None;
                }
                let staged = self.staged_frames();
                if staged > 0 {
                    let Some(prepared) = self.prepared_frames else {
                        return Some(TrackStep::StateChanged);
                    };
                    if staged >= prepared {
                        return None;
                    }
                    let Some(frames) = self.warp.prepare_terminal_quantum(staged) else {
                        self.quantum_failed = true;
                        return Some(self.fail(TrackFailureKind::Render));
                    };
                    self.prepared_frames = Some(frames.get());
                    self.drain_state = DrainState::Cut;
                    return Some(self.render_staged(frames.get()));
                }
                self.drain_state = DrainState::Cut;
            }
            DrainState::Cut => {}
            DrainState::LiveWarp | DrainState::Warp | DrainState::Exhausted => return None,
        }
        if self.quantum_failed {
            return Some(self.fail(TrackFailureKind::Render));
        }
        let limit = self.lane.output_limit();
        if limit == 0 {
            return Some(TrackStep::StateChanged);
        }
        match self.warp.drain_source_cut(limit, next.revision()) {
            Ok(Some(chunk)) => Some(
                self.fetch(chunk)
                    .map_or(TrackStep::StateChanged, TrackStep::Produced),
            ),
            Ok(None) => {
                let incoming = self.pending_input.take();
                self.discard_staged_input();
                self.lane.clear_input_basis();
                self.discontinuity = Some(next);
                self.spec = *next.spec();
                self.drain_state = DrainState::Open;
                self.prepare_renderers(self.spec);
                incoming.map(|pending| self.accept_source_chunk(pending.chunk))
            }
            Err(WarpRenderError::NeedsService) => Some(TrackStep::StateChanged),
            Err(error) => {
                tracing::error!(%error, "outgoing source cannot drain to its clock change");
                self.quantum_failed = true;
                Some(self.fail(TrackFailureKind::Render))
            }
        }
    }

    fn sync_discontinuity(&mut self) -> bool {
        let next = self.source.discontinuity();
        let revision_changed = next.as_ref().map(SourceDiscontinuity::revision)
            != self
                .discontinuity
                .as_ref()
                .map(SourceDiscontinuity::revision);
        if !revision_changed && matches!(self.drain_state, DrainState::Warp) {
            return false;
        }
        let changed = next != self.discontinuity
            && (revision_changed || !matches!(self.drain_state, DrainState::Exhausted));
        let cut_owns =
            next.is_some() && !matches!(self.drain_state, DrainState::Warp | DrainState::Exhausted);
        if changed && (self.pending_input.is_some() || self.staged_frames() > 0 || cut_owns) {
            return false;
        }
        if let Some(discontinuity) = next.as_ref() {
            self.spec = *discontinuity.spec();
        }
        if changed {
            self.lane.clear_input_basis();
        }
        self.discontinuity = next;
        if !changed {
            return false;
        }
        self.discard_staged_input();
        self.reset_renderers();
        self.drain_state = DrainState::Open;
        true
    }
}

impl<T, S> AudioSource for WarpSource<T, S>
where
    T: AudioSource<Chunk = AudioChunk>,
    S: HasPool<f32> + Send + Sync + 'static,
{
    type Chunk = AudioChunk;

    fn discontinuity(&self) -> Option<SourceDiscontinuity> {
        self.discontinuity
    }

    fn finish_segment(&mut self) {
        self.lane.finish_segment();
        self.source.finish_segment();
    }

    fn prepare_deferred(&mut self) -> Option<AudioSpec> {
        if let Some(chunk) = self.retired_input.take() {
            self.source.retire_chunk(chunk);
        }
        let spec = self.source.prepare_deferred();
        self.sync_discontinuity();
        let prepared_spec = if self.pending_input.is_some()
            || self.staged_frames() > 0
            || matches!(self.drain_state, DrainState::Cut)
            || self.clock_change().is_some()
        {
            self.spec
        } else {
            spec.unwrap_or(self.spec)
        };
        self.prepare_renderers(prepared_spec);
        spec.map(|_| prepared_spec)
    }

    fn step_track(&mut self) -> TrackStep<AudioChunk> {
        if let Some(failure) = self.terminal_failure {
            return TrackStep::Failed(failure);
        }
        match self.service_commands(true) {
            Ok(true) => return TrackStep::StateChanged,
            Ok(false) => {}
            Err(error) => return self.fail(error),
        }
        if let Some(step) = self.step_cut() {
            return step;
        }
        if self.sync_discontinuity() {
            return TrackStep::StateChanged;
        }
        if self.quantum_failed {
            return self.fail(TrackFailureKind::Render);
        }

        if let Some(step) = self.step_buffered() {
            return step;
        }
        if !self.warp.accepts_input() {
            return self.fail(TrackFailureKind::Render);
        }

        self.step_source()
    }

    delegate::delegate! {
        to self.source {
            fn commit_source_end(&mut self, source_end: SourceEnd, meta: AudioChunkInfo);
            fn seek(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError>;
            fn seek_for_render(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError>;
            fn set_host_sample_rate(&mut self, rate: NonZeroU32);
            fn host_sample_rate(&self) -> Option<NonZeroU32>;
            fn media_origin(&self) -> Option<Duration>;
            fn visible_origin(&self) -> Option<Duration>;
            fn media_end(&self) -> Option<Duration>;
            fn retire_chunk(&self, chunk: AudioChunk);
            fn finish_deferred(&mut self);
            fn warm_up(&mut self);
            fn native_pcm_basis(&self) -> Option<AudioChunkInfo>;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use kithara_audio::mock::AudioSourceMock;
    use kithara_command::{ChannelConfig, channel};
    use kithara_signal::SourceSpan;
    use kithara_test_utils::{
        bufpool::{TestPools, pools},
        kithara,
    };
    use unimock::{MockFn, Unimock};

    use super::*;

    #[kithara::test]
    #[case::drained(false, false, false, 1.0)]
    #[case::failed_during_the_cut(true, false, false, 1.0)]
    #[case::same_revision_layout(false, true, false, 1.0)]
    #[case::new_layout_pending(false, true, true, 1.0)]
    #[case::non_unity_new_layout_pending(false, true, true, 0.5)]
    fn decoder_discontinuity_drains_the_staged_outgoing_quantum(
        #[case] failed: bool,
        #[case] layout_change: bool,
        #[case] pending_new: bool,
        #[case] speed: f32,
    ) {
        let pools = pools();
        let spec = AudioSpec::stereo(NonZeroU32::new(44_100).expect("sample rate"));
        let next_spec = if layout_change {
            AudioSpec::new(
                kithara_signal::ChannelLayout::try_from(
                    kithara_signal::Speakers::SIDE_LEFT | kithara_signal::Speakers::SIDE_RIGHT,
                )
                .unwrap(),
                spec.sample_rate,
            )
        } else {
            spec
        };
        let next = SourceDiscontinuity::new(u64::from(!layout_change), next_spec);
        let stamp = AudioSourceMock::discontinuity
            .each_call(unimock::matching!())
            .returns(Some(next));
        let decoded = if failed || pending_new {
            Unimock::new(stamp)
        } else {
            Unimock::new((
                stamp,
                AudioSourceMock::step_track
                    .each_call(unimock::matching!())
                    .answers(&|_| TrackStep::Eof),
            ))
        };
        let (_sender, inbox) = channel(ChannelConfig::builder().build());
        let config = kithara_warp::WarpConfig::builder().speed(speed).build();
        let mut source = WarpSource::new(
            decoded,
            kithara_warp::Warp::new((), &config).renderer(spec, pools.clone()),
            spec,
            pools.clone(),
            LaneSetup {
                inbox,
                preload_chunks: NonZeroUsize::MIN,
                declick: crate::consts::DEFAULT_DECLICK,
            },
        );
        source.discontinuity = Some(SourceDiscontinuity::new(0, spec));
        let meta = AudioChunkInfo {
            spec,
            frames: 1_024,
            ..AudioChunkInfo::default()
        };
        source.prepare_renderers(spec);
        source.prepared_frames = Some(source.prepare_quantum(meta, 1_024).expect("quantum").get());
        let mut samples = pools.get::<f32>();
        samples.ensure_len(1_024).expect("staged samples");
        samples.fill(0.25);
        source.render_input = Some(samples);
        source.staged_meta = WarpSource::<Unimock, TestPools>::span_meta(meta, 0, 512);

        if layout_change {
            source.pending_input = Some(PendingInput {
                chunk: AudioChunk::new(
                    AudioChunkInfo {
                        spec: if pending_new { next_spec } else { spec },
                        frame_offset: 512,
                        frames: 512,
                        timestamp: spec.duration_for(512).unwrap(),
                        end_timestamp: spec.duration_for(1024).unwrap(),
                        ..AudioChunkInfo::default()
                    },
                    kithara_test_utils::bufpool::sample_buffer(&pools, &[0.25; 1024]),
                ),
                consumed_frames: 0,
            });
        }
        assert!(!source.sync_discontinuity());
        let TrackStep::Produced(Fetch::Data { data, .. }) = source.step_track() else {
            panic!("the outgoing quantum must be emitted before resetting the decoder geometry");
        };
        assert_eq!(
            data.frames(),
            if layout_change && !pending_new {
                1024
            } else if speed == 1.0 {
                512
            } else {
                1024
            }
        );
        assert_eq!(data.spec(), spec);
        if speed == 1.0 {
            assert!(data.samples.iter().all(|sample| *sample == 0.25));
        } else {
            assert_eq!(data.meta.source_span.unwrap().end(), 512);
        }
        assert_eq!(source.discontinuity.expect("outgoing stamp").revision(), 0);
        assert!(!source.sync_discontinuity());
        if failed {
            source.quantum_failed = true;
            assert!(matches!(
                source.step_track(),
                TrackStep::Failed(TrackFailureKind::Render)
            ));
            assert!(matches!(
                source.step_track(),
                TrackStep::Failed(TrackFailureKind::Render)
            ));
            return;
        }
        let mut adopted = source.step_track();
        for _ in 0..64 {
            if source.discontinuity == Some(next) {
                break;
            }
            match adopted {
                TrackStep::Produced(Fetch::Data { ref data, .. }) => {
                    assert_eq!(data.spec(), spec);
                    assert!(data.meta.source_span.unwrap().end() <= 512);
                }
                TrackStep::StateChanged => {}
                _ => panic!("outgoing Warp tail must drain cleanly"),
            }
            adopted = source.step_track();
        }
        assert_eq!(source.discontinuity, Some(next));
        if pending_new {
            for _ in 0..64 {
                if matches!(adopted, TrackStep::Produced(Fetch::Data { .. })) {
                    break;
                }
                assert!(matches!(adopted, TrackStep::StateChanged));
                adopted = source.step_track();
            }
            let TrackStep::Produced(Fetch::Data { data, .. }) = adopted else {
                panic!("held new-format PCM")
            };
            assert_eq!(data.spec(), next_spec);
            assert_eq!(data.frames(), 512);
            let span = data.meta.source_span.unwrap();
            assert_eq!(span.start(), 512);
            assert_eq!(span.end(), if speed == 1.0 { 1024 } else { 768 });
        } else {
            assert!(matches!(adopted, TrackStep::StateChanged));
        }
        assert_eq!(source.discontinuity, Some(next));
    }

    #[kithara::test]
    #[case::cut(0)]
    #[case::discontinuity(1)]
    #[case::failed_quantum(2)]
    #[case::failed_after_ready(3)]
    fn admission_requires_a_live_basis_after_revision_adoption(#[case] kind: u8) {
        let pools = pools();
        let spec = AudioSpec::stereo(NonZeroU32::new(8_000).expect("rate"));
        let next = SourceDiscontinuity::new(if kind >= 2 { 0 } else { 1 }, spec);
        let decoded = Unimock::new(
            AudioSourceMock::discontinuity
                .each_call(unimock::matching!())
                .returns(Some(next)),
        );
        let (mut sender, inbox) = channel(ChannelConfig::builder().build());
        let config = kithara_warp::WarpConfig::builder().build();
        let mut source = WarpSource::new(
            decoded,
            kithara_warp::Warp::new((), &config).renderer(spec, pools.clone()),
            spec,
            pools.clone(),
            LaneSetup {
                inbox,
                preload_chunks: NonZeroUsize::MIN,
                declick: crate::consts::DEFAULT_DECLICK,
            },
        );
        source.discontinuity = Some(SourceDiscontinuity::new(0, spec));
        source.prepare_renderers(spec);
        source
            .lane
            .observe_input(
                &mut source.warp,
                AudioChunkInfo {
                    spec,
                    frames: 16,
                    ..Default::default()
                },
                None,
            )
            .expect("old basis");
        source.lane.finish_preload();
        if kind == 0 {
            assert!(source.step_cut().is_none());
        } else if kind == 1 {
            source.drain_state = DrainState::Exhausted;
            assert!(source.sync_discontinuity());
        }
        source.prepare_renderers(spec);
        assert!(source.warp.accepts_input());
        if kind == 2 {
            source.quantum_failed = true;
        }
        let (owner, mut votes) = kithara_command::Publication::new(NonZeroUsize::MIN);
        let seq = sender
            .propose(
                LaneFrame {
                    segment: source.cursor().segment,
                    frame: source.cursor().frame + 1000,
                },
                kithara_command::Batch {
                    basis: Vec::new(),
                    commands: vec![crate::LaneCommand::SetSpeed(
                        kithara_sync::SpeedCurve::Constant(2.0),
                    )],
                },
                votes.pop().expect("vote"),
            )
            .expect("proposal");
        if kind == 3 {
            source.service_commands(true).expect("initial admission");
            assert_eq!(owner.state(), kithara_command::PublicationState::Ready);
            source.quantum_failed = true;
        }
        source
            .service_commands(true)
            .expect("refuse without an execution failure");
        assert_eq!(
            owner.state(),
            kithara_command::PublicationState::Aborted,
            "missing basis or failed quantum cannot vote ready"
        );
        assert_eq!(
            sender.receipts().next().expect("refusal receipt").seq(),
            seq
        );
        if kind < 2 {
            source
                .lane
                .observe_input(
                    &mut source.warp,
                    AudioChunkInfo {
                        spec,
                        source_revision: 1,
                        frames: 16,
                        ..Default::default()
                    },
                    None,
                )
                .expect("fresh revision supplies its first basis");
        }
    }

    #[kithara::test]
    fn natural_eof_uses_the_same_drain_path_under_repeated_maintenance() {
        let render = |natural| {
            let pools = pools();
            let spec = AudioSpec::stereo(NonZeroU32::new(8_000).expect("rate"));
            let mut pcm = pools.get::<f32>();
            pcm.ensure_len(4096 * 2).expect("decoded source");
            pcm.fill(0.25);
            let decoded = crate::mock::ScriptedSource::new([
                TrackStep::Produced(Fetch::data(AudioChunk::new(
                    AudioChunkInfo {
                        spec,
                        frames: 4096,
                        source_span: SourceSpan::new(0, 4096, spec.sample_rate, 4096),
                        ..Default::default()
                    },
                    pcm,
                ))),
                if natural {
                    TrackStep::Produced(Fetch::NaturalEof)
                } else {
                    TrackStep::Eof
                },
            ]);
            let (_sender, inbox) = channel(ChannelConfig::builder().build());
            let config = kithara_warp::WarpConfig::builder()
                .speed(0.6)
                .controls(
                    kithara_warp::WarpControls::builder()
                        .pitch(kithara_warp::Pitch::HELD)
                        .build(),
                )
                .render_quantum_frames(NonZeroUsize::new(512).expect("quantum"))
                .build();
            let mut source = WarpSource::new(
                decoded,
                kithara_warp::Warp::new((), &config).renderer(spec, pools.clone()),
                spec,
                pools.clone(),
                LaneSetup {
                    inbox,
                    preload_chunks: NonZeroUsize::MIN,
                    declick: crate::consts::DEFAULT_DECLICK,
                },
            );
            let mut output = Vec::new();
            for _ in 0..128 {
                source.prepare_deferred();
                source.prepare_deferred();
                match source.step_track() {
                    TrackStep::Produced(Fetch::Data { data, .. }) => {
                        output.extend_from_slice(&data.samples);
                    }
                    TrackStep::StateChanged => {}
                    TrackStep::Eof => {
                        assert!(matches!(source.drain_state, DrainState::Exhausted));
                        return output;
                    }
                    _ => panic!("source did not drain normally"),
                }
            }
            panic!("finite source must drain");
        };
        let explicit = render(false);
        assert!(!explicit.is_empty());
        assert_eq!(render(true), explicit);
    }

    #[kithara::test]
    fn sliced_resumed_meta_keeps_the_decoded_frame_coordinate() {
        let decoded_rate = NonZeroU32::new(48_000).expect("decoded sample rate");
        let source_rate = NonZeroU32::new(44_100).expect("source sample rate");
        let original = AudioChunkInfo {
            spec: AudioSpec::stereo(decoded_rate),
            frame_offset: 48_000,
            frames: 48_000,
            source_span: SourceSpan::new(44_100, 88_200, source_rate, 48_000),
            ..AudioChunkInfo::default()
        };
        let sliced = WarpSource::<Unimock, TestPools>::span_meta(original, 480, 480)
            .expect("the decoded range lies inside the source span");
        assert_eq!(sliced.frame_offset, 48_480);
        assert_eq!(sliced.timestamp, Duration::from_millis(1010));
        assert_eq!(sliced.end_timestamp, Duration::from_millis(1020));
        assert_eq!(sliced.source_span.expect("source mapping").start(), 44_541);
    }

    #[kithara::test]
    fn metadata_slice_keeps_the_held_sample_pointer() {
        let pools = pools();
        let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("rate"));
        let samples = kithara_test_utils::bufpool::sample_buffer(&pools, &[0.25; 16]);
        let pointer = samples.as_ptr();
        let chunk = AudioChunk::new(
            AudioChunkInfo {
                spec,
                frames: 8,
                source_span: SourceSpan::new(0, 8, spec.sample_rate, 8),
                source_revision: 3,
                ..AudioChunkInfo::default()
            },
            samples,
        );
        let held = crate::source::resolve_held_source_range(
            &chunk,
            chunk.meta.segment,
            chunk.meta.source_revision,
            2..6,
        )
        .expect("ordinary source range");
        let sliced = WarpSource::<Unimock, TestPools>::span_meta(chunk.meta, held.offset, held.count)
            .expect("metadata slice");
        assert_eq!((held.offset, held.count), (2, 4));
        assert_eq!(sliced.frames, 4);
        assert_eq!(chunk.samples.as_ptr(), pointer);
        assert_eq!(&chunk.samples[..], &[0.25; 16]);
    }
}
