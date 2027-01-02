use std::{collections::VecDeque, num::NonZeroU128};

use kithara_bufpool::{HasPool, PoolRegion, PooledVec, VecKey};
use kithara_dsp::StatefulSample;
use kithara_resampler::glide::GlideSample;
use kithara_signal::{
    AudioChunkInfo, AudioSpec, Chunk, Sample, SamplePolicy, SampleRepr, SampleSlice, SourceSpan,
};
use kithara_stretch::{
    BackendCapabilities, ElasticCapabilities, ElasticConfig, ElasticCursor, ElasticDrain,
    ElasticEngine, ElasticError, ElasticPrecisionPolicy, ElasticRequest, ElasticSample,
    ElasticSpan, ElasticSpanConfig, ElasticSpanPlan,
};
use num_traits::ToPrimitive;

use super::source_sample::{source_frame_typed, split_position};
use crate::{Pitch, Semitones, WarpConfig, build_engine_for};

fn ovf<T>(v: Option<T>) -> Result<T, ElasticError> {
    v.ok_or(ElasticError::SampleCountOverflow)
}

fn cast<I, O: TryFrom<I>>(v: I) -> Result<O, ElasticError> {
    O::try_from(v).map_err(|_| ElasticError::SampleCountOverflow)
}

fn prep_err(msg: &'static str) -> ElasticError {
    ElasticError::EnginePreparation(msg)
}

fn whole_frames(samples: usize, ch: usize) -> Result<usize, ElasticError> {
    if !samples.is_multiple_of(ch) {
        return Err(ElasticError::OutputSampleCount {
            actual: samples,
            expected: samples.div_ceil(ch) * ch,
        });
    }
    Ok(samples / ch)
}

fn align_rational(
    pos: (u128, NonZeroU128),
    step: (i128, NonZeroU128),
) -> Result<(u128, NonZeroU128, i128), ElasticError> {
    if pos.1 == step.1 {
        return Ok((pos.0, pos.1, step.0));
    }
    let den = ovf(pos
        .1
        .get()
        .checked_mul(step.1.get())
        .and_then(NonZeroU128::new))?;
    let num = ovf(pos.0.checked_mul(step.1.get()))?;
    Ok((
        num,
        den,
        ovf(step.0.checked_mul(cast::<u128, i128>(pos.1.get())?))?,
    ))
}

/// Bounded multi-page window of typed PCM chunks for identity, reverse, and varispeed reads.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct TypedSourceWindow<T: SampleRepr, P: SamplePolicy<T> = <T as SampleRepr>::DefaultPolicy> {
    pages: VecDeque<Chunk<T, P>>,
    #[field(get, copy)]
    spec: AudioSpec,
    #[field(get, copy)]
    origin: Option<u64>,
    #[field(get, copy)]
    end: Option<u64>,
}

impl<T: SampleRepr, P: SamplePolicy<T>> TypedSourceWindow<T, P> {
    #[must_use]
    pub const fn new(spec: AudioSpec) -> Self {
        Self {
            pages: VecDeque::new(),
            spec,
            origin: None,
            end: None,
        }
    }

    fn channels(&self) -> usize {
        usize::from(self.spec.channels().max(1))
    }

