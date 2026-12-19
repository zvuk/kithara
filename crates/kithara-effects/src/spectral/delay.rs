use std::{
    fmt,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use kithara_dsp::{
    last_loud,
    spectrum::{Fft, FftLen, ShortTime, SpectrumError},
};
use num_traits::ToPrimitive;

use super::{Longest, SpectralDelayConfig, Tilt, parameters::SpectralParam};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit,
    deck_effect::checked_domains, delay::Feedback,
};

const LOG_HZ_MIN: f64 = 40.0;
const LOG_HZ_MAX: f64 = 16_000.0;
const TAIL_FLOOR: f64 = 1e-6;

/// Why a spectral delay could not be prepared or a buffer shape or parameter was refused.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SpectralDelayError {
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Spectrum(#[from] SpectrumError),
    #[error("spectral delay geometry is not representable at {0} Hz")]
    Geometry(NonZeroU32),
    #[error("spectral delay input and wet output must have the same stereo frame count")]
    Shape,
    #[error("spectral delay parameter {index} rejects value {value}")]
    Parameter { index: usize, value: f64 },
    #[error("spectral delay parameter bounds do not form valid native domains")]
    ParameterDomain,
    #[error("spectral delay longest delay exceeds the prepared maximum")]
    DelayRange,
}

struct Channel {
    kernel: ShortTime,
    re: SampleBuffer,
    im: SampleBuffer,
    write: usize,
}

/// Prepared stereo wet spectral delay: each bin echoes after its own hop depth.
pub struct SpectralDelay {
    left: Channel,
    right: Channel,
    depth: SampleBuffer,
    fft_len: FftLen,
    hops: NonZeroUsize,
    sample_rate: NonZeroU32,
    max_rate: NonZeroU32,
    max_delay: Longest,
    longest: Longest,
    tilt: Tilt,
    feedback: Feedback,
    parameters: [FxParamDescriptor; 3],
    tail_bound: u64,
    tail_age: u64,
}

impl<S: HasPool<f32>> crate::FxSlot<S> for SpectralDelayConfig {
    fn parameters(&self) -> Vec<crate::FxSlotParam> {
        let domains =
            parameter_domains(self.max_delay()).expect("spectral delay parameter domains");
        let vals = [
            f64::from(self.longest()),
            f64::from(f32::from(self.tilt())),
            f64::from(f32::from(self.feedback())),
        ];
        crate::FxSlotParam::from_domains(domains, vals)
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, crate::FxPrepareError> {
        Ok(Box::new(SpectralDelay::new(rate, max_rate, *self, pools)?))
    }
}

impl SpectralDelay {
    /// Prepares stereo spectral history for every rate up to `max_rate`.
    ///
    /// # Errors
    /// Refuses a maximum rate below `rate`, a longest delay above the prepared
    /// maximum, unavailable pool storage, a failed FFT, or invalid domains.
    pub fn new<S: HasPool<f32>>(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: SpectralDelayConfig,
        pools: &PoolRegion<S>,
    ) -> Result<Self, SpectralDelayError> {
        if max_rate < rate {
            return Err(SpectralDelayError::Geometry(max_rate));
        }
        if f64::from(config.longest()) > f64::from(config.max_delay()) {
            return Err(SpectralDelayError::DelayRange);
        }
        let fft_len = config.fft_len();
        let hop = hop_frames(fft_len);
        let hops = history_hops(config.max_delay(), max_rate, hop, max_rate)?;
        let bins = fft_len.bins();
        let plane = hops
            .get()
            .checked_mul(bins)
            .ok_or(SpectralDelayError::Geometry(max_rate))?;
        let parameters = parameter_domains(config.max_delay())?;
        let mut delay = Self {
            left: Channel::new(fft_len, plane, pools)?,
            right: Channel::new(fft_len, plane, pools)?,
            depth: zeroed(pools, bins)?,
            fft_len,
            hops,
            sample_rate: rate,
            max_rate,
            max_delay: config.max_delay(),
            longest: config.longest(),
            tilt: config.tilt(),
            feedback: config.feedback(),
            parameters,
            tail_bound: 0,
            tail_age: 0,
        };
        delay.rebuild_depths()?;
        delay.tail_bound = delay.declared_tail()?;
        delay.tail_age = delay.tail_bound;
        Ok(delay)
    }

    /// Prepared native domains in longest, tilt and feedback order.
    #[must_use]
    pub fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    /// Analysis-window latency in frames.
    #[must_use]
    pub const fn latency(&self) -> usize {
        self.fft_len.get()
    }

