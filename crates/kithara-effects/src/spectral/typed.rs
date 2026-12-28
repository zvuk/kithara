use std::{
    f64::consts::TAU,
    marker::PhantomData,
    mem,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_dsp::{StatefulSample, filter::StatefulError, spectrum::FftLen};
use kithara_signal::Sample;
use num_traits::{FromPrimitive, ToPrimitive};

use super::{
    Longest, SpectralDelayConfig, SpectralDelayError, Tilt,
    history::{fill_depths_with, history_hops, hop_frames},
    parameters::{SpectralParam, parameter_domains},
    tail::tail_frames,
};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, FxSlotParam, TypedSlot,
    consts::{SPECTRAL_MAX_ODD_RADIX as MAX_ODD, SPECTRAL_SYNTHESIS_SCALE as SYN_SCALE, STEREO},
    delay::Feedback,
    dsp::{F64Buf, from_unit_f64, full_scale, sanitize_working, to_unit_f64},
};

fn unit(n: usize) -> f64 {
    n.to_f64().unwrap_or(0.0)
}
fn cg(b: &F64Buf, i: usize) -> (f64, f64) {
    (b.get(i * 2), b.get(i * 2 + 1))
}
fn cs(b: &mut F64Buf, i: usize, (r, m): (f64, f64)) {
    b.set(i * 2, r);
    b.set(i * 2 + 1, m);
}
fn cm((ar, ai): (f64, f64), (br, bi): (f64, f64)) -> (f64, f64) {
    (ar * br - ai * bi, ar * bi + ai * br)
}
fn brev(i: usize, bits: u32) -> usize {
    i.reverse_bits() >> (usize::BITS - bits)
}

fn butterflies(buf: &mut F64Buf, tw: &F64Buf, pow2: usize, off: usize) {
    let mut size = STEREO.get();
    while size <= pow2 {
        let (half, stride) = (size / 2, pow2 / size);
        for start in (0..pow2).step_by(size) {
            for j in 0..half {
                let (even, odd) = (off + start + j, off + start + j + half);
                let ((ur, ui), (vr, vi)) = (cg(buf, even), cm(cg(buf, odd), cg(tw, j * stride)));
                cs(buf, even, (ur + vr, ui + vi));
                cs(buf, odd, (ur - vr, ui - vi));
            }
        }
        size <<= 1;
    }
}

struct RealFft64 {
    half: usize,
    odd: usize,
    pow2: usize,
    tw_r2: F64Buf,
    tw_up: F64Buf,
    tw_mix: F64Buf,
    tw_odd: F64Buf,
    z: F64Buf,
    tmp: F64Buf,
}

