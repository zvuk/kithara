use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use kithara_dsp::spectrum::{Fft, FftLen, ShortTime};
use num_traits::ToPrimitive;

use super::{Longest, SpectralDelayError, Tilt};
use crate::consts;

/// One channel: its analysis kernel and the complex history of its bins.
pub(super) struct Channel {
    kernel: ShortTime,
    re: SampleBuffer,
    im: SampleBuffer,
    write: usize,
    valid: usize,
}

impl Channel {
    pub(super) fn new<S: HasPool<f32>>(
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
            valid: 0,
        })
    }

    pub(super) fn process(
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
            valid,
        } = self;
        let hops = re.len() / depth.len();
        kernel.process(input, output, |[re_plane, im_plane]| {
            delay_plane(re_plane, re, *write, *valid, depth, feedback);
            delay_plane(im_plane, im, *write, *valid, depth, feedback);
            *write = (*write + 1) % hops;
            *valid = (*valid + 1).min(hops);
        })?;
        Ok(())
    }

    pub(super) fn reset(&mut self) {
        self.kernel.reset();
        self.write = 0;
        self.valid = 0;
    }
}

/// Each plane has the same prepared hop count and bin count as the depth table.
/// At zero depth, `output = input + feedback * output` sums coincident repeats.
/// Feedback below unity bounds the sum without recursion.
/// A slot counts as history only after the reset has written it.
fn delay_plane(
    spectrum: &mut [f32],
    history: &mut [f32],
    write: usize,
    valid: usize,
    depth: &[f32],
    feedback: f32,
) {
    let bins = depth.len();
    let hops = history.len() / bins;
    let direct_gain = (1.0 - feedback).recip();
    let write_base = write * bins;
    for (bin, (sample, &raw_depth)) in spectrum.iter_mut().zip(depth).enumerate() {
        let delay = raw_depth
            .to_usize()
            .expect("invariant: depth is a whole hop count");
        let output = if delay == 0 {
            *sample * direct_gain
        } else if delay <= valid {
            let read = if write >= delay {
                write - delay
            } else {
                write + hops - delay
            };
            history[read * bins + bin]
        } else {
            0.0
        };
        history[write_base + bin] = *sample + feedback * output;
        *sample = output;
    }
}

pub(super) fn fill_depths(
    depth: &mut [f32],
    fft_len: FftLen,
    rate: NonZeroU32,
    hop: usize,
    longest: Longest,
    tilt: Tilt,
    max_hops: usize,
) -> Result<(), SpectralDelayError> {
    fill_depths_with(
        depth.len(),
        (fft_len, rate, hop, longest, tilt, max_hops),
        |bin, hops| depth[bin] = hops.to_f32().unwrap_or(0.0),
    )
}

pub(super) fn fill_depths_with(
    bins: usize,
    (fft_len, rate, hop, longest, tilt, max_hops): (
        FftLen,
        NonZeroU32,
        usize,
        Longest,
        Tilt,
        usize,
    ),
    mut write: impl FnMut(usize, usize),
) -> Result<(), SpectralDelayError> {
    if hop == 0 {
        return Err(SpectralDelayError::Geometry(rate));
    }
    let tilt = f32::from(tilt);
    let mag = f64::from(tilt.abs());
    let longest = f64::from(longest);
    let hop = hop.to_f64().ok_or(SpectralDelayError::Geometry(rate))?;
    let rate_hz = f64::from(rate.get());
    let max_depth = (longest * rate_hz / hop)
        .floor()
        .to_usize()
        .ok_or(SpectralDelayError::Geometry(rate))?
        .min(max_hops);
    for bin in 0..bins {
        let mut axis = log_axis(bin, fft_len, rate_hz);
        if tilt < 0.0 {
            axis = 1.0 - axis;
        }
        let time = longest * ((1.0 - mag) + mag * axis);
        let hops = (time * rate_hz / hop)
            .round()
            .to_usize()
            .unwrap_or(0)
            .min(max_depth);
        write(bin, hops);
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
    if freq <= consts::SPECTRAL_LOG_HZ_MIN {
        return 0.0;
    }
    if freq >= consts::SPECTRAL_LOG_HZ_MAX {
        return 1.0;
    }
    let span = consts::SPECTRAL_LOG_HZ_MAX.ln() - consts::SPECTRAL_LOG_HZ_MIN.ln();
    if span <= 0.0 {
        return 0.0;
    }
    ((freq.ln() - consts::SPECTRAL_LOG_HZ_MIN.ln()) / span).clamp(0.0, 1.0)
}

pub(super) fn hop_frames(fft_len: FftLen) -> usize {
    fft_len.get() / 4
}

pub(super) fn history_hops(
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

pub(super) fn zeroed<S: HasPool<f32>>(
    pools: &PoolRegion<S>,
    len: usize,
) -> Result<SampleBuffer, PoolError> {
    let mut buffer = pools.get_with_len::<f32>(len)?;
    buffer.fill(0.0);
    Ok(buffer)
}
