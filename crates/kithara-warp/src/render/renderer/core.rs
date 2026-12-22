use std::num::{NonZeroU32, NonZeroU128, NonZeroUsize};

use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, FrameCount, SourceSpan};
use kithara_stretch::{
    BackendCapabilities, ElasticBackendConfig, ElasticEngine, ElasticError, StretchKind,
};
use kithara_sync::SpeedCurve;
use kithara_test_macros as kithara;
use num_traits::AsPrimitive;
use tracing::warn;

use super::{
    super::trajectory::{Fraction, Trajectory},
    target::PreparedTarget,
};
use crate::{Pitch, Semitones, WarpConfig, WarpControlsChange, WarpRenderError};

/// The speed a renderer renders at and the revision that set it.
#[derive(Clone, Copy, Debug)]
pub(in crate::render) struct RateTarget {
    speed: f32,
    revision: u64,
}

impl RateTarget {
    fn new(speed: f32, revision: u64) -> Self {
        Self {
            speed: speed.max(kithara_sync::MIN_SPEED),
            revision,
        }
    }

    pub(in crate::render) const fn revision(self) -> u64 {
        self.revision
    }

    pub(in crate::render) const fn speed(self) -> f32 {
        self.speed
    }
}

impl Pitch {
    fn honoured_by(self, kind: StretchKind) -> Self {
        if kind.capabilities().contains(BackendCapabilities::KEYLOCK) {
            self
        } else {
            Self::default()
        }
    }

    fn pitch_engine(self) -> bool {
        self.keylock() || self.shift() != Semitones::DEFAULT
    }
}

#[derive(Clone, Copy, PartialEq)]
struct PitchLayout {
    cascade: Option<(usize, usize)>,
    native: bool,
    keylocked_unity: bool,
    passthrough: bool,
}

/// Source phase an outgoing source left past its physical end when its
/// decoder changed the source clock.
#[derive(Clone, Copy)]
pub(in crate::render) struct CarriedPhase {
    /// Outgoing source frames from the physical end to the next output start.
    pub(in crate::render) residual: Fraction,
    /// Decoded sample rate of the outgoing source.
    pub(in crate::render) rate: NonZeroU32,
    /// Decoder revision whose first window starts at this phase.
    pub(in crate::render) revision: u64,
}

#[derive(Clone, Copy)]
pub(in crate::render) struct PreparedQuantum {
    pub(in crate::render) source_span: SourceSpan,
    pub(in crate::render) rate: RateTarget,
    pub(in crate::render) speed: f32,
    pub(in crate::render) source_start: u64,
    pub(in crate::render) active_frames: usize,
    pub(in crate::render) frames: usize,
}

