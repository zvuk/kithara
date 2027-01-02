use std::{
    collections::VecDeque,
    num::{NonZeroU128, NonZeroUsize},
};

use kithara_bufpool::{HasPool, PoolRegion, PooledVec, VecKey};
use kithara_dsp::StatefulSample;
use kithara_resampler::glide::GlideSample;
use kithara_signal::{
    AudioChunkInfo, AudioSpec, Chunk, Sample, SamplePolicy, SampleRepr, SampleSlice,
};
use kithara_stretch::{
    ElasticBackendConfig, ElasticCapabilities, ElasticConfig, ElasticDrain, ElasticEngine,
    ElasticError, ElasticPrecisionPolicy, ElasticRequest, ElasticSample, StretchKind,
};
use num_traits::ToPrimitive;

use super::source_sample::{source_frame_typed, split_position};
use crate::{Pitch, Semitones, WarpConfig, build_engine_for};

/// Bounded multi-page window of typed PCM chunks for identity, reverse, and varispeed reads.
///
/// Reuses caller-owned [`Chunk`] pages directly without flattening or converting an entire
/// track into another sample representation.
#[non_exhaustive]
pub struct TypedSourceWindow<T: SampleRepr, P: SamplePolicy<T> = <T as SampleRepr>::DefaultPolicy> {
    pages: VecDeque<Chunk<T, P>>,
    spec: AudioSpec,
    origin: Option<u64>,
    end: Option<u64>,
}

impl<T: SampleRepr, P: SamplePolicy<T>> TypedSourceWindow<T, P> {
    /// Creates an empty typed source window for `spec`.
    #[must_use]
    pub const fn new(spec: AudioSpec) -> Self {
        Self {
            pages: VecDeque::new(),
            spec,
            origin: None,
            end: None,
        }
    }

    /// Removes all resident pages and resets origin and end frontiers.
    pub fn clear(&mut self) {
        self.pages.clear();
        self.origin = None;
        self.end = None;
    }

    /// Returns the exclusive end source frame of the resident window, if any.
    #[must_use]
    pub const fn end(&self) -> Option<u64> {
        self.end
    }

    /// Borrows one whole interleaved frame at `frame` without copying or conversion.
    ///
    /// # Errors
    /// Returns [`ElasticError::SourceHistoryLost`] when `frame` precedes the resident window,
    /// or [`ElasticError::EnginePreparation`] when `frame` is not resident.
    pub fn frame_slice(&self, frame: i64) -> Result<SampleSlice<'_, T, P>, ElasticError> {
        let origin = self.origin.ok_or(ElasticError::EmptySource)?;
        let origin_i64 = i64::try_from(origin).map_err(|_| ElasticError::SampleCountOverflow)?;
        if frame < origin_i64 {
            return Err(ElasticError::SourceHistoryLost {
                requested: frame,
                resident: origin_i64,
            });
        }
        let target = u64::try_from(frame).map_err(|_| ElasticError::SampleCountOverflow)?;
        let idx = self
            .pages
            .partition_point(|page| page.meta().frame_range().end <= target);
        let page = self.pages.get(idx).ok_or(ElasticError::EnginePreparation(
            "required source is not resident",
        ))?;
        let range = page.meta().frame_range();
        if target < range.start || target >= range.end {
            return Err(ElasticError::EnginePreparation(
                "required source is not resident",
            ));
        }
        let channels = usize::from(self.spec.channels().max(1));
        let rel =
            usize::try_from(target - range.start).map_err(|_| ElasticError::SampleCountOverflow)?;
        let start = rel
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let end = start
            .checked_add(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        page.samples()
            .map_err(|_| ElasticError::SampleConversion)?
            .subslice(start..end)
            .ok_or(ElasticError::EnginePreparation(
                "required source frame exceeds page slice",
            ))
    }

    /// Returns the first source frame admitted to this window, if any.
    #[must_use]
    pub const fn origin(&self) -> Option<u64> {
        self.origin
    }