impl RealFft64 {
    fn try_new<S: HasPool<u8>>(
        len: FftLen,
        pools: &PoolRegion<S>,
    ) -> Result<Self, SpectralDelayError> {
        let (n, half) = (len.get(), len.get() / 2);
        let odd = half >> half.trailing_zeros();
        let pow2 = half / odd;
        debug_assert!(pow2.is_power_of_two() && odd <= MAX_ODD);
        let extra = usize::from(odd > 1);
        let mut fft = Self {
            half,
            odd,
            pow2,
            tw_r2: F64Buf::try_new(pow2, pools)?,
            tw_up: F64Buf::try_new(half, pools)?,
            tw_mix: F64Buf::try_new(extra * odd * pow2 * 2, pools)?,
            tw_odd: F64Buf::try_new(extra * odd * odd * 2, pools)?,
            z: F64Buf::try_new(half * 2, pools)?,
            tmp: F64Buf::try_new(extra * half * 2, pools)?,
        };
        let tw = |b: &mut F64Buf, i, a: f64| cs(b, i, (a.cos(), a.sin()));
        for k in 0..pow2 / 2 {
            tw(&mut fft.tw_r2, k, -TAU * unit(k) / unit(pow2));
        }
        for k in 0..half / 2 {
            tw(&mut fft.tw_up, k, -TAU * unit(k) / unit(n));
        }
        for r in 0..odd * extra {
            for s in 0..pow2 {
                tw(
                    &mut fft.tw_mix,
                    r * pow2 + s,
                    -TAU * unit(r * s) / unit(half),
                );
            }
            for q in 0..odd {
                tw(&mut fft.tw_odd, q * odd + r, -TAU * unit(q * r) / unit(odd));
            }
        }
        Ok(fft)
    }
    fn fft_half(&mut self) {
        let bits = self.pow2.trailing_zeros();
        if self.odd == 1 {
            for i in 0..self.pow2 {
                let j = brev(i, bits);
                if j > i {
                    let (p, q) = (cg(&self.z, i), cg(&self.z, j));
                    cs(&mut self.z, i, q);
                    cs(&mut self.z, j, p);
                }
            }
            butterflies(&mut self.z, &self.tw_r2, self.pow2, 0);
            return;
        }
        for r in 0..self.odd {
            for m in 0..self.pow2 {
                cs(
                    &mut self.tmp,
                    r * self.pow2 + brev(m, bits),
                    cg(&self.z, r + self.odd * m),
                );
            }
            butterflies(&mut self.tmp, &self.tw_r2, self.pow2, r * self.pow2);
        }
        let mut mixed = [(0.0, 0.0); MAX_ODD];
        for s in 0..self.pow2 {
            for (r, slot) in mixed.iter_mut().take(self.odd).enumerate() {
                let i = r * self.pow2 + s;
                *slot = cm(cg(&self.tmp, i), cg(&self.tw_mix, i));
            }
            for q in 0..self.odd {
                let mut acc = (0.0, 0.0);
                for (r, &t) in mixed.iter().take(self.odd).enumerate() {
                    let (pr, pi) = cm(t, cg(&self.tw_odd, q * self.odd + r));
                    acc = (acc.0 + pr, acc.1 + pi);
                }
                cs(&mut self.z, s + q * self.pow2, acc);
            }
        }
    }
    fn forward(&mut self, frame: &F64Buf, spec: &mut F64Buf) {
        for k in 0..self.half {
            cs(&mut self.z, k, (frame.get(k * 2), frame.get(k * 2 + 1)));
        }
        self.fft_half();
        let (z0r, z0i) = cg(&self.z, 0);
        cs(spec, 0, (z0r + z0i, 0.0));
        cs(spec, self.half, (z0r - z0i, 0.0));
        for k in 1..self.half / 2 {
            let m = self.half - k;
            let ((zr, zi), (mr, mi)) = (cg(&self.z, k), cg(&self.z, m));
            let (er, ei) = (0.5 * (zr + mr), 0.5 * (zi - mi));
            let (tr, ti) = cm((0.5 * (zi + mi), 0.5 * (mr - zr)), cg(&self.tw_up, k));
            cs(spec, k, (er + tr, ei + ti));
            cs(spec, m, (er - tr, -ei + ti));
        }
        let (mid, (mr, mi)) = (self.half / 2, cg(&self.z, self.half / 2));
        cs(spec, mid, (mr, -mi));
    }
    fn inverse(&mut self, spec: &F64Buf, frame: &mut F64Buf) {
        let (dc, nyq) = (cg(spec, 0).0, cg(spec, self.half).0);
        cs(&mut self.z, 0, (0.5 * (dc + nyq), 0.5 * (dc - nyq)));
        for k in 1..self.half / 2 {
            let m = self.half - k;
            let ((kr, ki), (mr, mi)) = (cg(spec, k), cg(spec, m));
            let (er, ei) = (0.5 * (kr + mr), 0.5 * (ki - mi));
            let (dr, di) = (0.5 * (kr - mr), 0.5 * (ki + mi));
            let (wr, wi) = cg(&self.tw_up, k);
            let (or, oi) = (wr * dr + wi * di, wr * di - wi * dr);
            cs(&mut self.z, k, (er - oi, ei + or));
            cs(&mut self.z, m, (er + oi, -ei + or));
        }
        let (mid, (mr, mi)) = (self.half / 2, cg(spec, self.half / 2));
        cs(&mut self.z, mid, (mr, -mi));
        for k in 0..self.half {
            let (r, i) = cg(&self.z, k);
            cs(&mut self.z, k, (r, -i));
        }
        self.fft_half();
        let inv = unit(self.half).recip();
        for k in 0..self.half {
            let (r, i) = cg(&self.z, k);
            frame.set(k * 2, r * inv);
            frame.set(k * 2 + 1, -i * inv);
        }
    }
}