/// Source-timeline exact-span time-stretch driven by its render lane.
/// Unity speed is a byte-identical passthrough.
#[non_exhaustive]
pub struct WarpRenderer<S> {
    pub(in crate::render) terminal_error: Option<ElasticError>,
    pub(in crate::render) trajectory: Trajectory,
    pub(in crate::render) mapped_render: bool,
    pub(in crate::render) terminal_source_end: Option<u64>,
    /// Phase the next source window starts from after a source clock change.
    pub(in crate::render) carried_phase: Option<CarriedPhase>,
    pub(in crate::render) projection: Option<super::projected::Projection>,
    pub(in crate::render) spec: AudioSpec,
    pub(in crate::render) backends: ElasticBackendConfig,
    /// Maximum source frames admitted to one elastic render operation.
    pub(in crate::render) source_block_frames: NonZeroUsize,
    /// Latency-sized pooled output discarded while priming an inactive engine.
    pub(in crate::render) activation_scratch: Option<SampleBuffer>,
    /// Speed the last [`Self::set_speed`] set, with the revision stamped on
    /// every chunk rendered toward it.
    pub(in crate::render) rate: RateTarget,
    /// Consumed input retained until the scheduler shell can resize or recycle
    /// it outside the checked render core.
    pub(in crate::render) deferred_scratch: Option<SampleBuffer>,
    pub(in crate::render) engine: Option<Box<dyn ElasticEngine>>,
    /// Most recent input meta, carried onto each output chunk.
    pub(in crate::render) last_input_meta: Option<AudioChunkInfo>,
    /// Exact source coordinate at which the current output scratch begins.
    pub(in crate::render) output_start_meta: Option<AudioChunkInfo>,
    /// Storage for unity samples queued behind a draining tail.
    /// Capacity is reserved from the injected pool before the render loop.
    pub(in crate::render) pending_source: Option<SampleBuffer>,
    /// Unity chunk retained while the active backend drains its tail.
    /// Its samples occupy `pending_source` without a copy.
    pub(in crate::render) pending_unity_meta: Option<AudioChunkInfo>,
    /// Source span and live speed selected by the scheduler for the next render.
    pub(in crate::render) prepared_quantum: Option<PreparedQuantum>,
    /// Maximum output frames between samples of live temporal controls.
    pub(in crate::render) render_quantum_frames: Option<NonZeroUsize>,
    /// Exact decoded-source boundary represented by the latest emitted chunk.
    pub(in crate::render) rendered_source_end: Option<(u64, NonZeroU32)>,
    pub(in crate::render) residency: Option<super::residency::SourceResidency>,
    /// Engine displaced by a checked render failure. The scheduler shell
    /// drops it from `prepare`, outside `produce_tick_rt`.
    pub(in crate::render) retired_engine: Option<Box<dyn ElasticEngine>>,
    /// Interleaved output scratch prepared by the scheduler shell. A produced
    /// chunk takes this buffer; the consumed input becomes its replacement.
    pub(in crate::render) scratch: Option<SampleBuffer>,
    pub(in crate::render) pools: PoolRegion<S>,
    /// Engine kind prepared by the scheduler shell.
    pub(in crate::render) current_kind: StretchKind,
    /// Pitch the lane last asked for.
    pub(in crate::render) requested_pitch: Pitch,
    /// Whether previous input ran through the backend. Drives a clean backend
    /// reset when the renderer returns to unity passthrough.
    pub(in crate::render) active: bool,
    pub(in crate::render) backend_transition_pending: bool,
    /// The audible side retires on the next prepare and the engine re-primes.
    pub(in crate::render) reprime_pending: bool,
    /// Retired stateless law sampled from the residency on the next mapped render.
    pub(in crate::render) stateless_tail_owed: Option<Trajectory>,
    /// Retired control metadata awaiting scheduler-side destruction.
    pub(in crate::render) deferred_trajectory: Option<Trajectory>,
    /// Speed the law holds up to a step taken ahead of its lane frame.
    pub(in crate::render) speed_ahead: Option<f32>,
    pub(in crate::render) current_pitch_engine: bool,
    /// One scheduler-shell rebuild requested for a re-prime or after a checked
    /// engine failure. The intent is consumed even when preparation fails.
    pub(in crate::render) rebuild_pending: bool,
    /// Reset requested by seek or a return to unity passthrough. The scheduler
    /// shell runs it outside the checked render core.
    pub(in crate::render) reset_pending: bool,
    /// Last pitch factor pushed to the backend; avoids redundant updates.
    pub(in crate::render) applied_pitch: f64,
}