    /// Returns the number of currently resident source pages.
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Appends one contiguous typed source page without copying its samples.
    ///
    /// # Errors
    /// Returns [`ElasticError`] when `chunk` has a different [`AudioSpec`] or does not
    /// immediately follow the current resident end frame.
    pub fn push_page(&mut self, chunk: Chunk<T, P>) -> Result<(), ElasticError> {
        if chunk.spec() != self.spec {
            return Err(ElasticError::EnginePreparation(
                "typed source page spec mismatch",
            ));
        }
        let frames = chunk.frames().get();
        if frames == 0 {
            return Ok(());
        }
        let meta = chunk.meta();
        if let Some(expected) = self.end {
            if expected != meta.frame_offset {
                return Err(ElasticError::DiscontinuousSource {
                    expected: expected.to_f64().ok_or(ElasticError::SampleCountOverflow)?,
                    actual: meta
                        .frame_offset
                        .to_f64()
                        .ok_or(ElasticError::SampleCountOverflow)?,
                });
            }
        } else {
            self.origin = Some(meta.frame_offset);
        }
        let next_end = meta
            .frame_offset
            .checked_add(u64::try_from(frames).map_err(|_| ElasticError::SampleCountOverflow)?)
            .ok_or(ElasticError::SampleCountOverflow)?;
        self.pages.push_back(chunk);
        self.end = Some(next_end);
        Ok(())
    }

    /// Copies whole frames at unity forward speed without conversion or normalization.
    ///
    /// # Errors
    /// Returns [`ElasticError`] when `output` is not whole frames or required frames are missing.
    pub fn render_identity(
        &self,
        start_frame: u64,
        output: &mut [Sample<T, P>],
    ) -> Result<(), ElasticError> {
        let channels = usize::from(self.spec.channels().max(1));
        if !output.len().is_multiple_of(channels) {
            return Err(ElasticError::OutputSampleCount {
                actual: output.len(),
                expected: output.len().div_ceil(channels) * channels,
            });
        }
        for (index, dst) in output.chunks_exact_mut(channels).enumerate() {
            let offset = u64::try_from(index).map_err(|_| ElasticError::SampleCountOverflow)?;
            let frame = start_frame
                .checked_add(offset)
                .and_then(|value| i64::try_from(value).ok())
                .ok_or(ElasticError::SampleCountOverflow)?;
            let src = self.frame_slice(frame)?;
            dst.copy_from_slice(&src);
        }
        Ok(())
    }

    /// Copies whole frames at integral reverse speed (`-1.0`) across page boundaries.
    ///
    /// Preserves exact sample codes and original channel grouping within every frame.
    ///
    /// # Errors
    /// Returns [`ElasticError`] when `output` is not whole frames, the reverse cursor
    /// underflows `0`, or required frames are missing.
    pub fn render_reverse_unit(
        &self,
        start_frame: u64,
        output: &mut [Sample<T, P>],
    ) -> Result<(), ElasticError> {
        let channels = usize::from(self.spec.channels().max(1));
        if !output.len().is_multiple_of(channels) {
            return Err(ElasticError::OutputSampleCount {
                actual: output.len(),
                expected: output.len().div_ceil(channels) * channels,
            });
        }
        let origin_i64 = self
            .origin
            .map(i64::try_from)
            .transpose()
            .map_err(|_| ElasticError::SampleCountOverflow)?
            .unwrap_or(0);
        for (index, dst) in output.chunks_exact_mut(channels).enumerate() {
            let offset = u64::try_from(index).map_err(|_| ElasticError::SampleCountOverflow)?;
            let Some(frame_u64) = start_frame.checked_sub(offset) else {
                return Err(ElasticError::SourceHistoryLost {
                    requested: -1,
                    resident: origin_i64,
                });
            };
            let frame = i64::try_from(frame_u64).map_err(|_| ElasticError::SampleCountOverflow)?;
            let src = self.frame_slice(frame)?;
            dst.copy_from_slice(&src);
        }
        Ok(())
    }

