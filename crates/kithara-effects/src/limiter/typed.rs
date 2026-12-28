use std::{
    f64::consts::PI,
    fmt,
    marker::PhantomData,
    mem,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_bufpool::{ByteBuffer, HasPool, PoolError, PoolRegion};
use kithara_dsp::{StatefulSample, param::SmoothedParam64};
use kithara_signal::Sample;
use num_traits::{FromBytes, ToBytes, ToPrimitive};

use super::{
    Ceiling, CeilingGlide, LimiterConfig, LimiterControls, LimiterError, LowestGain,
    parameters::parameter_domains,
};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, FxSlotParam, TypedSlot,
    consts::{
        LIMITER_DEQUE_ENTRY_BYTES as ENTRY, LIMITER_DETECTOR_CHANNELS as CH,
        LIMITER_DETECTOR_HALF_WIDTH as HALF, LIMITER_DETECTOR_PHASES as PHASES,
        LIMITER_DETECTOR_TAPS as TAPS, LIMITER_TRANSITION, LIMITER_UNITY_EPSILON, MS_PER_SEC,
        STEREO,
    },
    deck_effect::stereo_frame_count,
    dsp::{Ring, WorkingHistory, full_scale},
};

#[derive(Debug)]
struct MaxWindow {
    bytes: ByteBuffer,
    max_len: usize,
    win: usize,
    head: usize,
    len_q: usize,
    seq: u64,
}

impl MaxWindow {
    fn try_new<S: HasPool<u8>>(prepared: usize, pools: &PoolRegion<S>) -> Result<Self, PoolError> {
        let ovf = |elements, element_size| PoolError::CapacityOverflow {
            elements,
            element_size,
        };
        let max_len = prepared.checked_add(1).ok_or_else(|| ovf(prepared, 1))?;
        let len = max_len
            .checked_mul(ENTRY)
            .ok_or_else(|| ovf(max_len, ENTRY))?;
        Ok(Self {
            bytes: pools.get_with_len::<u8>(len)?,
            max_len,
            win: 1,
            head: 0,
            len_q: 0,
            seq: 0,
        })
    }
    fn set_len(&mut self, len: usize) -> bool {
        if len == 0 || len > self.max_len {
            return false;
        }
        (self.win, self.head, self.len_q, self.seq) = (len, 0, 0, 0);
        true
    }
    fn read(&self, idx: usize) -> (u64, f64) {
        let (s, m) = (idx * ENTRY, idx * ENTRY + size_of::<u64>());
        let (mut seq, mut peak) = ([0_u8; size_of::<u64>()], [0_u8; size_of::<f64>()]);
        seq.copy_from_slice(&self.bytes[s..m]);
        peak.copy_from_slice(&self.bytes[m..m + size_of::<f64>()]);
        (u64::from_ne_bytes(seq), f64::from_ne_bytes(peak))
    }
    fn write(&mut self, idx: usize, seq: u64, peak: f64) {
        let (s, m) = (idx * ENTRY, idx * ENTRY + size_of::<u64>());
        self.bytes[s..m].copy_from_slice(&seq.to_ne_bytes());
        self.bytes[m..m + size_of::<f64>()].copy_from_slice(&peak.to_ne_bytes());
    }
    fn push(&mut self, peak: f64) -> f64 {
        let span = self.win.to_u64().unwrap_or(u64::MAX);
        while self.len_q > 0 && self.read((self.head + self.len_q - 1) % self.max_len).1 <= peak {
            self.len_q -= 1;
        }
        while self.len_q > 0 && self.read(self.head).0.saturating_add(span) <= self.seq {
            self.head = (self.head + 1) % self.max_len;
            self.len_q -= 1;
        }
        self.write((self.head + self.len_q) % self.max_len, self.seq, peak);
        self.len_q += 1;
        let front = self.read(self.head).1;
        self.seq = self.seq.wrapping_add(1);
        front
    }
}