impl<S> WarpRenderer<S>
where
    S: HasPool<f32>,
{
    pub(in crate::render) const MAX_OUTPUT_FRAMES: usize = 163_840;

    /// Build the slot at the source `spec` from the construction values of `config`.
    pub(crate) fn new(config: &WarpConfig, spec: AudioSpec, pools: PoolRegion<S>) -> Self {
        let requested_pitch = config.controls().pitch();
        let (current_kind, current_pitch_engine) =
            Self::stretch_for(config.backend(), requested_pitch);
        let speed = config.speed();
        let target = Self::prepare_target(config, spec, &pools, PreparedTarget::default(), true)
            .unwrap_or_else(|error| {
                warn!(%current_kind, %error, "time-stretch engine preparation failed");
                PreparedTarget::default()
            });
        Self {
            terminal_error: None,
            trajectory: Trajectory::new(speed),
            mapped_render: false,
            terminal_source_end: None,
            carried_phase: None,
            projection: target.projection,
            residency: target.residency,
            backends: config.backends(),
            engine: target.engine,
            retired_engine: None,
            current_kind,
            current_pitch_engine,
            requested_pitch,
            backend_transition_pending: false,
            reprime_pending: false,
            stateless_tail_owed: None,
            deferred_trajectory: None,
            speed_ahead: None,
            pools,
            spec,
            source_block_frames: config.source_block_frames(),
            render_quantum_frames: config.render_quantum_frames(),
            prepared_quantum: None,
            applied_pitch: f64::NAN,
            rate: RateTarget::new(speed, 0),
            active: false,
            pending_source: target.pending_source,
            pending_unity_meta: None,
            rendered_source_end: None,
            reset_pending: false,
            rebuild_pending: false,
            last_input_meta: None,
            output_start_meta: None,
            scratch: target.scratch,
            activation_scratch: target.activation_scratch,
            deferred_scratch: None,
        }
    }
}

impl<S: HasPool<f32>> WarpRenderer<S> {
    /// Whether the renderer can accept another source chunk without dropping it.
    #[must_use]
    pub fn accepts_input(&self) -> bool {
        self.terminal_error.is_none()
            && !self.transition_pending()
            && (self.unity_passthrough(self.rate.speed())
                || (self.engine.is_some()
                    && self.pending_source.is_some()
                    && self.scratch.is_some()))
    }

    /// Push each distinct pitch to the backend without rounding curve steps.
    pub(in crate::render) fn apply_pitch(&mut self, pitch: f64) -> Result<(), ElasticError> {
        if pitch.to_bits() == self.applied_pitch.to_bits() {
            return Ok(());
        }
        let engine = self
            .engine
            .as_mut()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?;
        engine.set_pitch(pitch)?;
        self.applied_pitch = pitch;
        Ok(())
    }

    pub(in crate::render) fn clear_pending_source(&mut self) {
        if let Some(source) = self.pending_source.as_mut() {
            source.clear();
        }
        self.pending_unity_meta = None;
    }

    pub(in crate::render) fn clear_render_state(&mut self) {
        if let Some(residency) = self.residency.as_mut() {
            residency.clear();
        }
        if let Some(scratch) = self.scratch.as_mut() {
            scratch.clear();
        }
        if let Some(scratch) = self.activation_scratch.as_mut() {
            scratch.clear();
        }
        self.clear_pending_source();
        self.clear_projection_cache();
        self.last_input_meta = None;
        self.output_start_meta = None;
        self.applied_pitch = f64::NAN;
        self.prepared_quantum = None;
        self.rendered_source_end = None;
        self.active = false;
        self.reprime_pending = false;
        self.trajectory.reset();
        self.mapped_render = false;
        self.terminal_source_end = None;
        if let Some(retired) = self.stateless_tail_owed.take() {
            debug_assert!(self.deferred_trajectory.is_none());
            self.deferred_trajectory = Some(retired);
        }
    }

    pub(in crate::render) fn defer_scratch(&mut self, replacement: Option<SampleBuffer>) {
        if let Some(replacement) = replacement {
            debug_assert!(self.deferred_scratch.is_none());
            self.deferred_scratch = Some(replacement);
        }
    }

