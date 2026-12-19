//! Per-run bounded edge PCM tails, flux halos, spectral voice scoring, and refractory merging.

use std::collections::VecDeque;

use num_traits::ToPrimitive;

use crate::{
    PercussionEvent,
    progress::{FrameFluxResume, PercussionRunResume, PercussionWindowResume},
};

pub(super) type FrameFlux = FrameFluxResume;

pub(super) mod consts {
    pub(in crate::beat::percussion) const BANDS: usize = 5;
    pub(super) const HARM_BANDS: usize = 8;
    pub(super) const NUM_VOICES: usize = 3;
    pub(super) const FLUX_OFFSET: usize = 5;
    pub(super) const HARM_FLUX_SLOT: usize = 10;
    pub(in crate::beat::percussion) const FLATNESS_SLOT: usize = 11;
    pub(in crate::beat::percussion) const BAND_ATTACK_MID: usize = 3;
    pub(super) const BAND_HAT: usize = 4;
    pub(super) const PEAK_HALF_WIDTH: usize = 2;
    pub(in crate::beat::percussion) const EPS: f64 = 1e-12;
}

#[derive(Clone)]
pub(super) struct RunWindow {
    pub(super) first_idx: u64,
    pub(super) last_idx: u64,
    pub(super) first_amps: Box<[f32]>,
    pub(super) last_amps: Box<[f32]>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct BinRange {
    lo: usize,
    hi: usize,
}

impl BinRange {
    fn for_band(hz: (f64, f64), rate: u32, fft_len: usize, bins: usize) -> Option<Self> {
        const MAX_NYQUIST_FRAC: f64 = 0.45;
        let hi_hz = hz.1.min(f64::from(rate) * MAX_NYQUIST_FRAC);
        if hz.0 >= hi_hz || bins <= 1 {
            return None;
        }
        let bin_hz = f64::from(rate) / fft_len.to_f64()?;
        let lo = (hz.0 / bin_hz).floor().to_usize()?.clamp(1, bins - 1);
        let hi = (hi_hz / bin_hz).ceil().to_usize()?.clamp(lo, bins - 1);
        Some(Self { lo, hi })
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Geometry {
    pub(super) rate: u32,
    pub(super) fft_len: usize,
    hop: usize,
    pub(super) bands: [Option<BinRange>; consts::BANDS],
    pub(super) harm: [Option<BinRange>; consts::HARM_BANDS],
    pub(super) refractory_frames: u64,
    center_offset: u64,
}

impl Geometry {
    pub(super) fn fft_len_u64(self) -> u64 {
        u64::try_from(self.fft_len).unwrap_or(1)
    }

    pub(super) fn for_rate(rate: u32) -> Option<Self> {
        const SUB_LOW_HZ: (f64, f64) = (40.0, 130.0);
        const BODY_HZ: (f64, f64) = (130.0, 320.0);
        const LOW_MID_HZ: (f64, f64) = (320.0, 1_200.0);
        const ATTACK_MID_HZ: (f64, f64) = (1_200.0, 4_500.0);
        const HAT_HZ: (f64, f64) = (5_500.0, 12_000.0);
        const HARM_RANGE_HZ: (f64, f64) = (80.0, 2_500.0);
        const REFRACTORY_SECONDS: f64 = 0.035;

        let fft_len = crate::consts::percussion_fft_len(rate)?;
        let hop = (fft_len / crate::consts::PERCUSSION_FFT_HOP_DIVISOR).max(1);
        let bins = fft_len / 2 + 1;
        let bands = [SUB_LOW_HZ, BODY_HZ, LOW_MID_HZ, ATTACK_MID_HZ, HAT_HZ]
            .map(|hz| BinRange::for_band(hz, rate, fft_len, bins));
        let (log_lo, log_span) = (
            HARM_RANGE_HZ.0.ln(),
            HARM_RANGE_HZ.1.ln() - HARM_RANGE_HZ.0.ln(),
        );
        let harm = std::array::from_fn(|i| {
            let denom = consts::HARM_BANDS.to_f64()?;
            let a = (log_lo + log_span * i.to_f64()? / denom).exp();
            let b = (log_lo + log_span * (i + 1).to_f64()? / denom).exp();
            BinRange::for_band((a, b), rate, fft_len, bins)
        });
        let refractory_frames = (REFRACTORY_SECONDS * f64::from(rate))
            .round()
            .to_u64()
            .unwrap_or(0);
        let center_offset = u64::try_from((fft_len - hop) / 2).unwrap_or(0);
        Some(Self {
            rate,
            fft_len,
            hop,
            bands,
            harm,
            refractory_frames,
            center_offset,
        })
    }

    pub(super) fn frame_center(self, idx: u64) -> u64 {
        idx.saturating_mul(self.hop_u64())
            .saturating_add(self.center_offset)
    }

    pub(super) fn hop_u64(self) -> u64 {
        u64::try_from(self.hop).unwrap_or(1)
    }
}

pub(super) struct PercussionRun {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) head_pcm: Vec<f32>,
    pub(super) tail_pcm: Vec<f32>,
    pub(super) window: Option<RunWindow>,
    pub(super) left_flux: Vec<FrameFlux>,
    left_clamped_until: u64,
    pub(super) right_emitted_any: bool,
    pub(super) right_start_idx: u64,
    pub(super) right_flux: VecDeque<FrameFlux>,
    pub(super) events: Vec<PercussionEvent>,
}

impl PercussionRun {
    const FLUX_HALO: usize = crate::consts::PERCUSSION_FLUX_HALO;
    const MIN_FLUX_WIN: usize = crate::consts::PERCUSSION_MAX_FLUX_LEN;