/// Stereo-linked peak limiter on unpacked [`StatefulSample::History`] planes.
/// Detector, window and envelope run in `f64`. Unity gain leaves samples unchanged.
#[non_exhaustive]
pub struct TypedLimiter<T: StatefulSample> {
    config: LimiterConfig,
    taps: [[f64; TAPS]; PHASES - 1],
    history: [[f64; HALF + 1]; CH],
    shared_peak: [f64; CH],
    shared_valid: bool,
    envelope: f64,
    release: f64,
    channels: usize,
    prepared: usize,
    latency: usize,
    delay: Option<Ring<T, CH>>,
    window: MaxWindow,
    glide: CeilingGlide,
    bypass: SmoothedParam64,
    lowest: f32,
    restarted: bool,
    quiet: usize,
    parameters: [FxParamDescriptor; 1],
    sample: PhantomData<fn() -> T>,
}

impl<T: StatefulSample> fmt::Debug for TypedLimiter<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedLimiter")
            .field("latency", &self.latency)
            .field("channels", &self.channels)
            .field("envelope", &self.envelope)
            .finish_non_exhaustive()
    }
}

impl<T: StatefulSample> TypedLimiter<T>
where
    T::History: WorkingHistory + Send + ToBytes + FromBytes<Bytes: Default>,
{
    /// Builds a limiter for `channels` at `sample_rate` with storage for `max_rate`.
    /// # Errors
    /// Returns [`LimiterError::Channels`], [`LimiterError::Latency`] or [`LimiterError::Pool`].
    pub fn try_new<S: HasPool<u8>>(
        sample_rate: NonZeroU32,
        max_rate: NonZeroU32,
        channels: NonZeroUsize,
        config: LimiterConfig,
        pools: &PoolRegion<S>,
    ) -> Result<Self, LimiterError> {
        if channels.get() > CH {
            return Err(LimiterError::Channels {
                channels: channels.get(),
                limit: CH,
            });
        }
        let (prepared, latency) = (
            config.latency_frames(max_rate),
            config.latency_frames(sample_rate),
        );
        if latency > prepared {
            return Err(LimiterError::Latency {
                sample_rate,
                frames: latency,
                prepared,
            });
        }
        let mut window = MaxWindow::try_new(prepared, pools)?;
        let _ = window.set_len(latency.saturating_add(1));
        let delay = NonZeroUsize::new(prepared)
            .map(|cap| Ring::try_new(cap, pools))
            .transpose()?;
        Ok(Self {
            config,
            taps: detector_taps(),
            history: [[0.0; HALF + 1]; CH],
            shared_peak: [0.0; CH],
            shared_valid: false,
            envelope: 1.0,
            release: release_coeff(config, sample_rate),
            channels: channels.get(),
            prepared,
            latency,
            delay,
            window,
            glide: CeilingGlide::new(config.ceiling(), sample_rate),
            bypass: SmoothedParam64::new(0.0, 1.0, LIMITER_TRANSITION, sample_rate),
            lowest: 1.0,
            restarted: false,
            quiet: latency + HALF + 1,
            parameters: [parameter_domains()],
            sample: PhantomData,
        })
    }
    /// Retunes to `sample_rate` inside storage from [`try_new`](Self::try_new).
    /// # Errors
    /// Returns [`LimiterError::Latency`] when latency exceeds prepared storage.
    pub fn retune(&mut self, sample_rate: NonZeroU32) -> Result<(), LimiterError> {
        let frames = self.config.latency_frames(sample_rate);
        if frames > self.prepared || !self.window.set_len(frames.saturating_add(1)) {
            return Err(LimiterError::Latency {
                sample_rate,
                frames,
                prepared: self.prepared,
            });
        }
        self.latency = frames;
        self.release = release_coeff(self.config, sample_rate);
        self.glide.retune(sample_rate);
        self.bypass.update_sample_rate(sample_rate);
        self.reset();
        Ok(())
    }
    /// Limits planar `channels` in place. Controls apply from `from` onward.
    pub fn process_planar<I>(&mut self, channels: &mut [&mut [T::History]], controls: I)
    where
        I: IntoIterator<Item = LimiterControls>,
        I::IntoIter: Clone,
    {
        let frames = channels.iter().map(|c| c.len()).min().unwrap_or(0);
        let scale = full_scale::<T>();
        let mut controls = controls.into_iter().peekable();
        self.shared_valid = false;
        for frame in 0..frames {
            while let Some(c) = controls.next_if(|c| c.from <= frame) {
                self.set_ceiling(c.ceiling);
                self.set_enabled(c.enabled);
            }
            self.limit_frame(channels, frame, scale);
        }
        for c in controls {
            self.set_ceiling(c.ceiling);
            self.set_enabled(c.enabled);
        }
    }
    /// Moves the ceiling toward `ceiling` from the next frame.
    pub fn set_ceiling(&mut self, ceiling: Ceiling) {
        self.glide.set(ceiling);
    }
    /// Switches limiting on or off over the limiter transition time.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.bypass.set_value(if enabled { 0.0 } else { 1.0 });
    }
    /// Lowest gain since the last call, or since the switch last rested off.
    #[must_use]
    pub fn take_lowest_gain(&mut self) -> LowestGain {
        let lowest = mem::replace(&mut self.lowest, 1.0);
        if mem::take(&mut self.restarted) {
            LowestGain::Restarted(lowest)
        } else {
            LowestGain::Continued(lowest)
        }
    }
    /// Clears detector, delay, window and envelope, then snaps controls.
    pub fn reset(&mut self) {
        (
            self.envelope,
            self.history,
            self.shared_peak,
            self.shared_valid,
        ) = (1.0, [[0.0; HALF + 1]; CH], [0.0; CH], false);
        if let Some(delay) = &mut self.delay {
            delay.reset();
        }
        let _ = self.window.set_len(self.latency.saturating_add(1));
        self.glide.finish();
        self.bypass.reset_to_target();
        self.end_interval_if_off();
        self.quiet = self.latency + HALF + 1;
    }
    /// Frames the output trails the input at the current rate.
    #[must_use]
    pub const fn latency(&self) -> usize {
        self.latency
    }
    /// Whether silent input stays silent with settled ceiling, switch and envelope.
    #[must_use]
    pub fn is_tail_exhausted(&self) -> bool {
        self.envelope == 1.0
            && self.glide.settled_f64().is_some()
            && self.bypass.has_settled()
            && self.quiet >= self.latency + HALF + 1
    }
    fn end_interval_if_off(&mut self) {
        if self.bypass.has_settled() && self.bypass.current_value() == 1.0 {
            (self.lowest, self.restarted) = (1.0, true);
        }
    }
    fn limit_frame(&mut self, channels: &mut [&mut [T::History]], frame: usize, scale: f64) {
        let count = channels.len().min(self.channels);
        let (mut inputs, mut peak) = ([T::ZERO; CH], 0.0_f64);
        for (i, ch) in channels.iter_mut().enumerate().take(count) {
            let x = ch[frame].sanitize_working();
            ch[frame] = x;
            inputs[i] = x;
            peak = peak
                .max(unit(x, scale).abs())
                .max(self.advance_detector(ch, i, frame, scale));
        }
        for (i, &x) in inputs.iter().enumerate().take(count) {
            self.history[i].copy_within(1.., 0);
            self.history[i][HALF] = unit(x, scale);
        }
        self.shared_valid = true;
        let window_peak = self.window.push(peak);
        if self.latency > 0
            && let Some(delay) = &mut self.delay
        {
            let delayed = delay.behind(self.latency);
            delay.write(inputs);
            for (ch, &sample) in channels[..count].iter_mut().zip(&delayed[..count]) {
                ch[frame] = sample;
            }
        }
        let applied = self.step_gain(window_peak);
        if applied < 1.0 {
            self.lowest = self.lowest.min(applied.to_f32().unwrap_or(1.0));
            let coeff = T::coefficient(applied).ok();
            for ch in channels.iter_mut().take(count) {
                ch[frame] = coeff
                    .and_then(|g| T::weighted(&[ch[frame]], &[g]).ok())
                    .unwrap_or(T::ZERO);
            }
        }
        self.quiet = if peak != 0.0 {
            0
        } else {
            self.quiet.saturating_add(1)
        };
        self.end_interval_if_off();
    }
    fn step_gain(&mut self, peak: f64) -> f64 {
        let ceiling = self
            .glide
            .settled_f64()
            .unwrap_or_else(|| self.glide.step_f64());
        let target = if peak > ceiling { ceiling / peak } else { 1.0 };
        self.envelope = (1.0 - self.envelope)
            .mul_add(-self.release, 1.0)
            .min(target);
        if target == 1.0 && 1.0 - self.envelope <= LIMITER_UNITY_EPSILON {
            self.envelope = 1.0;
        }
        if !self.bypass.has_settled() {
            self.bypass.next_smoothed();
            self.bypass.settle();
        }
        let share = self.bypass.current_value();
        if share >= 1.0 || self.envelope == 1.0 {
            1.0
        } else {
            (1.0 - self.envelope).mul_add(share, self.envelope)
        }
    }
    fn advance_detector(
        &mut self,
        block: &[T::History],
        ch: usize,
        frame: usize,
        scale: f64,
    ) -> f64 {
        let ahead = self.isp(block, ch, frame, 0, scale);
        let behind = if self.shared_valid {
            self.shared_peak[ch]
        } else {
            self.isp(block, ch, frame, 1, scale)
        };
        self.shared_peak[ch] = ahead;
        ahead.max(behind)
    }
    fn isp(&self, block: &[T::History], ch: usize, frame: usize, shift: usize, scale: f64) -> f64 {
        let history = &self.history[ch];
        self.taps.iter().fold(0.0, |peak, branch| {
            let sum = branch.iter().enumerate().fold(0.0, |s, (tap, coeff)| {
                let sample = if tap < HALF + shift {
                    history.get(tap + 1 - shift).copied().unwrap_or(0.0)
                } else {
                    let idx = frame.saturating_add(tap - HALF - shift);
                    block
                        .get(idx)
                        .or_else(|| block.last())
                        .copied()
                        .map_or(0.0, |v| unit(v, scale))
                };
                coeff.mul_add(sample, s)
            });
            peak.max(sum.abs())
        })
    }
}