    /// Returns the window's [`AudioSpec`].
    #[must_use]
    pub const fn spec(&self) -> AudioSpec {
        self.spec
    }

    /// Drops whole leading pages whose frames all precede `frame`.
    pub fn trim_before(&mut self, frame: u64) {
        while let Some(front) = self.pages.front() {
            if front.meta().frame_range().end <= frame {
                self.pages.pop_front();
            } else {
                break;
            }
        }
        self.origin = self.pages.front().map(|page| page.meta().frame_offset);
        if self.pages.is_empty() {
            self.end = None;
        }
    }
}

struct VarispeedStep {
    first: i64,
    last: Option<i64>,
    pos_num: u128,
    pos_den: NonZeroU128,
    step_num: i128,
    abs_speed: f64,
}

impl<T: StatefulSample, P: SamplePolicy<T>> TypedSourceWindow<T, P> {
    /// Renders forward or reverse fractional varispeed frames into `output` using working
    /// typed interpolation, returning the exact ending rational source position.
    ///
    /// # Errors
    /// Returns [`ElasticError`] when positions underflow, required frames are missing,
    /// or working interpolation fails.
    pub fn render_varispeed(
        &self,
        start_position: (u128, NonZeroU128),
        step: (i128, NonZeroU128),
        terminal: Option<u64>,
        tap_scratch: &mut [Sample<T, P>],
        output: &mut [Sample<T, P>],
    ) -> Result<(u128, NonZeroU128), ElasticError> {
        let channels = usize::from(self.spec.channels().max(1));
        if !output.len().is_multiple_of(channels) {
            return Err(ElasticError::OutputSampleCount {
                actual: output.len(),
                expected: output.len().div_ceil(channels) * channels,
            });
        }
        let first = i64::try_from(self.origin.ok_or(ElasticError::EmptySource)?)
            .map_err(|_| ElasticError::SampleCountOverflow)?;
        let last = terminal
            .or(self.end)
            .map(|end| i64::try_from(end.saturating_sub(1)))
            .transpose()
            .map_err(|_| ElasticError::SampleCountOverflow)?;
        let abs_speed = step
            .0
            .unsigned_abs()
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?
            / step
                .1
                .get()
                .to_f64()
                .ok_or(ElasticError::SampleCountOverflow)?;
        let (pos_num, pos_den, step_num) = if start_position.1 == step.1 {
            (start_position.0, start_position.1, step.0)
        } else {
            let common = start_position
                .1
                .get()
                .checked_mul(step.1.get())
                .and_then(NonZeroU128::new)
                .ok_or(ElasticError::SampleCountOverflow)?;
            let pos_num = start_position
                .0
                .checked_mul(step.1.get())
                .ok_or(ElasticError::SampleCountOverflow)?;
            let scaled_step = step
                .0
                .checked_mul(
                    i128::try_from(start_position.1.get())
                        .map_err(|_| ElasticError::SampleCountOverflow)?,
                )
                .ok_or(ElasticError::SampleCountOverflow)?;
            (pos_num, common, scaled_step)
        };
        let state = VarispeedStep {
            first,
            last,
            pos_num,
            pos_den,
            step_num,
            abs_speed,
        };
        self.render_varispeed_aligned(state, tap_scratch, output)
    }

    fn render_varispeed_aligned(
        &self,
        mut state: VarispeedStep,
        tap_scratch: &mut [Sample<T, P>],
        output: &mut [Sample<T, P>],
    ) -> Result<(u128, NonZeroU128), ElasticError> {
        let channels = usize::from(self.spec.channels().max(1));
        let total_frames = output.len() / channels;
        for (index, frame_out) in output.chunks_exact_mut(channels).enumerate() {
            let coord = split_position((state.pos_num, state.pos_den))?;
            source_frame_typed(
                state.first,
                state.last,
                coord,
                state.abs_speed,
                |frame| self.frame_slice(frame),
                tap_scratch,
                frame_out,
            )?;
            let next = i128::try_from(state.pos_num)
                .ok()
                .and_then(|value| value.checked_add(state.step_num))
                .ok_or(ElasticError::SampleCountOverflow)?;
            if next < 0 {
                if index + 1 < total_frames {
                    return Err(ElasticError::SourceHistoryLost {
                        requested: -1,
                        resident: state.first,
                    });
                }
                state.pos_num = 0;
            } else {
                state.pos_num =
                    u128::try_from(next).map_err(|_| ElasticError::SampleCountOverflow)?;
            }
        }
        Ok((state.pos_num, state.pos_den))
    }
}

