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

fn lost(requested: i64, resident: i64) -> ElasticError {
    ElasticError::SourceHistoryLost {
        requested,
        resident,
    }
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
    (p_n, p_d): (u128, NonZeroU128),
    (s_n, s_d): (i128, NonZeroU128),
) -> Result<(u128, NonZeroU128, i128), ElasticError> {
    if p_d == s_d {
        return Ok((p_n, p_d, s_n));
    }
    let den = ovf(p_d.get().checked_mul(s_d.get()).and_then(NonZeroU128::new))?;
    Ok((
        ovf(p_n.checked_mul(s_d.get()))?,
        den,
        ovf(s_n.checked_mul(cast::<u128, i128>(p_d.get())?))?,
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

    /// Borrows one whole interleaved frame at `frame`.
    /// # Errors
    /// Returns [`ElasticError`] when `frame` precedes origin or is not resident.
    pub fn frame_slice(&self, frame: i64) -> Result<SampleSlice<'_, T, P>, ElasticError> {
        let origin: i64 = cast(self.origin.ok_or(ElasticError::EmptySource)?)?;
        if frame < origin {
            return Err(lost(frame, origin));
        }
        let target: u64 = cast(frame)?;
        let idx = self
            .pages
            .partition_point(|p| p.meta().frame_range().end <= target);
        let page = self
            .pages
            .get(idx)
            .ok_or_else(|| prep_err("source not resident"))?;
        let range = page.meta().frame_range();
        if !range.contains(&target) {
            return Err(prep_err("source not resident"));
        }
        let ch = self.channels();
        let start = ovf(cast::<u64, usize>(target - range.start)?.checked_mul(ch))?;
        page.samples()
            .map_err(|_| ElasticError::SampleConversion)?
            .subslice(start..ovf(start.checked_add(ch))?)
            .ok_or_else(|| prep_err("frame exceeds page slice"))
    }

    delegate::delegate! {
        to self.pages {
            #[call(len)]
            #[must_use]
            pub fn page_count(&self) -> usize;
        }
    }

    /// Appends one contiguous typed source page without copying samples.
    /// # Errors
    /// Returns [`ElasticError`] on spec mismatch or discontinuous offset.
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

    /// Drops whole leading pages whose frames all precede `frame`.
    pub fn trim_before(&mut self, frame: u64) {
        while self
            .pages
            .front()
            .is_some_and(|p| p.meta().frame_range().end <= frame)
        {
            self.pages.pop_front();
        }
        self.origin = self.pages.front().map(|p| p.meta().frame_offset);
        if self.pages.is_empty() {
            self.end = None;
        }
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
        let last: Option<i64> = terminal
            .map(|e| cast::<u64, i64>(e).map(|v| v - 1))
            .transpose()?;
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
                    return Err(lost(-1, first));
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
    Ok(vec)
}

fn step_from_speed(speed: f64) -> Result<(i128, NonZeroU128), ElasticError> {
    const DEN: u128 = 1 << 24;
    if !speed.is_finite() || speed == 0.0 {
        return Err(ElasticError::InvalidRate(speed));
    }
    if speed == 1.0 || speed == -1.0 {
        return Ok((if speed > 0.0 { 1 } else { -1 }, NonZeroU128::MIN));
    }
    let den = ovf(NonZeroU128::new(DEN))?;
    let scaled = (speed * ovf(DEN.to_f64())?)
        .round()
        .to_i128()
        .filter(|&v| v != 0)
        .ok_or(ElasticError::InvalidRate(speed))?;
    Ok((scaled, den))
}

fn mapped_meta(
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
        frame_offset: cast(start_num / den)?,
        timestamp: ovf(span.position_at(0))?,
        end_timestamp: ovf(span.position_at(frames_u64))?,
        source_span: Some(span),
        ..AudioChunkInfo::default()
    })
}

struct ElasticState<T: SampleRepr, P: SamplePolicy<T>> {
    engine: Box<dyn ElasticEngine<Sample<T, P>>>,
    primed: bool,
    cursor: Option<ElasticCursor>,
    feed: i64,
    source: PooledVec<Sample<T, P>, 8>,
    prime: PooledVec<Sample<T, P>, 8>,
    discard: PooledVec<Sample<T, P>, 8>,
    cached: PooledVec<Sample<T, P>, 8>,
    cached_offset: usize,
    cached_len: usize,
}