    fn drain_ready_right(&mut self, geom: Geometry) {
        if self.start == 0 && self.right_start_idx == 0 {
            let halo_u64 = Self::FLUX_HALO as u64;
            while self.left_clamped_until < halo_u64 {
                let offset = self.left_clamped_until.to_usize().unwrap_or(0);
                if offset + Self::FLUX_HALO >= self.right_flux.len() {
                    break;
                }
                let end = (offset + Self::FLUX_HALO + 1).min(self.right_flux.len());
                let idx = self.left_clamped_until;
                if let Some(ev) = detect_at_slice(
                    self.right_flux.make_contiguous(),
                    0,
                    offset,
                    end,
                    idx,
                    geom,
                    idx == 0,
                ) {
                    push_event(&mut self.events, ev);
                }
                self.left_clamped_until = self.left_clamped_until.saturating_add(1);
            }
        }
        while self.right_flux.len() >= Self::MIN_FLUX_WIN {
            let center_idx = self.right_start_idx + Self::FLUX_HALO as u64;
            let slice = self.right_flux.make_contiguous();
            if let Some(ev) = detect_at_slice(
                slice,
                0,
                Self::FLUX_HALO,
                Self::MIN_FLUX_WIN,
                center_idx,
                geom,
                false,
            ) {
                push_event(&mut self.events, ev);
            }
            let _ = self.right_flux.pop_front();
            self.right_start_idx = self.right_start_idx.saturating_add(1);
            self.right_emitted_any = true;
        }
    }

    pub(super) fn flush_readonly(&self, geom: Geometry, out: &mut Vec<PercussionEvent>) {
        let first_idx = self.window.as_ref().map_or(0, |w| w.first_idx);
        if self.start > 0 && !self.right_emitted_any {
            flush_slice(
                &self.left_flux,
                first_idx,
                1,
                self.left_flux.len(),
                geom,
                false,
                out,
            );
            return;
        }
        let right: Vec<FrameFlux> = self.right_flux.iter().copied().collect();
        let start = if self.start > 0 {
            let end = (Self::FLUX_HALO + 1).min(self.left_flux.len());
            flush_slice(&self.left_flux, first_idx, 1, end, geom, false, out);
            Self::FLUX_HALO
        } else if self.right_start_idx == 0 {
            self.left_clamped_until.to_usize().unwrap_or(0)
        } else {
            Self::FLUX_HALO
        };
        flush_slice(
            &right,
            self.right_start_idx,
            start,
            right.len(),
            geom,
            self.start == 0,
            out,
        );
    }

    pub(super) fn new(start: u64, end: u64, ch: usize, max_edge: usize, pcm: &[f32]) -> Self {
        let frames = pcm.len() / ch;
        let head_pcm = if start == 0 {
            Vec::new()
        } else {
            pcm[..frames.min(max_edge) * ch].to_vec()
        };
        let tail_pcm = pcm[pcm.len() - frames.min(max_edge) * ch..].to_vec();
        Self {
            start,
            end,
            head_pcm,
            tail_pcm,
            window: None,
            left_flux: Vec::new(),
            left_clamped_until: 0,
            right_emitted_any: false,
            right_start_idx: 0,
            right_flux: VecDeque::new(),
            events: Vec::new(),
        }
    }