    /// Output latency of the installed engine, or zero for unity passthrough.
    ///
    /// Returns zero when no engine is installed. During a transition this is
    /// the outgoing engine's latency; use [`Self::prepare_engine_latency`] for
    /// the requested engine's after-state.
    #[must_use]
    pub fn engine_latency(&self) -> FrameCount {
        if self.keylocked_unity() {
            return FrameCount::new(0);
        }
        FrameCount::new(self.engine.as_ref().map_or(0, |engine| {
            let stages = self
                .projection
                .as_ref()
                .map_or(1, |projection| projection.stages);
            engine
                .capabilities()
                .latency()
                .second()
                .saturating_mul(stages)
        }))
    }

    /// Whether the next quantum would engage an engine other than the one
    /// the lane asks for, so the scheduler shell must prepare that one first.
    pub(in crate::render) fn engine_outdated(&self) -> bool {
        !self.active
            && (!self.requires_staging() || !self.unity_passthrough(self.rate.speed()))
            && self.stretch_target() != (self.current_kind, self.current_pitch_engine)
    }

    /// Prepare the requested engine and report its output latency.
    ///
    /// Installs the target without advancing the rendered source frontier.
    /// A native-to-unity retirement waits for source-window preparation so
    /// unrendered controls can still replace it without discarding live state.
    ///
    /// # Errors
    /// Returns [`WarpRenderError::NeedsService`] if before queued unity
    /// output must be consumed before applying the next batch, or the engine's
    /// admission error if preparation fails.
    pub fn prepare_engine_latency(
        &mut self,
        spec: AudioSpec,
    ) -> Result<FrameCount, WarpRenderError> {
        if self.terminal_error.is_some() {
            return Err(WarpRenderError::Terminated);
        }
        self.prepare(spec);
        if self.pending_unity_meta.is_some() {
            return Err(WarpRenderError::NeedsService);
        }
        if self.unity_retirement_pending() {
            self.reprime_pending = false;
            return Ok(FrameCount::new(0));
        }
        if self.reprime_pending || self.backend_transition_pending {
            self.retire_for_reprime()?;
            self.prepare(spec);
        }
        if self.transition_pending()
            || self.stretch_target() != (self.current_kind, self.current_pitch_engine)
        {
            return Err(WarpRenderError::NeedsService);
        }
        if self.engine.is_none() {
            return Err(ElasticError::EnginePreparation("engine is unavailable").into());
        }
        if !self.active && self.projection.is_some() {
            let stages = self.projection_stages()?;
            if let Some(projection) = self.projection.as_mut() {
                projection.stages = stages;
            }
        }
        Ok(self.engine_latency())
    }

    /// Returns the current trajectory entry in the input's published source clock.
    #[must_use]
    pub fn published_source_entry(&self, meta: AudioChunkInfo) -> Option<(u128, NonZeroU128)> {
        let basis = meta.source_geometry()?;
        let span = self
            .trajectory
            .unity_span(meta.frame_offset, meta.spec.sample_rate, 1)
            .ok()?;
        basis
            .map_output_span(meta.frame_offset, span)?
            .source_ratio_at(0)
    }

    /// Reanchors physical render phase after applying any source discontinuity.
    ///
    /// # Errors
    /// Returns an error when the retained trajectory cannot represent the phase.
    pub fn reanchor_source(
        &mut self,
        meta: AudioChunkInfo,
        position: (u128, NonZeroU128),
    ) -> Result<(), WarpRenderError> {
        self.carried_phase = None;
        self.rebase_source(meta);
        self.trajectory
            .reanchor(meta.frame_offset, meta.spec.sample_rate, position)?;
        Ok(())
    }

    /// Resets when the held source ends elsewhere than `meta` starts; returns whether it did.
    pub(in crate::render) fn rebase_source(&mut self, meta: AudioChunkInfo) -> bool {
        let gap = self
            .residency
            .as_ref()
            .is_some_and(|resident| resident.end.is_some_and(|end| end != meta.frame_offset));
        if gap {
            self.reset();
        }
        gap
    }