struct SharedWork {
    fft: RealFft64,
    frame: F64Buf,
    analysis: F64Buf,
    spec: F64Buf,
    depth: F64Buf,
}

struct Channel64 {
    input: F64Buf,
    output: F64Buf,
    hist: F64Buf,
    write: usize,
    valid: usize,
    cursor: usize,
    until_hop: usize,
    warmup: usize,
}

impl Channel64 {
    fn try_new<S: HasPool<u8>>(
        len: FftLen,
        plane: usize,
        pools: &PoolRegion<S>,
    ) -> Result<Self, SpectralDelayError> {
        let n = len.get();
        Ok(Self {
            input: F64Buf::try_new(n, pools)?,
            output: F64Buf::try_new(n, pools)?,
            hist: F64Buf::try_new(plane * 2, pools)?,
            write: 0,
            valid: 0,
            cursor: 0,
            until_hop: hop_frames(len),
            warmup: n,
        })
    }
    fn tick(&mut self, work: &mut SharedWork, hops: usize, sample: f64, fb: f64) -> f64 {
        let len = work.frame.len();
        let mut out = self.output.get(self.cursor);
        self.output.set(self.cursor, 0.0);
        if self.warmup != 0 {
            out = 0.0;
            self.warmup -= 1;
        }
        self.input.set(self.cursor, sample);
        self.cursor = (self.cursor + 1) % len;
        self.until_hop -= 1;
        if self.until_hop == 0 {
            self.hop(work, hops, fb);
            self.until_hop = len / 4;
        }
        out
    }
    fn hop(&mut self, work: &mut SharedWork, hops: usize, fb: f64) {
        let (len, bins, direct) = (work.frame.len(), work.depth.len(), (1.0 - fb).recip());
        for n in 0..len {
            work.frame.set(
                n,
                self.input.get((self.cursor + n) % len) * work.analysis.get(n),
            );
        }
        work.fft.forward(&work.frame, &mut work.spec);
        for bin in 0..bins {
            let (sr, si) = cg(&work.spec, bin);
            let delay = work.depth.get(bin).to_usize().unwrap_or(0);
            let (or, oi) = if delay == 0 {
                (sr * direct, si * direct)
            } else if delay <= self.valid {
                cg(
                    &self.hist,
                    ((self.write + hops - delay) % hops) * bins + bin,
                )
            } else {
                (0.0, 0.0)
            };
            cs(
                &mut self.hist,
                self.write * bins + bin,
                (sr + fb * or, si + fb * oi),
            );
            cs(&mut work.spec, bin, (or, oi));
        }
        self.write = (self.write + 1) % hops;
        self.valid = (self.valid + 1).min(hops);
        work.fft.inverse(&work.spec, &mut work.frame);
        for n in 0..len {
            let i = (self.cursor + n) % len;
            self.output.set(
                i,
                self.output.get(i) + work.frame.get(n) * (work.analysis.get(n) / SYN_SCALE),
            );
        }
    }
    fn reset(&mut self, len: usize) {
        self.input.fill_zero();
        self.output.fill_zero();
        self.hist.fill_zero();
        self.write = 0;
        self.valid = 0;
        self.cursor = 0;
        self.until_hop = len / 4;
        self.warmup = len;
    }
}