impl<T: SampleRepr, P: SamplePolicy<T>> ElasticState<T, P> {
    fn drain_cached(&mut self, dst: &mut [Sample<T, P>], ch: usize) -> usize {
        let avail = self.cached_len.saturating_sub(self.cached_offset);
        let take = avail.min((dst.len() / ch) * ch);
        if take > 0 {
            dst[..take]
                .copy_from_slice(&self.cached[self.cached_offset..self.cached_offset + take]);
            self.cached_offset += take;
            if self.cached_offset == self.cached_len {
                (self.cached_offset, self.cached_len) = (0, 0);
            }
        }
        take
    }
}

/// Typed PCM warp renderer supporting exact identity, integral reverse, typed varispeed,
/// and explicit elastic boundaries without implicit float normalization.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, set)]
#[non_exhaustive]
pub struct TypedWarpRenderer<
    S,
    T: SampleRepr,
    P: SamplePolicy<T> = <T as SampleRepr>::DefaultPolicy,
> {
    #[field(get)]
    window: TypedSourceWindow<T, P>,
    pools: PoolRegion<S>,
    config: WarpConfig,
    precision_policy: ElasticPrecisionPolicy,
    speed: f64,
    pitch: Pitch,
    #[field(get, copy)]
    cursor: (u128, NonZeroU128),
    reverse_exhausted: bool,
    #[field(set(chain = false))]
    terminal_source_end: Option<u64>,
    tap_scratch: PooledVec<Sample<T, P>, 8>,
    elastic: Option<ElasticState<T, P>>,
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
        let tap_scratch =
            prepare_vec::<S, T, P>(&pools, ovf(crate::consts::SOURCE_TAPS.checked_mul(ch))?)?;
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
            elastic: None,
        };
        if r.uses_elastic() {
            r.prepare_elastic()?;
        }
        Ok(r)
    }

    #[must_use]
    pub fn capabilities(&self) -> Option<ElasticCapabilities> {
        self.uses_elastic()
            .then(|| self.elastic.as_ref().map(|e| e.engine.capabilities()))
            .flatten()
    }

    /// Drains terminal elastic audio into `output`, preserving delay and drain accounting.
    /// # Errors
    /// Returns [`ElasticError`] when the active engine rejects the drain buffer.
    pub fn flush(&mut self, output: &mut [Sample<T, P>]) -> Result<ElasticDrain, ElasticError> {
        let ch = self.window.channels();
        whole_frames(output.len(), ch)?;
        if !self.uses_elastic() {
            return Ok(ElasticDrain::new(0, true));
        }
        let Some(el) = self.elastic.as_mut().filter(|e| e.primed) else {
            return Ok(ElasticDrain::new(0, true));
        };
        let copied = el.drain_cached(output, ch);
        if copied == output.len() && copied > 0 {
            return Ok(ElasticDrain::new(copied / ch, false));
        }
        let drain = el.engine.flush(&mut output[copied..])?;
        Ok(ElasticDrain::new(
            copied / ch + drain.frames(),
            drain.complete(),
        ))
    }

    delegate::delegate! {
        to self.window {
            /// Drops whole resident pages wholly preceding `frame`.
            #[call(trim_before)]
            pub fn retire_before(&mut self, frame: u64);
            /// Appends one contiguous typed source page without copying or converting samples.
            /// # Errors
            /// Returns [`ElasticError`] on spec mismatch or discontinuous source offset.
            pub fn push_page(&mut self, chunk: Chunk<T, P>) -> Result<(), ElasticError>;
        }
    }

    /// Renders `output_frames` into a pooled typed [`Chunk`].
    /// # Errors
    /// Returns [`ElasticError`] when frames are missing, exhausted, or rejected.
    pub fn render_frames(&mut self, output_frames: usize) -> Result<Chunk<T, P>, ElasticError> {
        let samples = ovf(output_frames.checked_mul(self.window.channels()))?;
        let mut output = prepare_vec::<S, T, P>(&self.pools, samples)?;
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
            return Err(lost(-1, resident));
        }
        let start = self.cursor;
        let spec = self.window.spec();
        let step = step_from_speed(self.speed)?;
        let step_abs = step.0.unsigned_abs();
        let mut map_start = start;
        if self.uses_elastic() {
            self.render_elastic(out_frames, output)?;
        } else {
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
                let (s_num, den, s_step) = align_rational(start, step)?;
                let back = ovf(s_step
                    .unsigned_abs()
                    .checked_mul(cast::<usize, u128>(out_frames - 1)?))?;
                map_start = (s_num.saturating_sub(back), den);
            }
        }
        mapped_meta(spec, map_start, (step_abs, step.1), out_frames)
    }

    /// Moves the source cursor to exact integer `frame` and resets elastic priming state.
    /// # Errors
    /// Returns [`ElasticError`] if the active elastic engine fails to reset.
    pub fn seek(&mut self, frame: u64) -> Result<(), ElasticError> {
        (self.cursor, self.reverse_exhausted) = ((u128::from(frame), NonZeroU128::MIN), false);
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
            let factor = self.pitch.factor(self.speed.abs());
            let apply = match self.elastic.as_mut() {
                Some(el) => el.engine.set_pitch(factor),
                None => self.prepare_elastic(),
            };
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
            if let Some(el) = self.elastic.as_mut() {
                el.engine.set_pitch(factor)?;
            }
        }
        self.speed = speed;
        if speed > 0.0 {
            self.reverse_exhausted = false;
        }
        if prev.is_sign_negative() != speed.is_sign_negative()
            || (self.uses_elastic() && prev.to_bits() != speed.to_bits())
        {
            self.reset_elastic_state()?;
        }
        Ok(())
    }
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
    fn check_window_range(&self, start: i64, frames: usize) -> Result<(), ElasticError> {
        if frames == 0 {
            return Ok(());
        }
        let origin = self.window.origin().ok_or(ElasticError::EmptySource)?;
        let (o64, e64): (i64, i64) = (
            cast(origin)?,
            cast(self.window.end().ok_or(ElasticError::EmptySource)?)?,
        );
        if start < o64 && !(origin == 0 && start < 0) {
            return Err(lost(start, o64));
        }
        let hi = ovf(start.checked_add(cast(frames)?))?;
        let eof: Option<i64> = self.terminal_source_end.map(cast).transpose()?;
        if eof.map_or(hi, |e| hi.min(e)) > e64 {
            return Err(prep_err("source not resident"));
        }
        Ok(())
    }

    fn copy_window_range(
        &self,
        start: i64,
        dst: &mut [Sample<T, P>],
        len: usize,
    ) -> Result<(), ElasticError> {
        let dst = dst.get_mut(..len).ok_or(ElasticError::PoolCapacity)?;
        let silence = Sample::<T, P>::silence().map_err(|_| ElasticError::SampleConversion)?;
        let origin = self.window.origin().ok_or(ElasticError::EmptySource)?;
        let origin_i64: i64 = cast(origin)?;
        let eof_i64: Option<i64> = self.terminal_source_end.map(cast).transpose()?;
        for (i, slot) in dst.chunks_exact_mut(self.window.channels()).enumerate() {
            let frame = ovf(start.checked_add(cast(i)?))?;
            if (frame < 0 && origin == 0) || eof_i64.is_some_and(|eof| frame >= eof) {
                slot.fill(silence);
            } else if frame < origin_i64 {
                return Err(lost(frame, origin_i64));
            } else {
                slot.copy_from_slice(&self.window.frame_slice(frame)?);
            }
        }
        Ok(())
    }

    fn prepare_elastic(&mut self) -> Result<(), ElasticError> {
        if !self
            .config
            .backend()
            .capabilities()
            .contains(BackendCapabilities::KEYLOCK)
        {
            return Err(prep_err("backend lacks keylock support"));
        }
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
        let (li, lo) = (caps.latency().first(), caps.latency().second());
        let max_rate = caps.rate_envelope().max_source_frames_per_output();
        let warm = ovf((ovf(lo.to_f64())? * max_rate).ceil().to_usize())?;
        let pkt = caps
            .max_output_frames()
            .min(crate::consts::NATIVE_PACKET_FRAMES);
        let alloc = |f: usize| prepare_vec::<S, T, P>(&self.pools, ovf(f.checked_mul(ch))?);
        self.elastic = Some(ElasticState {
            engine,
            primed: false,
            cursor: None,
            feed: 0,
            source: alloc(caps.max_source_frames().max(warm))?,
            prime: alloc(ovf(li.checked_add(li))?)?,
            discard: alloc(lo)?,
            cached: alloc(pkt)?,
            cached_offset: 0,
            cached_len: 0,
        });
        Ok(())
    }

    fn warm_in_frames(&self, lat_out: usize) -> Result<usize, ElasticError> {
        Ok((ovf(lat_out.to_f64())? * self.speed)
            .round()
            .to_usize()
            .unwrap_or(1)
            .max(1))
    }

    fn elastic_packet_out(&self, caps: ElasticCapabilities) -> Result<usize, ElasticError> {
        let src = self
            .config
            .source_block_frames()
            .get()
            .min(caps.max_source_frames());
        let out = crate::consts::NATIVE_PACKET_FRAMES.min(caps.max_output_frames());
        let by_src = (ovf(src.saturating_sub(1).to_f64())? / self.speed)
            .floor()
            .to_usize()
            .unwrap_or(0)
            .min(out);
        if by_src > 0 {
            return Ok(by_src);
        }
        caps.rate_envelope()
            .largest_request_at(self.speed, src, out)
            .as_ref()
            .map(ElasticRequest::output_frames)
            .ok_or(ElasticError::InvalidRate(self.speed))
    }

    fn plan_packet(
        &self,
        cursor: Option<ElasticCursor>,
        packet_out: usize,
        caps: ElasticCapabilities,
    ) -> Result<(ElasticRequest, i64, ElasticCursor), ElasticError> {
        let start = match cursor {
            Some(c) => c.continuous(),
            None => ovf(self.cursor.0.to_f64())? / ovf(self.cursor.1.get().to_f64())?,
        };
        let span = ElasticSpan::try_from((
            start..start + ovf(packet_out.to_f64())? * self.speed,
            packet_out,
        ))?;
        let plan =
            ElasticSpanPlan::new([span], cursor, caps, ElasticSpanConfig::builder().build()?)?;
        let seg = *plan.segments().first().ok_or(ElasticError::EmptySpanPlan)?;
        Ok((seg.request(), seg.source_start(), plan.cursor()))
    }

    fn copy_prime_inputs(
        &self,
        el: &mut ElasticState<T, P>,
        cue: i64,
        lat_in: usize,
        warm_in: usize,
    ) -> Result<(usize, usize), ElasticError> {
        let ch = self.window.channels();
        let lat_in_i64: i64 = cast(lat_in)?;
        let (h, w) = (ovf(lat_in.checked_mul(ch))?, ovf(warm_in.checked_mul(ch))?);
        let (hist, look) = el
            .prime
            .get_mut(..ovf(h.checked_add(h))?)
            .ok_or(ElasticError::PoolCapacity)?
            .split_at_mut(h);
        self.copy_window_range(cue - lat_in_i64, hist, h)?;
        self.copy_window_range(cue, look, h)?;
        self.copy_window_range(cue + lat_in_i64, &mut el.source, w)?;
        Ok((h, w))
    }

    fn prime_elastic(
        &self,
        el: &mut ElasticState<T, P>,
        cue: i64,
        caps: ElasticCapabilities,
    ) -> Result<(), ElasticError> {
        let (lat_in, lat_out) = (caps.latency().first(), caps.latency().second());
        if lat_in == 0 && lat_out == 0 {
            (el.feed, el.primed) = (cue, true);
            return Ok(());
        }
        let warm_in = self.warm_in_frames(lat_out)?;
        let (h, w) = self.copy_prime_inputs(el, cue, lat_in, warm_in)?;
        let d = ovf(lat_out.checked_mul(self.window.channels()))?;
        let discard = el.discard.get_mut(..d).ok_or(ElasticError::PoolCapacity)?;
        let (hist, look) = el.prime[..h * 2].split_at(h);
        el.engine.prime(
            ElasticRequest::new(warm_in, lat_out)?,
            hist,
            look,
            &el.source[..w],
            discard,
        )?;
        (el.feed, el.primed) = (ovf(cue.checked_add(cast(lat_in + warm_in)?))?, true);
        Ok(())
    }

    fn preflight_elastic(
        &self,
        el: &ElasticState<T, P>,
        out_frames: usize,
        packet_out: usize,
        caps: ElasticCapabilities,
    ) -> Result<(), ElasticError> {
        let avail = el.cached_len.saturating_sub(el.cached_offset) / self.window.channels();
        let (mut sc, mut sf, mut sp) = (el.cursor, el.feed, el.primed);
        let (li, lo) = (caps.latency().first(), caps.latency().second());
        for _ in 0..out_frames.saturating_sub(avail).div_ceil(packet_out) {
            let (req, cue, nc) = self.plan_packet(sc, packet_out, caps)?;
            if !sp {
                let warm = if li + lo > 0 {
                    let w = self.warm_in_frames(lo)?;
                    let span = ovf(li.checked_add(li).and_then(|v| v.checked_add(w)))?;
                    self.check_window_range(cue - cast::<usize, i64>(li)?, span)?;
                    w
                } else {
                    0
                };
                (sf, sp) = (ovf(cue.checked_add(cast(li + warm)?))?, true);
            }
            self.check_window_range(sf, req.source_frames())?;
            (sf, sc) = (ovf(sf.checked_add(cast(req.source_frames())?))?, Some(nc));
        }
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
        let mut el = self
            .elastic
            .take()
            .ok_or_else(|| prep_err("engine unavailable"))?;
        let res = (|| {
            let caps = el.engine.capabilities();
            if !caps.rate_envelope().contains_rate(self.speed) {
                return Err(ElasticError::InvalidRate(self.speed));
            }
            let ch = self.window.channels();
            let packet_out = self.elastic_packet_out(caps)?;
            self.preflight_elastic(&el, out_frames, packet_out, caps)?;
            let mut written = 0;
            while written < output.len() {
                let taken = el.drain_cached(&mut output[written..], ch);
                if taken > 0 {
                    written += taken;
                    continue;
                }
                let (req, cue, nc) = self.plan_packet(el.cursor, packet_out, caps)?;
                if !el.primed {
                    self.prime_elastic(&mut el, cue, caps)?;
                }
                let (src_len, out_len) = (
                    ovf(req.source_frames().checked_mul(ch))?,
                    ovf(packet_out.checked_mul(ch))?,
                );
                self.copy_window_range(el.feed, &mut el.source, src_len)?;
                let dst = el
                    .cached
                    .get_mut(..out_len)
                    .ok_or(ElasticError::PoolCapacity)?;
                el.engine.process(req, &el.source[..src_len], dst)?;
                (el.cached_offset, el.cached_len) = (0, out_len);
                (el.feed, el.cursor) = (
                    ovf(el.feed.checked_add(cast(req.source_frames())?))?,
                    Some(nc),
                );
            }
            Ok(())
        })();
        self.elastic = Some(el);
        res?;
        let (pos_num, den, step_num) = align_rational(self.cursor, step_from_speed(self.speed)?)?;
        let adv = ovf(step_num.unsigned_abs().checked_mul(cast(out_frames)?))?;
        self.cursor = (ovf(pos_num.checked_add(adv))?, den);
        Ok(())
    }

    fn reset_elastic_state(&mut self) -> Result<(), ElasticError> {
        if let Some(el) = self.elastic.as_mut() {
            (
                el.primed,
                el.cursor,
                el.feed,
                el.cached_offset,
                el.cached_len,
            ) = (false, None, 0, 0, 0);
            el.engine.reset()?;
        }
        Ok(())
    }

    fn uses_elastic(&self) -> bool {
        self.pitch.keylock() || self.pitch.shift() != Semitones::DEFAULT
    }
}