    /// Reports the rate a rendered chunk applied, measured from its source
    /// mapping when it has one.
    pub(in crate::render) fn report_rate_render(&self, output: &AudioChunk, applied_rate: f32) {
        let applied_rate: f32 = if let Some(span) = output.meta.source_span {
            let rate = span
                .source_ratio_at(0)
                .zip(span.source_ratio_at(span.output_frames()))
                .and_then(|(start, end)| {
                    Fraction {
                        numerator: end.0,
                        denominator: end.1,
                    }
                    .sub(Fraction {
                        numerator: start.0,
                        denominator: start.1,
                    })
                })
                .and_then(Fraction::as_f64);
            let Some(rate) = rate else {
                warn!("rendered source mapping rate is unrepresentable");
                return;
            };
            let frames: f64 = span.output_frames().as_();
            (rate / frames).as_()
        } else {
            applied_rate
        };
        kithara::probe_event!(
            rate_smoothed,
            frames = output.frames(),
            multiplier_bits = self.rate.speed().to_bits()
        );
        kithara::probe_event!(
            rate_applied,
            request_revision = output.meta.render_revision,
            applied_rate_bits = applied_rate.to_bits()
        );
    }

    pub(in crate::render) fn unity_retirement_pending(&self) -> bool {
        self.active
            && !self.trajectory.requires_quanta()
            && self.mapped_render
            && self.current_pitch_engine
            && self.keylocked_unity()
            && self.stretch_target() == (self.current_kind, self.current_pitch_engine)
            && !self.backend_transition_pending
            && !self.reset_pending
            && !self.rebuild_pending
    }
}

impl<S: HasPool<f32>> WarpRenderer<S> {
    /// Applies renderer controls from the next prepared quantum. A change of engine retires the running one's tail
    /// into a crossfade and the new engine re-primes from the source history on
    /// this frame.
    pub fn apply(&mut self, change: WarpControlsChange) {
        match change {
            WarpControlsChange::Pitch(pitch) => self.set_pitch(pitch),
        }
    }

    /// Cached native output and active backend latency, excluding numeric planning.
    ///
    /// # Errors
    /// Returns an error when the committed output bound is not representable.
    fn committed_output_frontier(&self) -> Result<FrameCount, WarpRenderError> {
        self.output_frontier(0)
    }

    /// Releases an unrendered numeric window so a changed boundary can be planned
    /// again. Decoded input, the active law, and backend output remain retained.
    pub fn discard_quantum(&mut self) {
        self.prepared_quantum = None;
    }

    pub(in crate::render) fn keylocked_unity(&self) -> bool {
        self.current_pitch_engine
            && self.pitch_controls().shift() == Semitones::DEFAULT
            && self.trajectory.constant_unity()
    }

    pub(in crate::render) fn map_output(
        &mut self,
        output: &mut AudioChunk,
    ) -> Result<(), ElasticError> {
        let span = output
            .meta
            .source_span
            .ok_or(ElasticError::EnginePreparation(
                "rendered output has no exact source mapping",
            ))?
            .with_render_revision(output.meta.render_revision)
            .with_mapping_revision(output.meta.mapping_revision);
        let published = if let Some(input) = self.last_input_meta
            && let Some(basis) = input.source_span
        {
            basis.map_output_span(input.frame_offset, span).ok_or(
                ElasticError::EnginePreparation("input source geometry cannot map rendered PCM"),
            )?
        } else {
            span
        };
        output.meta.frame_offset = published.start();
        output.meta.timestamp = published
            .position_at(0)
            .ok_or(ElasticError::SampleCountOverflow)?;
        output.meta.end_timestamp = published
            .position_at(published.output_frames())
            .ok_or(ElasticError::SampleCountOverflow)?;
        output.meta.source_span = Some(published);
        self.record_mapping(span)
    }

    fn mapped_unity(&self) -> bool {
        self.mapped_render && self.keylocked_unity()
    }