impl<T> DeckEffect<Sample<T>> for TypedLimiter<T>
where
    T: StatefulSample,
    T::History: WorkingHistory + Send + ToBytes + FromBytes<Bytes: Default>,
{
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }
    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        if stereo_frame_count(input, &wet).is_none() {
            wet.into_iter().for_each(|p| p.fill(T::ZERO));
            return;
        }
        let [left, right] = wet;
        left.copy_from_slice(input[0]);
        right.copy_from_slice(input[1]);
        self.process_planar(&mut [left, right], []);
    }
    fn reset(&mut self) {
        Self::reset(self);
    }
    fn set(&mut self, change: FxParamChange) {
        if change.index == 0
            && self
                .parameters
                .first()
                .is_some_and(|d| d.contains(change.value))
            && let Some(ceiling) = change.value.to_f32().and_then(Ceiling::checked)
        {
            self.set_ceiling(ceiling);
        }
    }
    fn tail_exhausted(&self) -> bool {
        self.is_tail_exhausted()
    }
    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        let _ = self.retune(sample_rate);
    }
}

impl<S: HasPool<u8>, T> FxSlot<S, Sample<T>> for TypedSlot<T, LimiterConfig>
where
    T: StatefulSample,
    T::History: WorkingHistory + Send + ToBytes + FromBytes<Bytes: Default>,
{
    fn parameters(&self) -> Vec<FxSlotParam> {
        FxSlotParam::from_domains(
            [parameter_domains()],
            [f64::from(f32::from(self.config.ceiling()))],
        )
    }
    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<Sample<T>>>, FxPrepareError> {
        Ok(Box::new(TypedLimiter::<T>::try_new(
            rate,
            max_rate,
            STEREO,
            self.config,
            pools,
        )?))
    }
}

fn release_coeff(config: LimiterConfig, rate: NonZeroU32) -> f64 {
    let ms = f64::from(f32::from(config.release_ms())) / f64::from(MS_PER_SEC);
    (-1.0 / (ms * f64::from(rate.get()))).exp()
}

fn detector_taps() -> [[f64; TAPS]; PHASES - 1] {
    let (half, phases) = (HALF.to_f64().unwrap_or(1.0), PHASES.to_f64().unwrap_or(1.0));
    std::array::from_fn(|phase| {
        let frac = phase.saturating_add(1).to_f64().unwrap_or(0.0) / phases;
        std::array::from_fn(|tap| {
            let d = frac - (tap.to_f64().unwrap_or(0.0) - half);
            if d.abs() < f64::EPSILON {
                return 1.0;
            }
            let arg = PI * d;
            arg.sin() / arg * (0.5 * (1.0 + (arg / half).cos()))
        })
    })
}

fn unit<H: WorkingHistory>(sample: H, scale: f64) -> f64 {
    sample
        .to_unit_f64(scale)
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}
