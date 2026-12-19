use std::{
    fmt,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use kithara_dsp::{
    last_loud,
    spectrum::{Fft, FftLen, ShortTime, Spectrum, SpectrumError},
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
    scratch_re: SampleBuffer,
    scratch_im: SampleBuffer,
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
            scratch_re: zeroed(pools, bins)?,
            scratch_im: zeroed(pools, bins)?,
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
        let last = input.iter().filter_map(|plane| last_loud(plane, 0.0)).max();
        let was_exhausted = self.tail_exhausted();
        if was_exhausted && last.is_none() {
            out_left.fill(0.0);
            out_right.fill(0.0);
            return Ok(());
        }
        process_channel(
            &mut self.left,
            in_left,
            out_left,
            &self.depth,
            f32::from(self.feedback),
            self.hops.get(),
            self.fft_len.bins(),
            &mut self.scratch_re,
            &mut self.scratch_im,
        )?;
        process_channel(
            &mut self.right,
            in_right,
            out_right,
            &self.depth,
            f32::from(self.feedback),
            self.hops.get(),
            self.fft_len.bins(),
            &mut self.scratch_re,
            &mut self.scratch_im,
        )?;
        self.advance_tail(last, frames)?;
        if self.tail_exhausted() {
            self.reset_history();
            self.tail_age = self.tail_bound;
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
        if self.tail_exhausted() {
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
        self.scratch_re.fill(0.0);
        self.scratch_im.fill(0.0);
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

    fn reset(&mut self) {
        self.kernel.reset();
        self.re.fill(0.0);
        self.im.fill(0.0);
        self.write = 0;
    }
}

fn process_channel(
    channel: &mut Channel,
    input: &[f32],
    output: &mut [f32],
    depth: &[f32],
    feedback: f32,
    hops: usize,
    bins: usize,
    scratch_re: &mut [f32],
    scratch_im: &mut [f32],
) -> Result<(), SpectralDelayError> {
    let Channel {
        kernel,
        re,
        im,
        write,
    } = channel;
    kernel.process(input, output, |spectrum| {
        apply_hop(
            spectrum, re, im, write, depth, feedback, hops, bins, scratch_re, scratch_im,
        );
    })?;
    Ok(())
}

fn apply_hop(
    spectrum: &mut Spectrum,
    history_re: &mut [f32],
    history_im: &mut [f32],
    write: &mut usize,
    depth: &[f32],
    feedback: f32,
    hops: usize,
    bins: usize,
    scratch_re: &mut [f32],
    scratch_im: &mut [f32],
) {
    if hops == 0 {
        return;
    }
    let slot = *write;
    for (bin, depth_k) in depth.iter().enumerate().take(bins) {
        let delay = depth_to_hops(*depth_k, hops);
        let (out_re, out_im) = if delay == 0 {
            (
                spectrum.re().get(bin).copied().unwrap_or(0.0),
                spectrum.im().get(bin).copied().unwrap_or(0.0),
            )
        } else {
            read_bin(history_re, history_im, slot, delay, hops, bin, bins)
        };
        if let Some(sample) = scratch_re.get_mut(bin) {
            *sample = out_re;
        }
        if let Some(sample) = scratch_im.get_mut(bin) {
            *sample = out_im;
        }
    }
    for (bin, ((in_re, in_im), (out_re, out_im))) in spectrum
        .re()
        .iter()
        .zip(spectrum.im())
        .zip(scratch_re.iter().zip(scratch_im.iter()))
        .enumerate()
        .take(bins)
    {
        write_bin(
            history_re,
            history_im,
            slot,
            bin,
            bins,
            *in_re + feedback * *out_re,
            *in_im + feedback * *out_im,
        );
    }
    for (dst, src) in spectrum.re_mut().iter_mut().zip(scratch_re.iter()) {
        *dst = *src;
    }
    for (dst, src) in spectrum.im_mut().iter_mut().zip(scratch_im.iter()) {
        *dst = *src;
    }
    *write = slot.wrapping_add(1);
    if *write == hops {
        *write = 0;
    }
}

fn read_bin(
    history_re: &[f32],
    history_im: &[f32],
    write: usize,
    delay: usize,
    hops: usize,
    bin: usize,
    bins: usize,
) -> (f32, f32) {
    let back = delay.min(hops);
    let hop = write.wrapping_add(hops).wrapping_sub(back) % hops;
    let index = hop.saturating_mul(bins).saturating_add(bin);
    (
        history_re.get(index).copied().unwrap_or(0.0),
        history_im.get(index).copied().unwrap_or(0.0),
    )
}

fn write_bin(
    history_re: &mut [f32],
    history_im: &mut [f32],
    write: usize,
    bin: usize,
    bins: usize,
    re: f32,
    im: f32,
) {
    let index = write.saturating_mul(bins).saturating_add(bin);
    if let Some(sample) = history_re.get_mut(index) {
        *sample = re;
    }
    if let Some(sample) = history_im.get_mut(index) {
        *sample = im;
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