    pub(in crate::render) fn meta_at_frame(
        meta: AudioChunkInfo,
        frame_offset: u64,
    ) -> Result<AudioChunkInfo, ElasticError> {
        let mut start = meta;
        let delta = frame_offset.abs_diff(meta.frame_offset);
        let span = meta
            .spec
            .duration_for(delta)
            .unwrap_or(Duration::from_nanos(u64::MAX));
        start.frame_offset = frame_offset;
        start.timestamp = if frame_offset < meta.frame_offset {
            meta.timestamp.saturating_sub(span)
        } else {
            meta.timestamp.saturating_add(span)
        };
        if let Some(basis) = meta.source_span {
            let basis = basis.rebase_output(meta.frame_offset, frame_offset).ok_or(
                ElasticError::EnginePreparation("input source geometry cannot be rebased"),
            )?;
            start.timestamp = basis
                .position_at(0)
                .ok_or(ElasticError::SampleCountOverflow)?;
            start.end_timestamp = basis
                .position_at(basis.output_frames())
                .ok_or(ElasticError::SampleCountOverflow)?;
            start.source_span = Some(basis);
        }
        if delta > 0 {
            start.source_byte_offset = None;
            start.source_bytes = 0;
        }
        Ok(start)
    }

    fn output_frontier(&self, frames: usize) -> Result<FrameCount, WarpRenderError> {
        let cached = self
            .projection
            .as_ref()
            .filter(|projection| projection.has_cached_output())
            .map_or(Ok(0), |projection| self.native_cached_frames(projection))?;
        let latency = if self.active && self.current_pitch_engine {
            self.engine_latency().get()
        } else {
            0
        };
        let Some(engine) = self.engine.as_ref() else {
            let retained = frames
                .max(cached)
                .checked_add(latency)
                .ok_or(WarpRenderError::InvalidSourceGeometry)?;
            return Ok(FrameCount::new(retained));
        };
        let capabilities = engine.capabilities();
        let Some((_, maximum)) =
            self.native_projection_rates(capabilities, self.pitch_controls().keylock())?
        else {
            let bound = if self.current_pitch_engine && !self.keylocked_unity() && frames > cached {
                let (_, stretch_stages) = self.projection_cascade(capabilities)?;
                let packet = 1_usize << stretch_stages;
                cached
                    .checked_add(
                        (frames - cached)
                            .div_ceil(packet)
                            .checked_mul(packet)
                            .ok_or(WarpRenderError::InvalidSourceGeometry)?,
                    )
                    .ok_or(WarpRenderError::InvalidSourceGeometry)?
            } else {
                frames.max(cached)
            };
            return Ok(FrameCount::new(
                bound
                    .checked_add(latency)
                    .ok_or(WarpRenderError::InvalidSourceGeometry)?,
            ));
        };
        let bound = if frames > cached {
            frames
                .checked_add(
                    self.native_projection_packet(maximum, capabilities)?
                        .saturating_sub(1),
                )
                .ok_or(WarpRenderError::InvalidSourceGeometry)?
        } else {
            cached
        };
        Ok(FrameCount::new(
            bound
                .checked_add(latency)
                .ok_or(WarpRenderError::InvalidSourceGeometry)?,
        ))
    }

    /// The pitch controls the lane last asked for, as the built backend
    /// honours them.
    pub(in crate::render) fn pitch_controls(&self) -> Pitch {
        self.requested_pitch.honoured_by(self.current_kind)
    }

    fn pitch_layout(&self) -> PitchLayout {
        let cascade = self.engine.as_ref().map_or_else(
            || self.projection_stages().ok().map(|stages| (stages, 0)),
            |engine| self.projection_cascade(engine.capabilities()).ok(),
        );
        PitchLayout {
            cascade,
            native: self.engine.as_ref().is_some_and(|engine| {
                matches!(
                    self.native_projection_rates(
                        engine.capabilities(),
                        self.pitch_controls().keylock()
                    ),
                    Ok(Some(_))
                )
            }),
            keylocked_unity: self.keylocked_unity(),
            passthrough: self.unity_passthrough(self.rate.speed()),
        }
    }