/// Stereo spectral delay running STFT in `f64` on unpacked working histories.
struct WorkingSpectralDelay<T: StatefulSample> {
    work: SharedWork,
    channels: [Channel64; 2],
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
    sample: PhantomData<fn() -> T>,
}

impl<S: HasPool<u8>, T> FxSlot<S, Sample<T>> for TypedSlot<T, SpectralDelayConfig>
where
    T: StatefulSample,
    T::History: Send + PartialEq + ToPrimitive + FromPrimitive,
{
    fn parameters(&self) -> Vec<FxSlotParam> {
        let d = parameter_domains(self.config.max_delay()).expect("invariant: valid domains");
        let v = [
            f64::from(self.config.longest()),
            f64::from(f32::from(self.config.tilt())),
            f64::from(f32::from(self.config.feedback())),
        ];
        FxSlotParam::from_domains(d, v)
    }
    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<Sample<T>>>, FxPrepareError> {
        Ok(Box::new(WorkingSpectralDelay::<T>::try_new(
            rate,
            max_rate,
            self.config,
            pools,
        )?))
    }
}

impl<T: StatefulSample> WorkingSpectralDelay<T>
where
    T::History: Send + PartialEq + ToPrimitive + FromPrimitive,
{
    fn try_new<S: HasPool<u8>>(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        cfg: SpectralDelayConfig,
        pools: &PoolRegion<S>,
    ) -> Result<Self, SpectralDelayError> {
        if max_rate < rate {
            return Err(SpectralDelayError::Geometry(max_rate));
        }
        if f64::from(cfg.longest()) > f64::from(cfg.max_delay()) {
            return Err(SpectralDelayError::DelayRange);
        }
        let (fft_len, len, bins) = (cfg.fft_len(), cfg.fft_len().get(), cfg.fft_len().bins());
        let hops = history_hops(cfg.max_delay(), max_rate, hop_frames(fft_len), max_rate)?;
        let plane = hops
            .get()
            .checked_mul(bins)
            .ok_or(SpectralDelayError::Geometry(max_rate))?;
        let mut analysis = F64Buf::try_new(len, pools)?;
        for i in 0..len {
            analysis.set(i, 0.5 * (1.0 - (TAU * unit(i) / unit(len)).cos()));
        }
        let work = SharedWork {
            fft: RealFft64::try_new(fft_len, pools)?,
            frame: F64Buf::try_new(len, pools)?,
            analysis,
            spec: F64Buf::try_new(bins * 2, pools)?,
            depth: F64Buf::try_new(bins, pools)?,
        };
        let channels = [
            Channel64::try_new(fft_len, plane, pools)?,
            Channel64::try_new(fft_len, plane, pools)?,
        ];
        let mut d = Self {
            work,
            channels,
            fft_len,
            hops,
            sample_rate: rate,
            max_rate,
            max_delay: cfg.max_delay(),
            longest: cfg.longest(),
            tilt: cfg.tilt(),
            feedback: cfg.feedback(),
            parameters: parameter_domains(cfg.max_delay())?,
            tail_bound: 0,
            tail_age: 0,
            sample: PhantomData,
        };
        d.rebuild_depths(rate)?;
        d.tail_bound = d.declared_tail(rate)?;
        d.tail_age = d.tail_bound;
        Ok(d)
    }
    fn rebuild_depths(&mut self, rate: NonZeroU32) -> Result<(), SpectralDelayError> {
        let args = (
            self.fft_len,
            rate,
            hop_frames(self.fft_len),
            self.longest,
            self.tilt,
            self.hops.get(),
        );
        fill_depths_with(self.work.depth.len(), args, |bin, hops| {
            self.work.depth.set(bin, unit(hops));
        })
    }
    fn declared_tail(&self, rate: NonZeroU32) -> Result<u64, SpectralDelayError> {
        tail_frames(self.fft_len.get(), self.longest, rate, self.feedback)
    }
    fn apply_set(&mut self, change: FxParamChange) -> Result<(), SpectralDelayError> {
        let invalid = || SpectralDelayError::Parameter {
            index: change.index,
            value: change.value,
        };
        if !self
            .parameters
            .get(change.index)
            .is_some_and(|d| d.contains(change.value))
        {
            return Err(invalid());
        }
        let was_exhausted = self.tail_exhausted();
        let val = change.value;
        let param = SpectralParam::try_from(change.index).map_err(|()| invalid())?;
        let changed = match param {
            SpectralParam::Longest => {
                let v = Longest::checked(val).ok_or_else(invalid)?;
                if f64::from(v) > f64::from(self.max_delay) {
                    return Err(invalid());
                }
                mem::replace(&mut self.longest, v) != v
            }
            SpectralParam::Tilt => {
                let v = val.to_f32().and_then(Tilt::checked).ok_or_else(invalid)?;
                mem::replace(&mut self.tilt, v) != v
            }
            SpectralParam::Feedback => {
                let v = val
                    .to_f32()
                    .and_then(Feedback::checked)
                    .ok_or_else(invalid)?;
                mem::replace(&mut self.feedback, v) != v
            }
        };
        if !changed {
            return Ok(());
        }
        if !matches!(param, SpectralParam::Feedback) {
            self.rebuild_depths(self.sample_rate)?;
        }
        self.tail_bound = self.declared_tail(self.sample_rate)?;
        self.tail_age = if was_exhausted { self.tail_bound } else { 0 };
        Ok(())
    }
    fn frame(&mut self, [dl, dr]: [T::History; 2]) -> Result<[T::History; 2], StatefulError> {
        let silent = dl == T::ZERO && dr == T::ZERO;
        if silent && self.tail_exhausted() {
            return Ok([T::ZERO; STEREO.get()]);
        }
        if self.tail_exhausted() {
            self.tail_age = 0;
        }
        let fb = f64::from(f32::from(self.feedback));
        let (scale, hops) = (full_scale::<T>(), self.hops.get());
        let to_unit =
            |s: T::History| to_unit_f64::<T>(sanitize_working::<T>(s), scale).unwrap_or(0.0);
        let wl = self.channels[0].tick(&mut self.work, hops, to_unit(dl), fb);
        let wr = self.channels[1].tick(&mut self.work, hops, to_unit(dr), fb);
        let out = [
            from_unit_f64::<T>(wl, scale)?,
            from_unit_f64::<T>(wr, scale)?,
        ];
        self.tail_age = if silent {
            self.tail_age.saturating_add(1)
        } else {
            0
        };
        if self.tail_exhausted() {
            self.reset();
        }
        Ok(out)
    }
}