    /// Writes the stereo wet spectral delay across arbitrary block partitions.
    ///
    /// # Errors
    /// [`SpectralDelayError::Shape`] when frame counts differ; no signal or
    /// state is modified on refusal.
    pub fn process(
        &mut self,
        input: [&[f32]; 2],
        wet: [&mut [f32]; 2],
    ) -> Result<(), SpectralDelayError> {
        let frames =
            crate::deck_effect::stereo_frame_count(input, &wet).ok_or(SpectralDelayError::Shape)?;
        let [in_left, in_right] = input;
        let [out_left, out_right] = wet;
        let mut cursor = 0;
        while cursor < frames {
            if self.tail_exhausted() {
                let offset = in_left[cursor..]
                    .iter()
                    .zip(&in_right[cursor..])
                    .position(|(&left, &right)| left != 0.0 || right != 0.0)
                    .unwrap_or(frames - cursor);
                let start = cursor + offset;
                out_left[cursor..start].fill(0.0);
                out_right[cursor..start].fill(0.0);
                cursor = start;
                if cursor == frames {
                    break;
                }
                self.tail_age = 0;
            }
            let remaining = self.tail_bound - self.tail_age;
            let count = remaining
                .min(
                    (frames - cursor)
                        .to_u64()
                        .ok_or(SpectralDelayError::Shape)?,
                )
                .to_usize()
                .ok_or(SpectralDelayError::Shape)?;
            let end = cursor + count;
            let span = [&in_left[cursor..end], &in_right[cursor..end]];
            let last = span.iter().filter_map(|plane| last_loud(plane, 0.0)).max();
            let feedback = f32::from(self.feedback);
            self.left
                .process(span[0], &mut out_left[cursor..end], &self.depth, feedback)?;
            self.right
                .process(span[1], &mut out_right[cursor..end], &self.depth, feedback)?;
            self.advance_tail(last, count)?;
            if self.tail_exhausted() {
                self.reset_history();
            }
            cursor = end;
        }
        Ok(())
    }

    /// Moves the running delay to `sample_rate` inside prepared storage.
    ///
    /// # Errors
    /// [`SpectralDelayError::Geometry`] when `sample_rate` exceeds `max_rate`,
    /// leaving the running state unchanged.
    pub fn retune(&mut self, sample_rate: NonZeroU32) -> Result<(), SpectralDelayError> {
        if sample_rate > self.max_rate {
            return Err(SpectralDelayError::Geometry(sample_rate));
        }
        if sample_rate == self.sample_rate {
            return Ok(());
        }
        let was_exhausted = self.tail_exhausted();
        self.sample_rate = sample_rate;
        self.rebuild_depths()?;
        self.tail_bound = self.declared_tail()?;
        if was_exhausted {
            self.tail_age = self.tail_bound;
        } else {
            self.restart_tail();
        }
        Ok(())
    }

    /// Applies a native parameter from the next frame while keeping history.
    ///
    /// # Errors
    /// Refuses undeclared indices, values outside their ranged domains, or a
    /// longest delay above the prepared maximum.
    pub fn set(&mut self, change: FxParamChange) -> Result<(), SpectralDelayError> {
        let invalid = || SpectralDelayError::Parameter {
            index: change.index,
            value: change.value,
        };
        if !self
            .parameters
            .get(change.index)
            .is_some_and(|domain| domain.contains(change.value))
        {
            return Err(invalid());
        }
        let was_exhausted = self.tail_exhausted();
        let param = SpectralParam::try_from(change.index).map_err(|()| invalid())?;
        match param {
            SpectralParam::Longest => {
                let longest = Longest::checked(change.value).ok_or_else(invalid)?;
                if f64::from(longest) > f64::from(self.max_delay) {
                    return Err(invalid());
                }
                self.longest = longest;
                self.rebuild_depths()?;
            }
            SpectralParam::Tilt => {
                self.tilt = change
                    .value
                    .to_f32()
                    .and_then(Tilt::checked)
                    .ok_or_else(invalid)?;
                self.rebuild_depths()?;
            }
            SpectralParam::Feedback => {
                self.feedback = change
                    .value
                    .to_f32()
                    .and_then(Feedback::checked)
                    .ok_or_else(invalid)?;
            }
        }
        self.tail_bound = self.declared_tail()?;
        if was_exhausted {
            self.tail_age = self.tail_bound;
        } else {
            self.restart_tail();
        }
        Ok(())
    }

    /// Clears kernels, spectral history and the hop clocks.
    pub fn reset(&mut self) {
        self.reset_history();
        self.tail_age = self.tail_bound;
    }

    /// Whether the delayed tail has completely drained since the last loud input.
    #[must_use]
    pub fn tail_exhausted(&self) -> bool {
        self.tail_age >= self.tail_bound
    }