    /// Borrows one whole interleaved frame at `frame` without copying or conversion.
    /// # Errors
    /// Returns [`ElasticError`] when `frame` precedes origin or is not resident.
    pub fn frame_slice(&self, frame: i64) -> Result<SampleSlice<'_, T, P>, ElasticError> {
        let origin_i64: i64 = cast(self.origin.ok_or(ElasticError::EmptySource)?)?;
        if frame < origin_i64 {
            return Err(ElasticError::SourceHistoryLost {
                requested: frame,
                resident: origin_i64,
            });
        }
        let target: u64 = cast(frame)?;
        let idx = self
            .pages
            .partition_point(|p| p.meta().frame_range().end <= target);
        let page = self.pages.get(idx).ok_or(prep_err("source not resident"))?;
        let range = page.meta().frame_range();
        if target < range.start || target >= range.end {
            return Err(prep_err("source not resident"));
        }
        let ch = self.channels();
        let start = ovf(cast::<u64, usize>(target - range.start)?.checked_mul(ch))?;
        page.samples()
            .map_err(|_| ElasticError::SampleConversion)?
            .subslice(start..ovf(start.checked_add(ch))?)
            .ok_or(prep_err("frame exceeds page slice"))
    }

    #[must_use]
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Appends one contiguous typed source page without copying its samples.
    /// # Errors
    /// Returns [`ElasticError`] on spec mismatch or discontinuous source offset.
    pub fn push_page(&mut self, chunk: Chunk<T, P>) -> Result<(), ElasticError> {
        if chunk.spec() != self.spec {
            return Err(prep_err("page spec mismatch"));
        }
        let frames = chunk.frames().get();
        if frames == 0 {
            return Ok(());
        }
        let meta = chunk.meta();
        if let Some(expected) = self.end {
            if expected != meta.frame_offset {
                return Err(ElasticError::DiscontinuousSource {
                    expected: ovf(expected.to_f64())?,
                    actual: ovf(meta.frame_offset.to_f64())?,
                });
            }
        } else {
            self.origin = Some(meta.frame_offset);
        }
        self.end = Some(ovf(meta.frame_offset.checked_add(cast(frames)?))?);
        self.pages.push_back(chunk);
        Ok(())
    }

    /// Copies whole frames at unit speed (`+1.0` forward or `-1.0` reverse) across page boundaries.
    /// Returns `true` when reverse reaches frame `0`.
    /// # Errors
    /// Returns [`ElasticError`] on misaligned output, underflow, or missing frames.
    pub(crate) fn copy_unit_frames(
        &self,
        start: u64,
        reverse: bool,
        output: &mut [Sample<T, P>],
    ) -> Result<bool, ElasticError> {
        let ch = self.channels();
        let frames: u64 = cast(whole_frames(output.len(), ch)?)?;
        if frames == 0 {
            return Ok(false);
        }
        if reverse && start < frames - 1 {
            let resident: i64 = self.origin.map(cast).transpose()?.unwrap_or(0);
            return Err(ElasticError::SourceHistoryLost {
                requested: -1,
                resident,
            });
        }
        for (i, dst) in output.chunks_exact_mut(ch).enumerate() {
            let off: u64 = cast(i)?;
            let f: i64 = cast(if reverse {
                start - off
            } else {
                ovf(start.checked_add(off))?
            })?;
            dst.copy_from_slice(&self.frame_slice(f)?);
        }
        Ok(reverse && start == frames - 1)
    }
}

impl<T: StatefulSample, P: SamplePolicy<T>> TypedSourceWindow<T, P> {
    /// Renders forward or reverse fractional varispeed frames into `output`.
    /// # Errors
    /// Returns [`ElasticError`] on underflow, missing residency, or interpolation failure.
    pub fn render_varispeed(
        &self,
        start_pos: (u128, NonZeroU128),
        step: (i128, NonZeroU128),
        terminal: Option<u64>,
        tap_scratch: &mut [Sample<T, P>],
        output: &mut [Sample<T, P>],
    ) -> Result<((u128, NonZeroU128), bool), ElasticError> {
        let ch = self.channels();
        let total = whole_frames(output.len(), ch)?;
        let first: i64 = cast(self.origin.ok_or(ElasticError::EmptySource)?)?;
        let last: Option<i64> = terminal.map(|e| cast(e.saturating_sub(1))).transpose()?;
        let abs_speed = ovf(step.0.unsigned_abs().to_f64())? / ovf(step.1.get().to_f64())?;
        let (mut pos_num, pos_den, step_num) = align_rational(start_pos, step)?;
        let mut exhausted = false;
        for (i, out) in output.chunks_exact_mut(ch).enumerate() {
            let coord = split_position((pos_num, pos_den))?;
            source_frame_typed(
                first,
                last,
                coord,
                abs_speed,
                |f| self.frame_slice(f),
                tap_scratch,
                out,
            )?;
            let next = ovf(i128::try_from(pos_num)
                .ok()
                .and_then(|v| v.checked_add(step_num)))?;
            if next < 0 {
                if i + 1 < total {
                    return Err(ElasticError::SourceHistoryLost {
                        requested: -1,
                        resident: first,
                    });
                }
                pos_num = 0;
                exhausted = true;
            } else {
                pos_num = cast(next)?;
            }
        }
        Ok(((pos_num, pos_den), exhausted))
    }
}