fn prepare_typed_vec<S, T, P>(
    pools: &PoolRegion<S>,
    len: usize,
) -> Result<PooledVec<Sample<T, P>, 8>, ElasticError>
where
    T: SampleRepr,
    P: SamplePolicy<T>,
    S: HasPool<VecKey<Sample<T, P>, 8>>,
{
    let silence = Sample::<T, P>::silence().map_err(|_| ElasticError::SampleConversion)?;
    let mut vec = pools.get::<VecKey<Sample<T, P>, 8>>();
    vec.try_reserve(len)
        .map_err(|_| ElasticError::PoolCapacity)?;
    vec.try_extend(std::iter::repeat_n(silence, len))
        .map_err(|_| ElasticError::PoolCapacity)?;
    vec.shrink_to_fit();
    Ok(vec)
}

fn step_from_speed(speed: f64) -> Result<(i128, NonZeroU128), ElasticError> {
    const STEP_DENOMINATOR: u128 = 1 << 24;

    if !speed.is_finite() || speed == 0.0 {
        return Err(ElasticError::InvalidRate(speed));
    }
    let den = NonZeroU128::new(STEP_DENOMINATOR).ok_or(ElasticError::SampleCountOverflow)?;
    let scaled = (speed
        * STEP_DENOMINATOR
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?)
    .round()
    .to_i128()
    .ok_or(ElasticError::InvalidRate(speed))?;
    if scaled == 0 {
        return Err(ElasticError::InvalidRate(speed));
    }
    Ok((scaled, den))
}

/// Typed PCM warp renderer supporting exact identity, integral reverse, typed varispeed,
/// and explicit elastic boundaries without implicit float normalization.
#[non_exhaustive]
pub struct TypedWarpRenderer<
    S,
    T: SampleRepr,
    P: SamplePolicy<T> = <T as SampleRepr>::DefaultPolicy,
> {
    window: TypedSourceWindow<T, P>,
    spec: AudioSpec,
    pools: PoolRegion<S>,
    backend: StretchKind,
    backends: ElasticBackendConfig,
    precision_policy: ElasticPrecisionPolicy,
    max_source_frames: NonZeroUsize,
    max_output_frames: NonZeroUsize,
    speed: f64,
    pitch: Pitch,
    cursor: (u128, NonZeroU128),
    terminal_source_end: Option<u64>,
    tap_scratch: PooledVec<Sample<T, P>, 8>,
    engine: Option<Box<dyn ElasticEngine<Sample<T, P>>>>,
    engine_primed: bool,
    engine_feed_frame: u64,
    engine_source_scratch: Option<PooledVec<Sample<T, P>, 8>>,
    engine_history_scratch: Option<PooledVec<Sample<T, P>, 8>>,
    engine_lookahead_scratch: Option<PooledVec<Sample<T, P>, 8>>,
    engine_discard_scratch: Option<PooledVec<Sample<T, P>, 8>>,
}