    /// Output frames protected by cached PCM or the next prepared quantum,
    /// including backend latency and the native packet beyond its emitted slice.
    ///
    /// # Errors
    /// Returns an error when the prepared output bound is not representable.
    pub fn prepared_output_frontier(&self) -> Result<FrameCount, WarpRenderError> {
        let frames = self
            .prepared_quantum
            .map_or(Ok(0), |quantum| {
                usize::try_from(quantum.source_span.output_frames())
            })
            .map_err(|_| WarpRenderError::InvalidSourceGeometry)?;
        self.output_frontier(frames)
    }

    pub(in crate::render) fn record_mapping(
        &mut self,
        span: SourceSpan,
    ) -> Result<(), ElasticError> {
        self.residency
            .as_mut()
            .ok_or(ElasticError::PoolCapacity)?
            .remember_mapping(span)?;
        self.trajectory.advance(span)?;
        self.rendered_source_end = Some((span.end(), span.sample_rate()));
        self.rate = RateTarget::new(self.trajectory.speed()?, self.rate.revision());
        Ok(())
    }

    pub(in crate::render) fn record_rendered_source_end(&mut self, meta: AudioChunkInfo) {
        self.rendered_source_end = Some((
            meta.frame_offset.saturating_add(u64::from(meta.frames)),
            meta.spec.sample_rate,
        ));
    }

    /// Revision of the current speed law stamped on produced output.
    #[must_use]
    pub const fn render_revision(&self) -> u64 {
        self.rate.revision()
    }

    /// Exact decoded-source boundary represented by the latest emitted samples.
    #[must_use]
    pub const fn rendered_source_end(&self) -> Option<(u64, NonZeroU32)> {
        self.rendered_source_end
    }

    fn reprimes(&self, leaves_unity: bool, speed: f32) -> bool {
        (self.active || leaves_unity)
            && (self.mapped_render || !self.unity_passthrough(speed))
            && self
                .stretch_target()
                .0
                .capabilities()
                .contains(BackendCapabilities::RATE)
            && self
                .engine
                .as_ref()
                .is_some_and(|engine| engine.capabilities().latency().first() > 0)
    }

    /// Whether the applied backend changes rate and needs worker staging.
    #[must_use]
    pub const fn requires_staging(&self) -> bool {
        self.current_kind
            .capabilities()
            .contains(BackendCapabilities::RATE)
    }

    /// Retires the audible side on this frame when the requested engine
    /// differs from the current one, and drops a quantum prepared before.
    pub(super) fn retarget_engine(&mut self) {
        let target = self.stretch_target();
        let changed = target != (self.current_kind, self.current_pitch_engine);
        let retire = changed && (self.active || self.mapped_render);
        if target.0.capabilities().contains(BackendCapabilities::RATE) {
            self.reprime_pending |= retire;
        } else {
            self.reprime_pending = false;
            self.backend_transition_pending |= retire;
        }
        self.prepared_quantum = None;
    }

    fn retarget_pitch(&mut self, layout: PitchLayout) {
        self.retarget_engine();
        if self.pitch_layout() != layout {
            let leaves_unity =
                self.mapped_render && layout.keylocked_unity && !self.keylocked_unity();
            self.reprime_pending |= self.reprimes(leaves_unity, self.rate.speed());
        }
    }

    pub(in crate::render) fn retire_engine(&mut self) {
        debug_assert!(self.retired_engine.is_none());
        self.retired_engine = self.engine.take();
        self.rebuild_pending = true;
    }

    fn set_pitch(&mut self, pitch: Pitch) {
        let layout = self.pitch_layout();
        self.requested_pitch = pitch;
        self.retarget_pitch(layout);
    }

