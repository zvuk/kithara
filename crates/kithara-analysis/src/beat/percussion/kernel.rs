//! Single bounded multi-voice percussion observation kernel on the native source axis.
//!
//! Computes per-channel STFT band RMS, positive energy flux, and spectral flatness
//! via `kithara_dsp::spectrum::Fft` before combining across channels.

use std::{num::NonZeroUsize, ops::RangeInclusive};

use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_dsp::spectrum::{Fft, FftLen, Spectrum};
use num_traits::ToPrimitive;
use rangemap::RangeSet;

use super::{
    super::detector::BeatPassError,
    run::{
        self, FrameFlux, Geometry, PercussionRun, RunWindow, band_rms, consts as rconsts,
        reduce_amps, spectral_flatness_with_power,
    },
};
use crate::{
    BlobError, PercussionEvent, PercussionObservations, consts, progress::PercussionResume,
};

struct PcmWindow<'a>(&'a [f32], u64, usize, RangeInclusive<u64>);

struct ActiveKernel {
    geom: Geometry,
    fft: Fft,
    spectrum: Spectrum,
    window: SampleBuffer,
    channels: Option<NonZeroUsize>,
    prev_amps: Vec<f32>,
    curr_amps: Vec<f32>,
    runs: Vec<PercussionRun>,
}

pub(crate) struct PercussionKernel {
    active: Option<ActiveKernel>,
    observed_frames: u64,
}

impl PercussionKernel {
    pub(crate) fn check_channels(&self, channels: NonZeroUsize) -> Result<(), BeatPassError> {
        if self
            .active
            .as_ref()
            .and_then(|a| a.channels)
            .is_some_and(|fixed| fixed != channels)
        {
            return Err(pass_err("percussion channel count changed mid-pass"));
        }
        Ok(())
    }

    pub(crate) fn new<S: HasPool<f32>>(
        rate: u32,
        pools: &PoolRegion<S>,
    ) -> Result<Self, BeatPassError> {
        let Some(geom) = Geometry::for_rate(rate) else {
            return Ok(Self::unavailable());
        };
        let fft_len =
            FftLen::new(geom.fft_len).map_err(|_| pass_err("unsupported percussion FFT length"))?;
        let fft = Fft::new(fft_len).map_err(|_| pass_err("failed to construct percussion FFT"))?;
        let spectrum = fft.spectrum(pools)?;
        let window = pools.get_with_len::<f32>(geom.fft_len)?;
        Ok(Self {
            active: Some(ActiveKernel {
                geom,
                fft,
                spectrum,
                window,
                channels: None,
                prev_amps: Vec::new(),
                curr_amps: Vec::new(),
                runs: Vec::new(),
            }),
            observed_frames: 0,
        })
    }

    pub(crate) fn push(
        &mut self,
        pcm: &[f32],
        channels: NonZeroUsize,
        at: u64,
    ) -> Result<(), BeatPassError> {
        self.check_channels(channels)?;
        let ch = channels.get();
        let frames = pcm.len() / ch;
        if frames == 0 {
            return Ok(());
        }
        let end = at.saturating_add(u64::try_from(frames).unwrap_or(0));
        self.observed_frames = self.observed_frames.max(end);
        let Some(active) = &mut self.active else {
            return Ok(());
        };
        if active.channels.is_none() {
            active.channels = Some(channels);
            active.resize_amps(ch);
        }
        active.ingest(pcm, ch, at, end);
        Ok(())
    }