    pub(super) fn push_flux(&mut self, idx: u64, flux: FrameFlux, geom: Geometry) {
        if self.start > 0 {
            if self.left_flux.len() < Self::MIN_FLUX_WIN {
                self.left_flux.push(flux);
            }
            if self.left_flux.len() == 1 {
                return;
            }
        }
        if self.right_flux.is_empty() {
            self.right_start_idx = idx;
        }
        self.right_flux.push_back(flux);
        self.drain_ready_right(geom);
    }

    pub(super) fn restore(r: PercussionRunResume, fft_len: usize) -> Self {
        let shape = r.shape(fft_len);
        let window = shape
            .window
            .zip(r.window)
            .map(|((first_idx, last_idx), w)| RunWindow {
                first_idx,
                last_idx,
                first_amps: w.first_amps,
                last_amps: w.last_amps,
            });
        Self {
            start: r.start,
            end: r.end,
            head_pcm: r.head_pcm.into_vec(),
            tail_pcm: r.tail_pcm.into_vec(),
            window,
            left_flux: r.left_flux,
            left_clamped_until: shape.left_clamped,
            right_emitted_any: shape.right_emitted,
            right_start_idx: shape.right_start,
            right_flux: r.right_flux.into_iter().collect(),
            events: r
                .events
                .into_iter()
                .map(|(f, k, s, a)| PercussionEvent::from_raw(f, k, s, a))
                .collect(),
        }
    }