    fn rebuild_depths(&mut self) -> Result<(), SpectralDelayError> {
        fill_depths(
            &mut self.depth,
            self.fft_len,
            self.sample_rate,
            hop_frames(self.fft_len),
            self.longest,
            self.tilt,
            self.hops.get(),
        )
    }

    fn declared_tail(&self) -> Result<u64, SpectralDelayError> {
        tail_frames(
            self.latency(),
            hop_frames(self.fft_len),
            max_depth_hops(&self.depth),
            self.longest,
            self.sample_rate,
            self.feedback,
        )
    }

    fn advance_tail(
        &mut self,
        last: Option<usize>,
        frames: usize,
    ) -> Result<(), SpectralDelayError> {
        let silent = last
            .map_or(frames, |frame| frames.wrapping_sub(frame).wrapping_sub(1))
            .to_u64()
            .ok_or(SpectralDelayError::Shape)?;
        self.tail_age = if last.is_some() {
            silent
        } else {
            self.tail_age.saturating_add(silent)
        };
        Ok(())
    }

    fn restart_tail(&mut self) {
        self.tail_age = 0;
    }

    fn reset_history(&mut self) {
        self.left.reset();
        self.right.reset();
    }
}

impl fmt::Debug for SpectralDelay {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SpectralDelay")
            .field("fft_len", &self.fft_len)
            .field("hops", &self.hops)
            .field("sample_rate", &self.sample_rate)
            .field("max_rate", &self.max_rate)
            .field("max_delay", &self.max_delay)
            .field("longest", &self.longest)
            .field("tilt", &self.tilt)
            .field("feedback", &self.feedback)
            .field("parameters", &self.parameters)
            .field("tail_bound", &self.tail_bound)
            .field("tail_age", &self.tail_age)
            .finish_non_exhaustive()
    }
}

crate::deck_effect::impl_deck_effect!(SpectralDelay);

impl Channel {
    fn new<S: HasPool<f32>>(
        fft_len: FftLen,
        plane: usize,
        pools: &PoolRegion<S>,
    ) -> Result<Self, SpectralDelayError> {
        let fft = Fft::new(fft_len)?;
        Ok(Self {
            kernel: ShortTime::new(fft, pools)?,
            re: zeroed(pools, plane)?,
            im: zeroed(pools, plane)?,
            write: 0,
        })
    }

    fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        depth: &[f32],
        feedback: f32,
    ) -> Result<(), SpectralDelayError> {
        let Self {
            kernel,
            re,
            im,
            write,
        } = self;
        let hops = re.len() / depth.len();
        kernel.process(input, output, |spectrum| {
            delay_plane(spectrum.re_mut(), re, *write, depth, feedback);
            delay_plane(spectrum.im_mut(), im, *write, depth, feedback);
            *write = (*write + 1) % hops;
        })?;
        Ok(())
    }

    fn reset(&mut self) {
        self.kernel.reset();
        self.re.fill(0.0);
        self.im.fill(0.0);
        self.write = 0;
    }
}

/// Each plane has the same prepared hop count and bin count as the depth table.
fn delay_plane(
    spectrum: &mut [f32],
    history: &mut [f32],
    write: usize,
    depth: &[f32],
    feedback: f32,
) {
    let bins = depth.len();
    let hops = history.len() / bins;
    let direct_gain = (1.0 - feedback).recip();
    for (bin, (sample, depth)) in spectrum.iter_mut().zip(depth).enumerate() {
        let delay = depth
            .to_usize()
            .expect("prepared depth is a whole hop count");
        // At zero depth, output = input + feedback * output. Feedback below
        // unity bounds this coincident sum without a recursive computation.
        let output = if delay == 0 {
            *sample * direct_gain
        } else {
            history[((write + hops - delay) % hops) * bins + bin]
        };
        history[write * bins + bin] = *sample + feedback * output;
        *sample = output;
    }
}

fn fill_depths(
    depth: &mut [f32],
    fft_len: FftLen,
    rate: NonZeroU32,
    hop: usize,
    longest: Longest,
    tilt: Tilt,
    max_hops: usize,
) -> Result<(), SpectralDelayError> {
    if hop == 0 {
        return Err(SpectralDelayError::Geometry(rate));
    }
    let tilt = f32::from(tilt);
    let mag = f64::from(tilt.abs());
    let longest = f64::from(longest);
    let hop = hop.to_f64().ok_or(SpectralDelayError::Geometry(rate))?;
    let rate_hz = f64::from(rate.get());
    for (bin, slot) in depth.iter_mut().enumerate() {
        let mut axis = log_axis(bin, fft_len, rate_hz);
        if tilt < 0.0 {
            axis = 1.0 - axis;
        }
        let time = longest * ((1.0 - mag) + mag * axis);
        let hops = (time * rate_hz / hop).round();
        let hops = hops.to_usize().unwrap_or(0).min(max_hops);
        *slot = hops.to_f32().unwrap_or(0.0);
    }
    Ok(())
}