    pub(crate) fn restore(
        &mut self,
        resume: Option<PercussionResume>,
        taken: &RangeSet<u64>,
    ) -> Result<(), BlobError> {
        let Some(active) = &mut self.active else {
            if resume.is_some() {
                return Err(BlobError::Corrupt);
            }
            self.observed_frames = taken.last().map_or(0, |r| r.end);
            return Ok(());
        };
        let Some(resume) = resume else {
            if !taken.is_empty() {
                return Err(BlobError::Corrupt);
            }
            self.observed_frames = 0;
            return Ok(());
        };
        if resume.rate != active.geom.rate {
            return Err(BlobError::Corrupt);
        }
        let channels = resume
            .channels
            .map(|c| NonZeroUsize::new(usize::from(c)).ok_or(BlobError::Corrupt))
            .transpose()?;
        if let Some(ch) = channels {
            active.resize_amps(ch.get());
        }
        active.channels = channels;
        self.observed_frames = taken.last().map_or(0, |r| r.end);
        let fft_len = active.geom.fft_len;
        active.runs = resume
            .runs
            .into_iter()
            .map(|r| PercussionRun::restore(r, fft_len))
            .collect();
        Ok(())
    }

    pub(crate) fn snapshot(&self, ending: bool) -> PercussionObservations {
        let Some(active) = &self.active else {
            return PercussionObservations::unavailable(self.observed_frames);
        };
        let mut raw: Vec<PercussionEvent> = Vec::new();
        for run in &active.runs {
            raw.extend_from_slice(&run.events);
            if ending {
                run.flush_readonly(active.geom, &mut raw);
            }
        }
        raw.sort_by_key(PercussionEvent::frame);
        PercussionObservations::new(
            run::merge_refractory(raw, active.geom.refractory_frames),
            self.observed_frames,
            true,
        )
    }

    pub(crate) const fn unavailable() -> Self {
        Self {
            active: None,
            observed_frames: 0,
        }
    }

    pub(crate) fn write_resume(&self) -> Option<PercussionResume> {
        let active = self.active.as_ref()?;
        Some(PercussionResume {
            rate: active.geom.rate,
            channels: active.channels.map(|c| u16::try_from(c.get()).unwrap_or(0)),
            runs: active
                .runs
                .iter()
                .map(PercussionRun::write_resume)
                .collect(),
        })
    }
}

impl ActiveKernel {
    fn extend_right(&mut self, run: &mut PercussionRun, pcm: &[f32], ch: usize, edge: usize) {
        let bridge_start = run.end - (run.tail_pcm.len() / ch) as u64;
        let mut buf = std::mem::take(&mut run.tail_pcm);
        buf.extend_from_slice(pcm);
        run.end += (pcm.len() / ch) as u64;
        append_head(run, pcm, ch, edge);
        run.tail_pcm = tail_slice(&buf, ch, edge);
        let hop = self.geom.hop_u64();
        let first = run
            .window
            .as_ref()
            .map_or_else(|| bridge_start.div_ceil(hop), |w| w.last_idx + 1);
        if let Some(last) = run
            .end
            .checked_sub(self.geom.fft_len_u64())
            .map(|s| s / hop)
            && first <= last
        {
            let prev_valid = self.seed_prev(run);
            self.run_windows(
                run,
                PcmWindow(&buf, bridge_start, ch, first..=last),
                prev_valid,
            );
        }
    }

    fn ingest(&mut self, pcm: &[f32], ch: usize, at: u64, end: u64) {
        let edge = self.geom.fft_len.saturating_sub(1);
        let first = self.runs.partition_point(|r| r.end < at);
        let last = self.runs.partition_point(|r| r.start <= end);
        if first == last {
            let run = self.open_run(pcm, at, end, ch, edge);
            self.runs.insert(first, run);
            return;
        }
        let mut absorbed: Vec<PercussionRun> = self.runs.splice(first..last, []).collect();
        let mut merged = absorbed.remove(0);
        if at < merged.start {
            let prefix = &pcm[..usize::try_from(merged.start - at).unwrap_or(0) * ch];
            let left = self.open_run(prefix, at, merged.start, ch, edge);
            merged = self.join_runs(left, merged, ch, edge);
        }
        for next in absorbed {
            if merged.end < next.start {
                let s = usize::try_from(merged.end.saturating_sub(at)).unwrap_or(0) * ch;
                let e = usize::try_from(next.start - at).unwrap_or(0) * ch;
                self.extend_right(&mut merged, &pcm[s..e], ch, edge);
            }
            merged = self.join_runs(merged, next, ch, edge);
        }
        if merged.end < end {
            let s = usize::try_from(merged.end.saturating_sub(at)).unwrap_or(0) * ch;
            self.extend_right(&mut merged, &pcm[s..], ch, edge);
        }
        self.runs.insert(first, merged);
    }