impl<T> DeckEffect<Sample<T>> for WorkingSpectralDelay<T>
where
    T: StatefulSample,
    T::History: Send + PartialEq + ToPrimitive + FromPrimitive,
{
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }
    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        crate::deck_effect::process_working::<T, _, _>(self, input, wet, Self::frame);
    }
    fn reset(&mut self) {
        let len = self.fft_len.get();
        self.work.frame.fill_zero();
        self.work.spec.fill_zero();
        self.channels.iter_mut().for_each(|c| c.reset(len));
        self.tail_age = self.tail_bound;
    }
    fn set(&mut self, change: FxParamChange) {
        let _ = self.apply_set(change);
    }
    fn tail_exhausted(&self) -> bool {
        self.tail_age >= self.tail_bound
    }
    fn update_sample_rate(&mut self, rate: NonZeroU32) {
        if rate > self.max_rate || rate == self.sample_rate {
            return;
        }
        let was_exhausted = self.tail_exhausted();
        let Ok(bound) = self.declared_tail(rate) else {
            return;
        };
        if self.rebuild_depths(rate).is_err() {
            let _ = self.rebuild_depths(self.sample_rate);
            return;
        }
        self.sample_rate = rate;
        self.tail_bound = bound;
        self.tail_age = if was_exhausted { self.tail_bound } else { 0 };
    }
}
