use std::{
    fmt,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use kithara_dsp::{
    last_loud,
    spectrum::{FftLen, SpectrumError},
};
use num_traits::ToPrimitive;

use super::{
    Longest, SpectralDelayConfig, Tilt,
    history::{Channel, fill_depths, history_hops, hop_frames, zeroed},
    parameters::{SpectralParam, parameter_domains},
    tail::tail_frames,
};
use crate::{DeckEffect, FxParamChange, FxParamDescriptor, delay::Feedback};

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
        let domains = parameter_domains(self.max_delay())
            .expect("invariant: ranged bounds form valid domains");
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

    /// Applies a native parameter at the next completed hop while keeping history.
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
                if longest == self.longest {
                    return Ok(());
                }
                self.longest = longest;
                self.rebuild_depths()?;
            }
            SpectralParam::Tilt => {
                let tilt = change
                    .value
                    .to_f32()
                    .and_then(Tilt::checked)
                    .ok_or_else(invalid)?;
                if tilt == self.tilt {
                    return Ok(());
                }
                self.tilt = tilt;
                self.rebuild_depths()?;
            }
            SpectralParam::Feedback => {
                let feedback = change
                    .value
                    .to_f32()
                    .and_then(Feedback::checked)
                    .ok_or_else(invalid)?;
                if feedback == self.feedback {
                    return Ok(());
                }
                self.feedback = feedback;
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