    fn join_runs(
        &mut self,
        mut left: PercussionRun,
        mut right: PercussionRun,
        ch: usize,
        edge: usize,
    ) -> PercussionRun {
        let bridge_start = left.end - (left.tail_pcm.len() / ch) as u64;
        let mut bridge = std::mem::take(&mut left.tail_pcm);
        bridge.extend_from_slice(&right.head_pcm);
        let bridge_end = right.start + (right.head_pcm.len() / ch) as u64;
        append_head(&mut left, &right.head_pcm, ch, edge);
        left.tail_pcm = if right.tail_pcm.len() / ch >= edge {
            right.tail_pcm
        } else {
            tail_slice(&bridge, ch, edge)
        };
        left.end = right.end;

        let (hop, len) = (self.geom.hop_u64(), self.geom.fft_len_u64());
        let mut prev_valid = self.seed_prev(&left);
        let bridge_first = left
            .window
            .as_ref()
            .map_or_else(|| bridge_start.div_ceil(hop), |w| w.last_idx + 1);
        let limit = right.window.as_ref().map_or_else(
            || bridge_end.saturating_sub(len) / hop,
            |w| w.first_idx.saturating_sub(1),
        );
        if let Some(hi) = bridge_end.checked_sub(len).map(|s| (s / hop).min(limit))
            && bridge_first <= hi
        {
            prev_valid = self.run_windows(
                &mut left,
                PcmWindow(&bridge, bridge_start, ch, bridge_first..=hi),
                prev_valid,
            );
        }
        if let Some(rw) = right.window.as_ref()
            && prev_valid
            && !right.left_flux.is_empty()
        {
            right.left_flux[0] = reduce_amps(
                &self.prev_amps,
                &rw.first_amps,
                ch,
                right.left_flux[0][rconsts::FLATNESS_SLOT],
            );
        }
        let mut r_idx = right
            .window
            .as_ref()
            .map_or(right.right_start_idx, |w| w.first_idx);
        for flux in right.left_flux {
            left.push_flux(r_idx, flux, self.geom);
            r_idx = r_idx.saturating_add(1);
        }
        if right.right_emitted_any {
            for ev in right.events {
                run::push_event(&mut left.events, ev);
            }
            left.right_start_idx = right.right_start_idx;
            left.right_flux = right.right_flux;
            left.right_emitted_any = true;
        }
        if let Some(rw) = right.window {
            match &mut left.window {
                Some(lw) => {
                    lw.last_idx = rw.last_idx;
                    lw.last_amps = rw.last_amps;
                }
                None => left.window = Some(rw),
            }
        }
        left
    }