impl<S, T, P> TypedWarpRenderer<S, T, P>
where
    T: StatefulSample + Send + Sync,
    T::History: Send + Default + 'static,
    T::Storage: Send + Sync,
    P: SamplePolicy<T> + Send + Sync + 'static,
    Sample<T, P>: GlideSample<Output = VecKey<Sample<T, P>, 8>> + ElasticSample,
    S: HasPool<f32>
        + HasPool<<Sample<T, P> as GlideSample>::Pool>
        + HasPool<<Sample<T, P> as GlideSample>::Positions>
        + HasPool<VecKey<Sample<T, P>, 8>>,
{
    /// Constructs a typed warp renderer, enforcing `precision_policy` before activation
    /// when keylock or pitch shift selects an elastic backend.
    ///
    /// # Errors
    /// Returns [`ElasticError::UnsupportedSampleFormat`] when exact mode selects an
    /// incompatible fixed-port elastic backend, or returns a preparation or pool error.
    pub fn try_new(
        config: &WarpConfig,
        spec: AudioSpec,
        pools: PoolRegion<S>,
        precision_policy: ElasticPrecisionPolicy,
    ) -> Result<Self, ElasticError> {
        let channels = usize::from(spec.channels().max(1));
        let tap_samples = crate::consts::SOURCE_TAPS
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let tap_scratch = prepare_typed_vec::<S, T, P>(&pools, tap_samples)?;
        let max_source_frames = config.source_block_frames();
        let max_output_frames = config.render_quantum_frames().unwrap_or(max_source_frames);
        let pitch = config.controls().pitch();
        let mut renderer = Self {
            window: TypedSourceWindow::new(spec),
            spec,
            pools,
            backend: config.backend(),
            backends: config.backends(),
            precision_policy,
            max_source_frames,
            max_output_frames,
            speed: f64::from(config.speed()),
            pitch,
            cursor: (0, NonZeroU128::MIN),
            terminal_source_end: None,
            tap_scratch,
            engine: None,
            engine_primed: false,
            engine_feed_frame: 0,
            engine_source_scratch: None,
            engine_history_scratch: None,
            engine_lookahead_scratch: None,
            engine_discard_scratch: None,
        };
        if renderer.uses_elastic() {
            renderer.prepare_elastic()?;
        }
        Ok(renderer)
    }

    /// Returns the active elastic engine's capabilities, if keylock or pitch shift is active.
    #[must_use]
    pub fn capabilities(&self) -> Option<ElasticCapabilities> {
        self.engine.as_ref().map(|engine| engine.capabilities())
    }

    /// Returns the current exact rational source cursor position `(numerator, denominator)`.
    #[must_use]
    pub const fn cursor(&self) -> (u128, NonZeroU128) {
        self.cursor
    }

    /// Drains terminal elastic audio into `output`, preserving delay and drain accounting.
    ///
    /// # Errors
    /// Returns [`ElasticError`] when the active engine rejects the drain buffer.
    pub fn flush(&mut self, output: &mut [Sample<T, P>]) -> Result<ElasticDrain, ElasticError> {
        if let Some(engine) = self.engine.as_mut() {
            engine.flush(output)
        } else {
            Ok(ElasticDrain::new(0, true))
        }
    }

    /// Appends one contiguous typed source page without copying or converting samples.
    ///
    /// # Errors
    /// Returns [`ElasticError`] on spec mismatch or discontinuous source offset.
    pub fn push_page(&mut self, chunk: Chunk<T, P>) -> Result<(), ElasticError> {
        self.window.push_page(chunk)
    }

    /// Renders `output_frames` into a pooled typed [`Chunk`].
    ///
    /// # Errors
    /// Returns [`ElasticError`] when frames are missing, cursor underflows, or the
    /// active elastic engine rejects the span.
    pub fn render_frames(&mut self, output_frames: usize) -> Result<Chunk<T, P>, ElasticError> {
        if output_frames == 0 {
            return Err(ElasticError::EmptyOutput);
        }
        let channels = usize::from(self.spec.channels().max(1));
        let samples_len = output_frames
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let mut output = prepare_typed_vec::<S, T, P>(&self.pools, samples_len)?;
        let start_frame = u64::try_from(self.cursor.0 / self.cursor.1.get())
            .map_err(|_| ElasticError::SampleCountOverflow)?;

        if self.uses_elastic() {
            self.render_elastic(output_frames, &mut output)?;
        } else if self.speed == 1.0 && self.cursor.0 % self.cursor.1.get() == 0 {
            self.window.render_identity(start_frame, &mut output)?;
            let delta = u128::try_from(output_frames)
                .ok()
                .and_then(|frames| frames.checked_mul(self.cursor.1.get()))
                .and_then(|scaled| self.cursor.0.checked_add(scaled))
                .ok_or(ElasticError::SampleCountOverflow)?;
            self.cursor.0 = delta;
        } else if self.speed == -1.0 && self.cursor.0 % self.cursor.1.get() == 0 {
            self.window.render_reverse_unit(start_frame, &mut output)?;
            let step = u128::try_from(output_frames)
                .ok()
                .and_then(|frames| frames.checked_mul(self.cursor.1.get()))
                .ok_or(ElasticError::SampleCountOverflow)?;
            self.cursor.0 = self.cursor.0.saturating_sub(step);
        } else {
            let step = step_from_speed(self.speed)?;
            self.cursor = self.window.render_varispeed(
                self.cursor,
                step,
                self.terminal_source_end,
                &mut self.tap_scratch,
                &mut output,
            )?;
        }

        let frames_u32 =
            u32::try_from(output_frames).map_err(|_| ElasticError::SampleCountOverflow)?;
        let timestamp = self
            .spec
            .duration_for(start_frame)
            .map_err(|_| ElasticError::SampleCountOverflow)?;
        let end_frame = start_frame
            .checked_add(u64::from(frames_u32))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let end_timestamp = self
            .spec
            .duration_for(end_frame)
            .map_err(|_| ElasticError::SampleCountOverflow)?;
        let meta = AudioChunkInfo {
            spec: self.spec,
            frames: frames_u32,
            frame_offset: start_frame,
            timestamp,
            end_timestamp,
            ..AudioChunkInfo::default()
        };
        Chunk::new(meta, output).map_err(|_| ElasticError::SampleConversion)
    }

    /// Moves the source cursor to exact integer `frame` and resets elastic priming state.
    ///
    /// # Errors
    /// Returns [`ElasticError`] if the active elastic engine fails to reset.
    pub fn seek(&mut self, frame: u64) -> Result<(), ElasticError> {
        self.cursor = (u128::from(frame), NonZeroU128::MIN);
        self.engine_primed = false;
        self.engine_feed_frame = frame;
        if let Some(engine) = self.engine.as_mut() {
            engine.reset()?;
        }
        Ok(())
    }

    /// Updates pitch and keylock controls, preparing the elastic engine before activation
    /// when needed.
    ///
    /// # Errors
    /// Returns [`ElasticError::UnsupportedSampleFormat`] in exact mode for incompatible
    /// fixed-port backends, leaving the cursor unchanged.
    pub fn set_pitch(&mut self, pitch: Pitch) -> Result<(), ElasticError> {
        let previous = self.pitch;
        self.pitch = pitch;
        if self.uses_elastic() && self.engine.is_none() {
            if let Err(error) = self.prepare_elastic() {
                self.pitch = previous;
                return Err(error);
            }
        }
        if let Some(engine) = self.engine.as_mut() {
            engine.set_pitch(self.pitch.factor(self.speed.abs()))?;
        }
        Ok(())
    }

    /// Updates playback speed. Positive values play forward; negative values play in reverse.
    ///
    /// # Errors
    /// Returns [`ElasticError::InvalidRate`] when `speed` is zero or not finite.
    pub fn set_speed(&mut self, speed: f64) -> Result<(), ElasticError> {
        if !speed.is_finite() || speed == 0.0 {
            return Err(ElasticError::InvalidRate(speed));
        }
        self.speed = speed;
        if let Some(engine) = self.engine.as_mut()
            && speed > 0.0
            && !self.pitch.keylock()
        {
            engine.set_pitch(self.pitch.factor(speed))?;
        }
        Ok(())
    }

    /// Sets an explicit terminal end frame for clamping boundary reads.
    pub const fn set_terminal_source_end(&mut self, end: Option<u64>) {
        self.terminal_source_end = end;
    }

    /// Borrows the underlying typed source window.
    #[must_use]
    pub const fn window(&self) -> &TypedSourceWindow<T, P> {
        &self.window
    }

    /// Mutably borrows the underlying typed source window.
    pub const fn window_mut(&mut self) -> &mut TypedSourceWindow<T, P> {
        &mut self.window
    }

    fn copy_window_range(&self, start: i64, dst: &mut [Sample<T, P>]) -> Result<(), ElasticError> {
        let channels = usize::from(self.spec.channels().max(1));
        let silence = Sample::<T, P>::silence().map_err(|_| ElasticError::SampleConversion)?;
        let origin = i64::try_from(self.window.origin().ok_or(ElasticError::EmptySource)?)
            .map_err(|_| ElasticError::SampleCountOverflow)?;
        let end = i64::try_from(self.window.end().ok_or(ElasticError::EmptySource)?)
            .map_err(|_| ElasticError::SampleCountOverflow)?;
        for (index, slot) in dst.chunks_exact_mut(channels).enumerate() {
            let offset = i64::try_from(index).map_err(|_| ElasticError::SampleCountOverflow)?;
            let frame = start
                .checked_add(offset)
                .ok_or(ElasticError::SampleCountOverflow)?;
            if frame < origin || frame >= end {
                slot.fill(silence);
            } else {
                let src = self.window.frame_slice(frame)?;
                slot.copy_from_slice(&src);
            }
        }
        Ok(())
    }

    fn prepare_elastic(&mut self) -> Result<(), ElasticError> {
        let channels = usize::from(self.spec.channels().max(1));
        let config = ElasticConfig::builder()
            .backend(self.backend)
            .backends(self.backends)
            .precision_policy(self.precision_policy)
            .pools(self.pools.clone())
            .sample_rate(self.spec.sample_rate.get())
            .channels(channels)
            .max_source_frames(self.max_source_frames.get())
            .max_output_frames(self.max_output_frames.get())
            .build()?;
        let mut engine = build_engine_for::<Sample<T, P>, S>(config)?;
        engine.set_pitch(self.pitch.factor(self.speed.abs()))?;
        let capabilities = engine.capabilities();
        let latency = capabilities.latency();
        let history_samples = latency
            .first()
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let warm_source_frames = (latency
            .second()
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?
            * capabilities.rate_envelope().max_source_frames_per_output())
        .ceil()
        .to_usize()
        .ok_or(ElasticError::SampleCountOverflow)?;
        let source_samples = capabilities
            .max_source_frames()
            .max(warm_source_frames)
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let discard_samples = latency
            .second()
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        self.engine_source_scratch =
            Some(prepare_typed_vec::<S, T, P>(&self.pools, source_samples)?);
        self.engine_history_scratch =
            Some(prepare_typed_vec::<S, T, P>(&self.pools, history_samples)?);
        self.engine_lookahead_scratch =
            Some(prepare_typed_vec::<S, T, P>(&self.pools, history_samples)?);
        self.engine_discard_scratch =
            Some(prepare_typed_vec::<S, T, P>(&self.pools, discard_samples)?);
        self.engine = Some(engine);
        self.engine_primed = false;
        Ok(())
    }

    fn render_elastic(
        &mut self,
        output_frames: usize,
        output: &mut [Sample<T, P>],
    ) -> Result<(), ElasticError> {
        if self.speed <= 0.0 {
            return Err(ElasticError::InvalidRate(self.speed));
        }
        let channels = usize::from(self.spec.channels().max(1));
        let capabilities = self
            .engine
            .as_ref()
            .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
            .capabilities();
        let latency = capabilities.latency();
        let cue = u64::try_from(self.cursor.0 / self.cursor.1.get())
            .map_err(|_| ElasticError::SampleCountOverflow)?;
        let cue_i64 = i64::try_from(cue).map_err(|_| ElasticError::SampleCountOverflow)?;

        if !self.engine_primed {
            if latency.first() > 0 || latency.second() > 0 {
                let lat_in = latency.first();
                let lat_out = latency.second();
                let lat_in_i64 =
                    i64::try_from(lat_in).map_err(|_| ElasticError::SampleCountOverflow)?;
                let warm_in = (lat_out.to_f64().ok_or(ElasticError::SampleCountOverflow)?
                    * self.speed)
                    .round()
                    .to_usize()
                    .unwrap_or(1)
                    .max(1);
                let history_samples = lat_in
                    .checked_mul(channels)
                    .ok_or(ElasticError::SampleCountOverflow)?;
                let warm_samples = warm_in
                    .checked_mul(channels)
                    .ok_or(ElasticError::SampleCountOverflow)?;
                let discard_samples = lat_out
                    .checked_mul(channels)
                    .ok_or(ElasticError::SampleCountOverflow)?;
                let mut history = self
                    .engine_history_scratch
                    .take()
                    .ok_or(ElasticError::PoolCapacity)?;
                let mut lookahead = self
                    .engine_lookahead_scratch
                    .take()
                    .ok_or(ElasticError::PoolCapacity)?;
                let mut warm_source = self
                    .engine_source_scratch
                    .take()
                    .ok_or(ElasticError::PoolCapacity)?;
                let mut discard = self
                    .engine_discard_scratch
                    .take()
                    .ok_or(ElasticError::PoolCapacity)?;
                let prime_result = (|| {
                    self.copy_window_range(cue_i64 - lat_in_i64, &mut history[..history_samples])?;
                    self.copy_window_range(cue_i64, &mut lookahead[..history_samples])?;
                    self.copy_window_range(cue_i64 + lat_in_i64, &mut warm_source[..warm_samples])?;
                    let request = ElasticRequest::new(warm_in, lat_out)?;
                    self.engine
                        .as_mut()
                        .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
                        .prime(
                            request,
                            &history[..history_samples],
                            &lookahead[..history_samples],
                            &warm_source[..warm_samples],
                            &mut discard[..discard_samples],
                        )
                })();
                self.engine_history_scratch = Some(history);
                self.engine_lookahead_scratch = Some(lookahead);
                self.engine_source_scratch = Some(warm_source);
                self.engine_discard_scratch = Some(discard);
                prime_result?;
                self.engine_feed_frame = cue
                    .checked_add(
                        u64::try_from(lat_in + warm_in)
                            .map_err(|_| ElasticError::SampleCountOverflow)?,
                    )
                    .ok_or(ElasticError::SampleCountOverflow)?;
            } else {
                self.engine_feed_frame = cue;
            }
            self.engine_primed = true;
        }

        let source_frames = (output_frames
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?
            * self.speed)
            .round()
            .to_usize()
            .unwrap_or(1)
            .max(1);
        let source_samples = source_frames
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let request = ElasticRequest::new(source_frames, output_frames)?;
        let feed_i64 =
            i64::try_from(self.engine_feed_frame).map_err(|_| ElasticError::SampleCountOverflow)?;
        let mut source_buf = self
            .engine_source_scratch
            .take()
            .ok_or(ElasticError::PoolCapacity)?;
        let process_result = (|| {
            if source_samples > source_buf.len() {
                return Err(ElasticError::PoolCapacity);
            }
            self.copy_window_range(feed_i64, &mut source_buf[..source_samples])?;
            self.engine
                .as_mut()
                .ok_or(ElasticError::EnginePreparation("engine is unavailable"))?
                .process(request, &source_buf[..source_samples], output)
        })();
        self.engine_source_scratch = Some(source_buf);
        process_result?;

        let advance =
            u64::try_from(source_frames).map_err(|_| ElasticError::SampleCountOverflow)?;
        self.engine_feed_frame = self
            .engine_feed_frame
            .checked_add(advance)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let next_cursor = u128::from(cue)
            .checked_add(u128::from(advance))
            .ok_or(ElasticError::SampleCountOverflow)?;
        self.cursor = (next_cursor, NonZeroU128::MIN);
        Ok(())
    }

    fn uses_elastic(&self) -> bool {
        self.pitch.keylock() || self.pitch.shift() != Semitones::DEFAULT
    }
}