    pub(super) fn write_resume(&self) -> PercussionRunResume {
        PercussionRunResume {
            start: self.start,
            end: self.end,
            head_pcm: self.head_pcm.clone().into_boxed_slice(),
            tail_pcm: self.tail_pcm.clone().into_boxed_slice(),
            window: self.window.as_ref().map(|w| PercussionWindowResume {
                first_amps: w.first_amps.clone(),
                last_amps: w.last_amps.clone(),
            }),
            left_flux: self.left_flux.clone(),
            right_flux: self.right_flux.iter().copied().collect(),
            events: self
                .events
                .iter()
                .map(|e| (e.frame(), e.kick_raw(), e.snare_raw(), e.accent_raw()))
                .collect(),
        }
    }
}

fn flush_slice(
    frames: &[FrameFlux],
    base_idx: u64,
    start_center: usize,
    end_center: usize,
    geom: Geometry,
    skip_zero: bool,
    out: &mut Vec<PercussionEvent>,
) {
    for center in start_center..end_center {
        let lo = center.saturating_sub(crate::consts::PERCUSSION_FLUX_HALO);
        let hi = (center + crate::consts::PERCUSSION_FLUX_HALO + 1).min(frames.len());
        let idx = base_idx.saturating_add(center as u64);
        if let Some(ev) = detect_at_slice(frames, lo, center, hi, idx, geom, skip_zero && idx == 0)
        {
            push_event(out, ev);
        }
    }
}

pub(super) fn reduce_amps(prev: &[f32], curr: &[f32], ch: usize, flatness: f32) -> FrameFlux {
    let (mut rms, mut flux, mut harm) =
        ([0.0_f64; consts::BANDS], [0.0_f64; consts::BANDS], 0.0_f64);
    for c in 0..ch {
        let base = c * crate::consts::PERCUSSION_AMP_SLOTS;
        for b in 0..consts::BANDS {
            let cur = f64::from(curr[base + b]);
            rms[b] = rms[b].max(cur);
            flux[b] = flux[b].max((cur - f64::from(prev[base + b])).max(0.0));
        }
        let ch_harm = (0..consts::HARM_BANDS).fold(0.0_f64, |acc, h| {
            let slot = base + consts::BANDS + h;
            acc + (f64::from(curr[slot]) - f64::from(prev[slot])).max(0.0)
        });
        harm = harm.max(ch_harm);
    }
    let mut out = [0.0_f32; crate::consts::PERCUSSION_FLUX_SLOTS];
    for b in 0..consts::BANDS {
        out[b] = rms[b].to_f32().unwrap_or(0.0);
        out[consts::FLUX_OFFSET + b] = flux[b].to_f32().unwrap_or(0.0);
    }
    out[consts::HARM_FLUX_SLOT] = harm.to_f32().unwrap_or(0.0);
    out[consts::FLATNESS_SLOT] = flatness;
    out
}

pub(super) fn band_rms(re: &[f32], im: &[f32], range: BinRange) -> f64 {
    let count = (range.hi - range.lo + 1).max(1).to_f64().unwrap_or(1.0);
    let sum = (range.lo..=range.hi).fold(0.0_f64, |acc, b| {
        let (r, i) = (f64::from(re[b]), f64::from(im[b]));
        acc + r.mul_add(r, i * i)
    });
    (sum / count).sqrt()
}

pub(super) fn spectral_flatness_with_power(re: &[f32], im: &[f32], range: BinRange) -> (f64, f64) {
    let inv = 1.0 / (range.hi - range.lo + 1).max(1).to_f64().unwrap_or(1.0);
    let (log_sum, lin_sum) = (range.lo..=range.hi).fold((0.0_f64, 0.0_f64), |(l, s), b| {
        let (r, i) = (f64::from(re[b]), f64::from(im[b]));
        let p = r.mul_add(r, i * i);
        (l + (p + consts::EPS).ln(), s + p)
    });
    if lin_sum <= consts::EPS {
        (0.0, 0.0)
    } else {
        (
            ((log_sum * inv).exp() / (lin_sum * inv + consts::EPS)).clamp(0.0, 1.0),
            lin_sum,
        )
    }
}

fn kick_score(frames: &[FrameFlux], lo: usize, center: usize, hi: usize) -> f64 {
    const KICK_LOW_BACK: usize = 1;
    const KICK_LOW_AHEAD: usize = 2;
    const KICK_BODY_RADIUS: usize = 1;
    const KICK_MAX_HAT_TO_LOW_RATIO: f64 = 2.2;

    let f = frames[center];
    if f64::from(f[consts::BAND_HAT])
        > KICK_MAX_HAT_TO_LOW_RATIO * f64::from(f[0]).max(f64::from(f[1])).max(consts::EPS)
    {
        return 0.0;
    }
    let slice_max = |a: usize, b: usize, slot: usize| {
        frames[a..b]
            .iter()
            .fold(0.0_f64, |acc, x| acc.max(f64::from(x[slot])))
    };
    let f_low = slice_max(
        center.saturating_sub(KICK_LOW_BACK).max(lo),
        (center + KICK_LOW_AHEAD + 1).min(hi),
        consts::FLUX_OFFSET,
    );
    let f_body = slice_max(
        center.saturating_sub(KICK_BODY_RADIUS).max(lo),
        (center + KICK_BODY_RADIUS + 1).min(hi),
        consts::FLUX_OFFSET + 1,
    );
    (f_low * f_body * f64::from(f[consts::FLUX_OFFSET + consts::BAND_ATTACK_MID])).cbrt()
}

fn snare_score(frames: &[FrameFlux], center: usize, hi: usize) -> f64 {
    const BAND_LOW_MID: usize = 2;
    const SNARE_TAIL_START: usize = 8;
    const SNARE_TAIL_END: usize = 16;
    const SNARE_MIN_FLATNESS: f64 = 0.18;
    const SNARE_FULL_FLATNESS: f64 = 0.35;
    const SNARE_MAX_HAT_RATIO: f64 = 1.6;
    const SNARE_DECAY_RATIO: f64 = 1.45;

    let f = frames[center];
    let flat = f64::from(f[consts::FLATNESS_SLOT]);
    let body_att =
        (f64::from(f[1]) + f64::from(f[BAND_LOW_MID]) + f64::from(f[consts::BAND_ATTACK_MID]))
            .max(consts::EPS);
    if flat < SNARE_MIN_FLATNESS || f64::from(f[consts::BAND_HAT]) > SNARE_MAX_HAT_RATIO * body_att
    {
        return 0.0;
    }
    let (tail_lo, tail_hi) = (
        (center + SNARE_TAIL_START).min(hi),
        (center + SNARE_TAIL_END).min(hi),
    );
    if tail_hi > tail_lo {
        let tail_mean = frames[tail_lo..tail_hi]
            .iter()
            .map(|x| f64::from(x[consts::BAND_ATTACK_MID]) + f64::from(x[BAND_LOW_MID]))
            .sum::<f64>()
            / (tail_hi - tail_lo).to_f64().unwrap_or(1.0);
        let peak_rms = frames[center..(center + consts::PEAK_HALF_WIDTH + 1).min(hi)]
            .iter()
            .fold(0.0_f64, |acc, x| {
                acc.max(f64::from(x[consts::BAND_ATTACK_MID]) + f64::from(x[BAND_LOW_MID]))
            });
        if peak_rms < SNARE_DECAY_RATIO * tail_mean {
            return 0.0;
        }
    }
    let weight =
        ((flat - SNARE_MIN_FLATNESS) / (SNARE_FULL_FLATNESS - SNARE_MIN_FLATNESS)).clamp(0.0, 1.0);
    ((f64::from(f[consts::FLUX_OFFSET + 1]) + f64::from(f[consts::FLUX_OFFSET + BAND_LOW_MID]))
        * f64::from(f[consts::FLUX_OFFSET + consts::BAND_ATTACK_MID]))
    .sqrt()
        * weight
}

fn median_f64(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mid = values.len() / 2;
    *values.select_nth_unstable_by(mid, f64::total_cmp).1
}

fn is_local_max(values: &[f64], rel: usize) -> bool {
    let val = values[rel];
    let (lo, hi) = (
        rel.saturating_sub(consts::PEAK_HALF_WIDTH),
        (rel + consts::PEAK_HALF_WIDTH + 1).min(values.len()),
    );
    val > 0.0
        && hi - lo > 1
        && values[lo..hi].iter().enumerate().all(|(i, &o)| {
            let abs = lo + i;
            abs == rel || o < val || (o == val && abs > rel)
        })
}

fn sub_hop_frame(values: &[f64], rel: usize, idx: u64, geom: Geometry) -> u64 {
    const HALF: f64 = 0.5;

    let base = geom.frame_center(idx);
    if rel == 0 || rel + 1 >= values.len() {
        return base;
    }
    let (y0, y1, y2) = (values[rel - 1], values[rel], values[rel + 1]);
    let denom = y0 - 2.0 * y1 + y2;
    if denom.abs() < consts::EPS {
        return base;
    }
    let shift = ((HALF * (y0 - y2) / denom).clamp(-HALF, HALF) * geom.hop.to_f64().unwrap_or(0.0))
        .round()
        .to_i64()
        .unwrap_or(0);
    base.checked_add_signed(shift).unwrap_or(base)
}

fn detect_at_slice(
    frames: &[FrameFlux],
    lo: usize,
    center: usize,
    hi: usize,
    idx: u64,
    geom: Geometry,
    skip: bool,
) -> Option<PercussionEvent> {
    const MIN_SLICE_LEN: usize = 3;
    const VOICE_FLOOR: f64 = 1e-4;
    const KICK_LOCAL_RATIO: f64 = 2.6;
    const SNARE_LOCAL_RATIO: f64 = 2.8;
    const ACCENT_LOCAL_RATIO: f64 = 2.8;
    const ACCENT_MAX_FLATNESS: f64 = 0.32;

    let len = hi.saturating_sub(lo);
    if skip || !(MIN_SLICE_LEN..=crate::consts::PERCUSSION_MAX_FLUX_LEN).contains(&len) {
        return None;
    }
    let rel = center - lo;
    let mut kicks = [0.0_f64; crate::consts::PERCUSSION_MAX_FLUX_LEN];
    let mut snares = [0.0_f64; crate::consts::PERCUSSION_MAX_FLUX_LEN];
    let mut accents = [0.0_f64; crate::consts::PERCUSSION_MAX_FLUX_LEN];
    for (i, p) in (lo..hi).enumerate() {
        kicks[i] = kick_score(frames, lo, p, hi);
        snares[i] = snare_score(frames, p, hi);
        accents[i] = if f64::from(frames[p][consts::FLATNESS_SLOT]) > ACCENT_MAX_FLATNESS {
            0.0
        } else {
            f64::from(frames[p][consts::HARM_FLUX_SLOT])
        };
    }
    let (k_slice, s_slice, a_slice) = (&kicks[..len], &snares[..len], &accents[..len]);
    let mut scratch = [0.0_f64; crate::consts::PERCUSSION_MAX_FLUX_LEN];
    let mut is_hit = |slice: &[f64], ratio: f64| {
        scratch[..len].copy_from_slice(slice);
        is_local_max(slice, rel)
            && slice[rel] > VOICE_FLOOR.max(ratio * median_f64(&mut scratch[..len]))
    };
    let (k_hit, s_hit, a_hit) = (
        is_hit(k_slice, KICK_LOCAL_RATIO),
        is_hit(s_slice, SNARE_LOCAL_RATIO),
        is_hit(a_slice, ACCENT_LOCAL_RATIO),
    );
    if !k_hit && !s_hit && !a_hit {
        return None;
    }
    let active = if k_hit {
        k_slice
    } else if s_hit {
        s_slice
    } else {
        a_slice
    };
    let frame = sub_hop_frame(active, rel, idx, geom);
    let enc = |hit, v| {
        if hit {
            PercussionEvent::encode_amp(v)
        } else {
            0
        }
    };
    let ev = PercussionEvent::from_raw(
        frame,
        enc(k_hit, k_slice[rel]),
        enc(s_hit, s_slice[rel]),
        enc(a_hit, a_slice[rel]),
    );
    (!ev.is_empty()).then_some(ev)
}

pub(super) fn push_event(events: &mut Vec<PercussionEvent>, ev: PercussionEvent) {
    if let Some(last) = events.last_mut()
        && last.frame() == ev.frame()
    {
        *last = PercussionEvent::from_raw(
            last.frame(),
            last.kick_raw().max(ev.kick_raw()),
            last.snare_raw().max(ev.snare_raw()),
            last.accent_raw().max(ev.accent_raw()),
        );
        return;
    }
    if events.len() < crate::consts::PERCUSSION_MAX_EVENTS {
        events.push(ev);
    }
}

fn event_voices(ev: PercussionEvent) -> [u16; consts::NUM_VOICES] {
    [ev.kick_raw(), ev.snare_raw(), ev.accent_raw()]
}

const fn event_from_voices(frame: u64, [k, s, a]: [u16; consts::NUM_VOICES]) -> PercussionEvent {
    PercussionEvent::from_raw(frame, k, s, a)
}

fn apply_voice_refractory(
    prev: &mut PercussionEvent,
    v: usize,
    cur: &mut u16,
    frame: u64,
    min_sep: u64,
) {
    let mut old = event_voices(*prev);
    if prev.frame() == frame {
        old[v] = old[v].max(*cur);
        *cur = 0;
    } else if frame.saturating_sub(prev.frame()) < min_sep {
        if *cur > old[v] {
            old[v] = 0;
        } else {
            *cur = 0;
        }
    }
    *prev = event_from_voices(prev.frame(), old);
}

pub(super) fn merge_refractory(raw: Vec<PercussionEvent>, min_sep: u64) -> Vec<PercussionEvent> {
    let mut out: Vec<PercussionEvent> = Vec::with_capacity(raw.len());
    let mut last_idx = [None::<usize>; consts::NUM_VOICES];
    for ev in raw {
        let (frame, mut cur) = (ev.frame(), event_voices(ev));
        for v in 0..consts::NUM_VOICES {
            if cur[v] > 0
                && let Some(i) = last_idx[v]
            {
                apply_voice_refractory(&mut out[i], v, &mut cur[v], frame, min_sep);
            }
        }
        if cur.iter().any(|&a| a > 0) {
            let idx = if let Some(last) = out.last_mut()
                && last.frame() == frame
            {
                let old = event_voices(*last);
                let [k, s, a] = old;
                let [ck, cs, ca] = cur;
                *last = PercussionEvent::from_raw(frame, k.max(ck), s.max(cs), a.max(ca));
                out.len() - 1
            } else {
                out.push(event_from_voices(frame, cur));
                out.len() - 1
            };
            for (v, &amp) in cur.iter().enumerate() {
                if amp > 0 {
                    last_idx[v] = Some(idx);
                }
            }
        }
    }
    out.retain(|e| !e.is_empty());
    out.truncate(crate::consts::PERCUSSION_MAX_EVENTS);
    out
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn refractory_merges_independently_per_voice_and_coincident_hits() {
        let e = PercussionEvent::from_raw;
        assert_eq!(
            merge_refractory(vec![e(0, 100, 0, 0), e(10, 0, 80, 0), e(20, 200, 0, 0)], 35),
            vec![e(10, 0, 80, 0), e(20, 200, 0, 0)]
        );
        assert_eq!(
            merge_refractory(vec![e(0, 200, 0, 0), e(10, 0, 80, 0), e(20, 100, 0, 0)], 35),
            vec![e(0, 200, 0, 0), e(10, 0, 80, 0)]
        );
        assert_eq!(
            merge_refractory(vec![e(0, 100, 80, 0), e(20, 200, 0, 0)], 35),
            vec![e(0, 0, 80, 0), e(20, 200, 0, 0)]
        );
        assert_eq!(
            merge_refractory(vec![e(10, 100, 0, 0), e(10, 0, 80, 0)], 35),
            vec![e(10, 100, 80, 0)]
        );
    }
}