    /// Render from the next prepared quantum on at the speed `curve` holds,
    /// stamping `revision` on every chunk rendered toward it. A quantum
    /// prepared before is dropped, so the next one is planned at this speed.
    /// Replaces the remaining curve at the next output frame, preserving phase.
    ///
    /// # Errors
    /// Rejects nonfinite or unsupported speeds, unordered steps, and mappings
    /// that exceed the checked rational representation. Rejection changes no state.
    pub fn set_speed(&mut self, curve: SpeedCurve, revision: u64) -> Result<(), WarpRenderError> {
        let was_unity = self.mapped_unity();
        let mut trajectory = self.trajectory.clone();
        let target = RateTarget::new(trajectory.replace(curve)?, revision);
        let continues_native = self.can_continue_native(&trajectory)?;
        if was_unity && !self.active && !trajectory.constant_unity() {
            self.stateless_tail_owed
                .get_or_insert_with(|| self.trajectory.clone());
        }
        self.trajectory = trajectory;
        self.speed_ahead = None;
        let leaves_unity = was_unity && !self.keylocked_unity();
        let needs_reprime = self.reprimes(leaves_unity, target.speed());
        self.reprime_pending = !continues_native && (self.reprime_pending || needs_reprime);
        self.rate = target;
        self.prepared_quantum = None;
        Ok(())
    }

    /// The engine `kind` asks for under `controls`: one that shifts pitch
    /// apart from speed wherever `kind` honours them.
    pub(super) fn stretch_for(kind: StretchKind, controls: Pitch) -> (StretchKind, bool) {
        (kind, controls.honoured_by(kind).pitch_engine())
    }

    /// The engine the lane last asked for on the built backend.
    pub(in crate::render) fn stretch_target(&self) -> (StretchKind, bool) {
        Self::stretch_for(self.current_kind, self.requested_pitch)
    }

    /// Pitch factor for source advancing `speed` frames per output frame.
    pub(in crate::render) fn target_pitch(&self, speed: f64) -> f64 {
        self.pitch_controls().factor(speed)
    }

    /// Whether a live active-to-unity transition still owns queued samples.
    #[must_use]
    pub const fn transition_pending(&self) -> bool {
        self.pending_unity_meta.is_some() || self.backend_transition_pending || self.reprime_pending
    }

    pub(in crate::render) fn unity_passthrough(&self, speed: f32) -> bool {
        !self.requires_staging()
            || (self.pitch_controls().shift() == Semitones::DEFAULT
                && self.trajectory.passthrough_speed(speed))
    }

    /// Validates replacement at a future output boundary without changing the
    /// current law, prepared quantum, or native cache. The caller protects that
    /// boundary and keeps the source basis and intervening controls unchanged.
    ///
    /// # Errors
    /// Rejects a protected output prefix or an invalid numeric law.
    pub fn validate_speed_at(&self, curve: &SpeedCurve, lead: u64) -> Result<(), WarpRenderError> {
        if self.terminal_error.is_some() {
            return Err(WarpRenderError::Terminated);
        }
        if lead
            < u64::try_from(self.committed_output_frontier()?.get())
                .map_err(|_| WarpRenderError::InvalidSourceGeometry)?
        {
            return Err(WarpRenderError::OutstandingQuantum);
        }
        let mut trajectory = self.trajectory.clone();
        let start = self.rendered_source_end.map_or(0, |(frame, _)| frame);
        trajectory.advance_by(start, self.spec.sample_rate, lead)?;
        trajectory.replace(curve.clone())?;
        Ok(())
    }

    /// Returns the law to its speed before an early lookahead step. The batch
    /// carrying that step applies it at its lane frame.
    pub(super) fn withdraw_speed_ahead(&mut self) {
        if let Some(held) = self.speed_ahead.take() {
            self.trajectory = Trajectory::new(held);
            self.rate = RateTarget::new(held, self.rate.revision());
        }
    }
}