    fn measure_window(&mut self, win: &[f32], ch: usize, prev_valid: bool) -> FrameFlux {
        let (mut flat_num, mut flat_den) = (0.0_f64, 0.0_f64);
        for c in 0..ch {
            for (dst, frame) in self.window.iter_mut().zip(win.chunks_exact(ch)) {
                *dst = frame[c];
            }
            if self.fft.forward(&self.window, &mut self.spectrum).is_err() {
                continue;
            }
            let (re, im, base) = (
                self.spectrum.re(),
                self.spectrum.im(),
                c * consts::PERCUSSION_AMP_SLOTS,
            );
            for (b, range) in self.geom.bands.iter().enumerate() {
                self.curr_amps[base + b] = range
                    .map_or(0.0, |r| band_rms(re, im, r))
                    .to_f32()
                    .unwrap_or(0.0);
            }
            for (h, range) in self.geom.harm.iter().enumerate() {
                self.curr_amps[base + rconsts::BANDS + h] = range
                    .map_or(0.0, |r| band_rms(re, im, r))
                    .to_f32()
                    .unwrap_or(0.0);
            }
            if let Some(r) = self.geom.bands[rconsts::BAND_ATTACK_MID] {
                let (flat, power) = spectral_flatness_with_power(re, im, r);
                flat_num += flat * power;
                flat_den += power;
            }
        }
        let flatness = if flat_den > rconsts::EPS {
            (flat_num / flat_den).to_f32().unwrap_or(0.0)
        } else {
            0.0
        };
        let prev = prev_valid.then_some(self.prev_amps.as_slice());
        reduce_amps(
            prev.unwrap_or(&self.curr_amps),
            &self.curr_amps,
            ch,
            flatness,
        )
    }

    fn open_run(
        &mut self,
        pcm: &[f32],
        at: u64,
        end: u64,
        ch: usize,
        edge: usize,
    ) -> PercussionRun {
        let mut run = PercussionRun::new(at, end, ch, edge, pcm);
        let hop = self.geom.hop_u64();
        if let Some(hi) = end.checked_sub(self.geom.fft_len_u64()).map(|s| s / hop) {
            self.run_windows(
                &mut run,
                PcmWindow(pcm, at, ch, at.div_ceil(hop)..=hi),
                false,
            );
        }
        run
    }

    fn run_windows(
        &mut self,
        run: &mut PercussionRun,
        win: PcmWindow<'_>,
        mut prev_valid: bool,
    ) -> bool {
        let (buf, base, ch, hop) = (win.0, win.1, win.2, self.geom.hop_u64());
        for idx in win.3 {
            let win_start = idx * hop;
            if win_start < base {
                continue;
            }
            let rel = usize::try_from(win_start - base).unwrap_or(0);
            let flux = self.measure_window(
                &buf[rel * ch..(rel + self.geom.fft_len) * ch],
                ch,
                prev_valid,
            );
            self.prev_amps.copy_from_slice(&self.curr_amps);
            match &mut run.window {
                Some(w) if prev_valid => {
                    w.last_idx = idx;
                    w.last_amps.copy_from_slice(&self.curr_amps);
                }
                _ => {
                    let amps: Box<[f32]> = self.curr_amps.clone().into_boxed_slice();
                    run.window = Some(RunWindow {
                        first_idx: idx,
                        last_idx: idx,
                        first_amps: amps.clone(),
                        last_amps: amps,
                    });
                }
            }
            prev_valid = true;
            run.push_flux(idx, flux, self.geom);
        }
        prev_valid
    }

    fn resize_amps(&mut self, ch: usize) {
        let len = ch * consts::PERCUSSION_AMP_SLOTS;
        self.prev_amps.resize(len, 0.0);
        self.curr_amps.resize(len, 0.0);
    }

    fn seed_prev(&mut self, run: &PercussionRun) -> bool {
        run.window.as_ref().is_some_and(|w| {
            self.prev_amps.copy_from_slice(&w.last_amps);
            true
        })
    }
}

fn append_head(run: &mut PercussionRun, pcm: &[f32], ch: usize, edge: usize) {
    if run.start > 0 {
        let need = edge.saturating_sub(run.head_pcm.len() / ch);
        run.head_pcm
            .extend_from_slice(&pcm[..(pcm.len() / ch).min(need) * ch]);
    }
}

fn tail_slice(pcm: &[f32], ch: usize, edge: usize) -> Vec<f32> {
    pcm[pcm.len() - (pcm.len() / ch).min(edge) * ch..].to_vec()
}

fn pass_err(reason: &'static str) -> BeatPassError {
    BeatPassError::Resample {
        reason: reason.into(),
    }
}