fn prepare_vec<S, T, P>(
    pools: &PoolRegion<S>,
    len: usize,
    shrink: bool,
) -> Result<PooledVec<Sample<T, P>, 8>, ElasticError>
where
    T: SampleRepr,
    P: SamplePolicy<T>,
    Sample<T, P>: Send + 'static,
    S: HasPool<VecKey<Sample<T, P>, 8>>,
{
    let silence = Sample::<T, P>::silence().map_err(|_| ElasticError::SampleConversion)?;
    let mut vec = pools.get::<VecKey<Sample<T, P>, 8>>();
    vec.try_reserve(len)
        .map_err(|_| ElasticError::PoolCapacity)?;
    vec.try_extend(std::iter::repeat_n(silence, len))
        .map_err(|_| ElasticError::PoolCapacity)?;
    if shrink {
        vec.shrink_to_fit();
    }
    Ok(vec)
}

fn step_from_speed(speed: f64) -> Result<(i128, NonZeroU128), ElasticError> {
    const DEN: u128 = 1 << 24;
    if !speed.is_finite() || speed == 0.0 {
        return Err(ElasticError::InvalidRate(speed));
    }
    let den = ovf(NonZeroU128::new(DEN))?;
    let scaled = (speed * ovf(DEN.to_f64())?)
        .round()
        .to_i128()
        .filter(|&v| v != 0)
        .ok_or(ElasticError::InvalidRate(speed))?;
    Ok((scaled, den))
}

fn forward_meta(
    spec: AudioSpec,
    start: (u128, NonZeroU128),
    step: (u128, NonZeroU128),
    out_frames: usize,
) -> Result<AudioChunkInfo, ElasticError> {
    let frames_u32: u32 = cast(out_frames)?;
    let frames_u64 = u64::from(frames_u32);
    let (start_num, den, aligned) = align_rational(start, (cast(step.0)?, step.1))?;
    let span = SourceSpan::try_from((
        start_num,
        aligned.unsigned_abs(),
        den,
        spec.sample_rate,
        frames_u64,
    ))
    .map_err(|_| ElasticError::SampleCountOverflow)?;
    Ok(AudioChunkInfo {
        spec,
        frames: frames_u32,
        frame_offset: cast(start_num / den.get())?,
        timestamp: ovf(span.position_at(0))?,
        end_timestamp: ovf(span.position_at(frames_u64))?,
        source_span: Some(span),
        ..AudioChunkInfo::default()
    })
}

fn reverse_meta(
    spec: AudioSpec,
    low: u64,
    out_frames: usize,
) -> Result<AudioChunkInfo, ElasticError> {
    let frames_u32: u32 = cast(out_frames)?;
    let end = ovf(low.checked_add(u64::from(frames_u32)))?;
    Ok(AudioChunkInfo {
        spec,
        frames: frames_u32,
        frame_offset: low,
        timestamp: spec
            .duration_for(low)
            .map_err(|_| ElasticError::SampleCountOverflow)?,
        end_timestamp: spec
            .duration_for(end)
            .map_err(|_| ElasticError::SampleCountOverflow)?,
        ..AudioChunkInfo::default()
    })
}

struct ElasticScratch<T: SampleRepr, P: SamplePolicy<T>> {
    source: PooledVec<Sample<T, P>, 8>,
    history: PooledVec<Sample<T, P>, 8>,
    lookahead: PooledVec<Sample<T, P>, 8>,
    discard: PooledVec<Sample<T, P>, 8>,
}

/// Typed PCM warp renderer supporting exact identity, integral reverse, typed varispeed,
/// and explicit elastic boundaries without implicit float normalization.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct TypedWarpRenderer<
    S,
    T: SampleRepr,
    P: SamplePolicy<T> = <T as SampleRepr>::DefaultPolicy,