fn log_axis(bin: usize, fft_len: FftLen, rate_hz: f64) -> f64 {
    let Some(bin) = bin.to_f64() else {
        return 0.0;
    };
    let Some(len) = fft_len.get().to_f64() else {
        return 0.0;
    };
    if len <= 0.0 {
        return 0.0;
    }
    let freq = bin * rate_hz / len;
    if freq <= LOG_HZ_MIN {
        return 0.0;
    }
    if freq >= LOG_HZ_MAX {
        return 1.0;
    }
    let span = LOG_HZ_MAX.ln() - LOG_HZ_MIN.ln();
    if span <= 0.0 {
        return 0.0;
    }
    ((freq.ln() - LOG_HZ_MIN.ln()) / span).clamp(0.0, 1.0)
}

fn depth_to_hops(depth: f32, max_hops: usize) -> usize {
    depth
        .to_f64()
        .and_then(|hops| hops.round().to_usize())
        .unwrap_or(0)
        .min(max_hops)
}

fn max_depth_hops(depth: &[f32]) -> usize {
    depth
        .iter()
        .copied()
        .map(|value| depth_to_hops(value, usize::MAX))
        .max()
        .unwrap_or(0)
}

fn hop_frames(fft_len: FftLen) -> usize {
    fft_len.get() / 4
}

fn history_hops(
    max_delay: Longest,
    rate: NonZeroU32,
    hop: usize,
    geometry_rate: NonZeroU32,
) -> Result<NonZeroUsize, SpectralDelayError> {
    if hop == 0 {
        return Err(SpectralDelayError::Geometry(geometry_rate));
    }
    let hop = hop
        .to_f64()
        .ok_or(SpectralDelayError::Geometry(geometry_rate))?;
    let hops = (f64::from(max_delay) * f64::from(rate.get()) / hop)
        .round()
        .to_usize()
        .ok_or(SpectralDelayError::Geometry(geometry_rate))?
        .max(1);
    if hops > usize::from(u16::MAX) {
        return Err(SpectralDelayError::Geometry(geometry_rate));
    }
    NonZeroUsize::new(hops).ok_or(SpectralDelayError::Geometry(geometry_rate))
}

fn tail_frames(
    latency: usize,
    hop: usize,
    max_depth: usize,
    longest: Longest,
    rate: NonZeroU32,
    feedback: Feedback,
) -> Result<u64, SpectralDelayError> {
    let latency = latency.to_u64().ok_or(SpectralDelayError::Geometry(rate))?;
    let rounded = max_depth
        .checked_mul(hop)
        .and_then(|frames| frames.to_u64())
        .ok_or(SpectralDelayError::Geometry(rate))?;
    let declared = (f64::from(longest) * f64::from(rate.get()))
        .ceil()
        .to_u64()
        .ok_or(SpectralDelayError::Geometry(rate))?;
    let delay = rounded.max(declared);
    let repeats = tail_repeats(feedback);
    let body = delay
        .checked_mul(repeats)
        .ok_or(SpectralDelayError::Geometry(rate))?;
    latency
        .checked_add(body)
        .ok_or(SpectralDelayError::Geometry(rate))
}

fn tail_repeats(feedback: Feedback) -> u64 {
    let gain = f64::from(f32::from(feedback));
    if gain <= 0.0 {
        return 1;
    }
    let ratio = TAIL_FLOOR.ln() / gain.ln();
    ratio.ceil().to_u64().unwrap_or(1).max(1)
}

fn parameter_domains(max_delay: Longest) -> Result<[FxParamDescriptor; 3], SpectralDelayError> {
    checked_domains([
        (
            f64::from(Longest::MIN)..=f64::from(max_delay),
            FxParamUnit::Seconds,
            FxParamMapping::Log,
        ),
        (
            f64::from(f32::from(Tilt::MIN))..=f64::from(f32::from(Tilt::MAX)),
            FxParamUnit::Ratio,
            FxParamMapping::Linear,
        ),
        (
            f64::from(f32::from(Feedback::MIN))..=f64::from(f32::from(Feedback::MAX)),
            FxParamUnit::Ratio,
            FxParamMapping::Linear,
        ),
    ])
    .ok_or(SpectralDelayError::ParameterDomain)
}

fn zeroed<S: HasPool<f32>>(pools: &PoolRegion<S>, len: usize) -> Result<SampleBuffer, PoolError> {
    let mut buffer = pools.get_with_len::<f32>(len)?;
    buffer.fill(0.0);
    Ok(buffer)
}