> {
    #[field(get(ref))]
    window: TypedSourceWindow<T, P>,
    pools: PoolRegion<S>,
    config: WarpConfig,
    precision_policy: ElasticPrecisionPolicy,
    speed: f64,
    pitch: Pitch,
    #[field(get, copy)]
    cursor: (u128, NonZeroU128),
    reverse_exhausted: bool,
    terminal_source_end: Option<u64>,
    tap_scratch: PooledVec<Sample<T, P>, 8>,
    engine: Option<Box<dyn ElasticEngine<Sample<T, P>>>>,
    engine_primed: bool,
    elastic_cursor: Option<ElasticCursor>,
    engine_feed_frame: i64,
    elastic_scratch: Option<ElasticScratch<T, P>>,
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
    /// Constructs a typed warp renderer, enforcing `precision_policy` before activation.
    /// # Errors
    /// Returns [`ElasticError`] when precision admission, engine preparation, or pooling fails.
    pub fn try_new(
        config: &WarpConfig,
        spec: AudioSpec,
        pools: PoolRegion<S>,
        precision_policy: ElasticPrecisionPolicy,
    ) -> Result<Self, ElasticError> {
        let ch = usize::from(spec.channels().max(1));
        let tap_scratch = prepare_vec::<S, T, P>(
            &pools,
            ovf(crate::consts::SOURCE_TAPS.checked_mul(ch))?,
            true,
        )?;
        let mut r = Self {
            window: TypedSourceWindow::new(spec),
            pools,
            config: config.clone(),
            precision_policy,
            speed: f64::from(config.speed()),
            pitch: config.controls().pitch(),
            cursor: (0, NonZeroU128::MIN),
            reverse_exhausted: false,
            terminal_source_end: None,
            tap_scratch,
            engine: None,
            engine_primed: false,
            elastic_cursor: None,
            engine_feed_frame: 0,
            elastic_scratch: None,
        };
        if r.uses_elastic() {
            r.prepare_elastic()?;
        }
        Ok(r)
    }

    #[must_use]
    pub fn capabilities(&self) -> Option<ElasticCapabilities> {
        self.uses_elastic()
            .then(|| self.engine.as_ref().map(|e| e.capabilities()))
            .flatten()
    }

    /// Drains terminal elastic audio into `output`, preserving delay and drain accounting.
    /// # Errors
    /// Returns [`ElasticError`] when the active engine rejects the drain buffer.
    pub fn flush(&mut self, output: &mut [Sample<T, P>]) -> Result<ElasticDrain, ElasticError> {
        match self.engine.as_mut() {
            Some(e) if self.uses_elastic() && self.engine_primed => e.flush(output),
            _ => Ok(ElasticDrain::new(0, true)),
        }
    }

    /// Appends one contiguous typed source page without copying or converting samples.
    /// # Errors
    /// Returns [`ElasticError`] on spec mismatch or discontinuous source offset.
    pub fn push_page(&mut self, chunk: Chunk<T, P>) -> Result<(), ElasticError> {
        self.window.push_page(chunk)
    }

    /// Renders `output_frames` into a pooled typed [`Chunk`].
    /// # Errors
    /// Returns [`ElasticError`] when frames are missing, exhausted, or rejected.
    pub fn render_frames(&mut self, output_frames: usize) -> Result<Chunk<T, P>, ElasticError> {
        if output_frames == 0 {
            return Err(ElasticError::EmptyOutput);
        }
        let samples = ovf(output_frames.checked_mul(self.window.channels()))?;
        let mut output = prepare_vec::<S, T, P>(&self.pools, samples, false)?;
        let meta = self.render_into(&mut output)?;
        Chunk::new(meta, output).map_err(|_| ElasticError::SampleConversion)
    }

    /// Renders whole frames into caller-owned `output` without allocating on the hot path.
    /// # Errors
    /// Returns [`ElasticError`] when output is invalid, frames are missing, or exhausted.
    pub fn render_into(
        &mut self,
        output: &mut [Sample<T, P>],
    ) -> Result<AudioChunkInfo, ElasticError> {
        if output.is_empty() {
            return Err(ElasticError::EmptyOutput);
        }
        let out_frames = whole_frames(output.len(), self.window.channels())?;
        if self.speed < 0.0 && self.reverse_exhausted {
            let resident: i64 = self.window.origin().map(cast).transpose()?.unwrap_or(0);
            return Err(ElasticError::SourceHistoryLost {
                requested: -1,
                resident,
            });
        }
        let start = self.cursor;
        let start_frame: u64 = cast(start.0 / start.1.get())?;

        let spec = self.window.spec();
        if self.uses_elastic() {
            self.render_elastic(out_frames, output)?;
            let step = step_from_speed(self.speed)?;
            return forward_meta(spec, start, (step.0.unsigned_abs(), step.1), out_frames);
        }
        if self.speed == 1.0 && start.0 % start.1.get() == 0 {
            self.window.copy_unit_frames(start_frame, false, output)?;
            let adv = ovf(cast::<usize, u128>(out_frames)?.checked_mul(start.1.get()))?;
            self.cursor.0 = ovf(start.0.checked_add(adv))?;
            return forward_meta(spec, start, (1, NonZeroU128::MIN), out_frames);
        }
        if self.speed == -1.0 && start.0 % start.1.get() == 0 {
            let exhausted = self.window.copy_unit_frames(start_frame, true, output)?;
            let low = start_frame - (cast::<usize, u64>(out_frames)? - 1);
            self.reverse_exhausted = exhausted;
            self.cursor = (
                if exhausted { 0 } else { u128::from(low - 1) },
                NonZeroU128::MIN,
            );
            return reverse_meta(spec, low, out_frames);
        }
        let step = step_from_speed(self.speed)?;
        let (next, exhausted) = self.window.render_varispeed(
            start,
            step,
            self.terminal_source_end,
            &mut self.tap_scratch,
            output,
        )?;
        self.cursor = next;
        if self.speed < 0.0 {
            self.reverse_exhausted = exhausted;
            return reverse_meta(
                spec,
                cast::<u128, u64>(next.0 / next.1.get())?.min(start_frame),
                out_frames,
            );
        }
        forward_meta(spec, start, (step.0.unsigned_abs(), step.1), out_frames)
    }

    /// Moves the source cursor to exact integer `frame` and resets elastic priming state.
    /// # Errors
    /// Returns [`ElasticError`] if the active elastic engine fails to reset.
    pub fn seek(&mut self, frame: u64) -> Result<(), ElasticError> {
        self.cursor = (u128::from(frame), NonZeroU128::MIN);
        self.reverse_exhausted = false;
        self.reset_elastic_state()
    }

    /// Updates pitch and keylock controls transactionally.
    /// # Errors
    /// Returns [`ElasticError`] on unsupported backend or exact-mode rejection.
    pub fn set_pitch(&mut self, pitch: Pitch) -> Result<(), ElasticError> {
        let (was, prev) = (self.uses_elastic(), self.pitch);
        self.pitch = pitch;
        let now = self.uses_elastic();
        if now {
            if !self
                .config
                .backend()
                .capabilities()
                .contains(BackendCapabilities::KEYLOCK)
            {
                self.pitch = prev;
                return Err(prep_err("backend lacks keylock support"));
            }
            let init = if self.engine.is_none() {
                self.prepare_elastic()
            } else {
                Ok(())
            };
            let factor = self.pitch.factor(self.speed.abs());
            let apply = init.and_then(|()| self.engine_mut()?.set_pitch(factor));
            if let Err(e) = apply {
                self.pitch = prev;
                return Err(e);
            }
        }
        if was != now {
            self.reset_elastic_state()?;
        }
        Ok(())
    }

    /// Updates playback speed. Positive values play forward; negative values play in reverse.
    /// # Errors
    /// Returns [`ElasticError::InvalidRate`] when `speed` is zero or not finite.
    pub fn set_speed(&mut self, speed: f64) -> Result<(), ElasticError> {
        if !speed.is_finite() || speed == 0.0 {
            return Err(ElasticError::InvalidRate(speed));
        }
        let prev = self.speed;
        if self.uses_elastic() && speed > 0.0 && !self.pitch.keylock() {
            let factor = self.pitch.factor(speed);
            if let Some(engine) = self.engine.as_mut() {
                engine.set_pitch(factor)?;
            }
        }
        self.speed = speed;
        if speed > 0.0 {
            self.reverse_exhausted = false;
        }
        if prev.is_sign_negative() != speed.is_sign_negative() {
            self.reset_elastic_state()?;
        }
        Ok(())
    }

    pub const fn set_terminal_source_end(&mut self, end: Option<u64>) {
        self.terminal_source_end = end;
    }

    fn copy_window_range(
        &self,
        start: i64,
        dst: &mut [Sample<T, P>],
        len: usize,
    ) -> Result<(), ElasticError> {
        let dst = dst.get_mut(..len).ok_or(ElasticError::PoolCapacity)?;
        let ch = self.window.channels();
        let silence = Sample::<T, P>::silence().map_err(|_| ElasticError::SampleConversion)?;
        let origin = self.window.origin().ok_or(ElasticError::EmptySource)?;
        let origin_i64: i64 = cast(origin)?;
        let eof_i64: Option<i64> = self.terminal_source_end.map(cast).transpose()?;
        for (i, slot) in dst.chunks_exact_mut(ch).enumerate() {
            let frame = ovf(start.checked_add(cast(i)?))?;
            if (frame < 0 && origin == 0) || eof_i64.is_some_and(|eof| frame >= eof) {
                slot.fill(silence);
            } else if frame < origin_i64 {
                return Err(ElasticError::SourceHistoryLost {
                    requested: frame,
                    resident: origin_i64,
                });
            } else {
                slot.copy_from_slice(&self.window.frame_slice(frame)?);
            }
        }
        Ok(())
    }

    fn engine_mut(&mut self) -> Result<&mut dyn ElasticEngine<Sample<T, P>>, ElasticError> {
        self.engine
            .as_deref_mut()
            .ok_or(prep_err("engine unavailable"))
    }

    fn prepare_elastic(&mut self) -> Result<(), ElasticError> {
        let ch = self.window.channels();
        let max_src = self.config.source_block_frames().get();
        let max_out = self
            .config
            .render_quantum_frames()
            .map_or(max_src, std::num::NonZeroUsize::get);
        let config = ElasticConfig::builder()
            .backend(self.config.backend())
            .backends(self.config.backends())
            .precision_policy(self.precision_policy)
            .pools(self.pools.clone())
            .sample_rate(self.window.spec().sample_rate.get())
            .channels(ch)
            .max_source_frames(max_src)
            .max_output_frames(max_out)
            .build()?;
        let mut engine = build_engine_for::<Sample<T, P>, S>(config)?;
        engine.set_pitch(self.pitch.factor(self.speed.abs()))?;
        let caps = engine.capabilities();
        let (lat_in, lat_out) = (caps.latency().first(), caps.latency().second());
        let hist = ovf(lat_in.checked_mul(ch))?;
        let warm = ovf((ovf(lat_out.to_f64())?
            * caps.rate_envelope().max_source_frames_per_output())
        .ceil()
        .to_usize())?;
        let src = ovf(caps.max_source_frames().max(warm).checked_mul(ch))?;
        let disc = ovf(lat_out.checked_mul(ch))?;
        self.elastic_scratch = Some(ElasticScratch {
            source: prepare_vec::<S, T, P>(&self.pools, src, true)?,
            history: prepare_vec::<S, T, P>(&self.pools, hist, true)?,
            lookahead: prepare_vec::<S, T, P>(&self.pools, hist, true)?,
            discard: prepare_vec::<S, T, P>(&self.pools, disc, true)?,
        });
        self.engine = Some(engine);
        self.engine_primed = false;
        self.elastic_cursor = None;
        Ok(())
    }

    fn with_scratch(
        &mut self,
        f: impl FnOnce(&mut Self, &mut ElasticScratch<T, P>) -> Result<(), ElasticError>,
    ) -> Result<(), ElasticError> {
        let mut s = self
            .elastic_scratch
            .take()
            .ok_or(ElasticError::PoolCapacity)?;
        let res = f(self, &mut s);
        self.elastic_scratch = Some(s);
        res
    }

    fn prime_elastic(&mut self, cue: i64, caps: ElasticCapabilities) -> Result<(), ElasticError> {
        let (lat_in, lat_out) = (caps.latency().first(), caps.latency().second());
        if lat_in == 0 && lat_out == 0 {
            self.engine_feed_frame = cue;
            self.engine_primed = true;
            return Ok(());
        }
        let ch = self.window.channels();
        let lat_in_i64: i64 = cast(lat_in)?;
        let warm_in = (ovf(lat_out.to_f64())? * self.speed)
            .round()
            .to_usize()
            .unwrap_or(1)
            .max(1);
        let (h_len, w_len, d_len) = (
            ovf(lat_in.checked_mul(ch))?,
            ovf(warm_in.checked_mul(ch))?,
            ovf(lat_out.checked_mul(ch))?,
        );
        self.with_scratch(|this, s| {
            this.copy_window_range(cue - lat_in_i64, &mut s.history, h_len)?;
            this.copy_window_range(cue, &mut s.lookahead, h_len)?;
            this.copy_window_range(cue + lat_in_i64, &mut s.source, w_len)?;
            let discard = s
                .discard
                .get_mut(..d_len)
                .ok_or(ElasticError::PoolCapacity)?;
            let req = ElasticRequest::new(warm_in, lat_out)?;
            this.engine_mut()?.prime(
                req,
                &s.history[..h_len],
                &s.lookahead[..h_len],
                &s.source[..w_len],
                discard,
            )
        })?;
        self.engine_feed_frame = ovf(cue.checked_add(cast(lat_in + warm_in)?))?;
        self.engine_primed = true;
        Ok(())
    }

    fn render_elastic(
        &mut self,
        out_frames: usize,
        output: &mut [Sample<T, P>],
    ) -> Result<(), ElasticError> {
        if self.speed <= 0.0 {
            return Err(ElasticError::InvalidRate(self.speed));
        }
        let caps = self
            .engine
            .as_ref()
            .ok_or(prep_err("engine unavailable"))?
            .capabilities();
        if !caps.rate_envelope().contains_rate(self.speed) {
            return Err(ElasticError::InvalidRate(self.speed));
        }
        let start_f64 = ovf(self.cursor.0.to_f64())? / ovf(self.cursor.1.get().to_f64())?;
        let end_f64 = start_f64 + ovf(out_frames.to_f64())? * self.speed;
        let span = ElasticSpan::try_from((start_f64..end_f64, out_frames))?;
        let plan = ElasticSpanPlan::new(
            [span],
            self.elastic_cursor,
            caps,
            ElasticSpanConfig::builder().build()?,
        )?;
        let seg = *plan.segments().first().ok_or(ElasticError::EmptySpanPlan)?;
        if !self.engine_primed {
            self.prime_elastic(seg.source_start(), caps)?;
        }
        let req = seg.request();
        let src_len = ovf(req.source_frames().checked_mul(self.window.channels()))?;
        self.with_scratch(|this, s| {
            this.copy_window_range(this.engine_feed_frame, &mut s.source, src_len)?;
            this.engine_mut()?
                .process(req, &s.source[..src_len], output)
        })?;
        self.engine_feed_frame = ovf(self
            .engine_feed_frame
            .checked_add(cast(req.source_frames())?))?;
        self.elastic_cursor = Some(plan.cursor());
        let (pos_num, den, step_num) = align_rational(self.cursor, step_from_speed(self.speed)?)?;
        self.cursor = (
            ovf(pos_num.checked_add(ovf(step_num.unsigned_abs().checked_mul(cast(out_frames)?))?))?,
            den,
        );
        Ok(())
    }

    fn reset_elastic_state(&mut self) -> Result<(), ElasticError> {
        self.engine_primed = false;
        self.elastic_cursor = None;
        self.engine_feed_frame = 0;
        if let Some(engine) = self.engine.as_mut() {
            engine.reset()?;
        }
        Ok(())
    }

    fn uses_elastic(&self) -> bool {
        self.pitch.keylock() || self.pitch.shift() != Semitones::DEFAULT
    }
}
