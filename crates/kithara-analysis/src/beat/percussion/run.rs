//! Per-run bounded edge PCM tails, flux halos, spectral voice scoring, and refractory merging.

use std::collections::VecDeque;

use num_traits::ToPrimitive;

use crate::{
    PercussionEvent,
    progress::{PercussionRunResume, PercussionWindowResume},
};

pub(super) type ChannelFlux = [f32; crate::consts::PERCUSSION_FLUX_SLOTS];

pub(super) mod consts {
    pub(in crate::beat::percussion) const BANDS: usize = 5;
    pub(super) const HARM_BANDS: usize = 8;
    pub(super) const NUM_VOICES: usize = crate::PercussionEvent::VOICES;
    pub(in crate::beat::percussion) const FLATNESS_AMP_SLOT: usize = BANDS + HARM_BANDS;
    pub(super) const KICK_LOW_FLUX: usize = 0;
    pub(super) const KICK_BODY_FLUX: usize = 1;
    pub(super) const KICK_ATT_FLUX: usize = 2;
    pub(super) const SNARE_FLUX: usize = 3;
    pub(super) const SNARE_FLAT: usize = 4;
    pub(super) const MID_ATT_RMS: usize = 5;
    pub(super) const ACCENT_RAW: usize = 6;
    pub(in crate::beat::percussion) const BAND_ATTACK_MID: usize = 3;
    pub(super) const PEAK_HALF_WIDTH: usize = 2;
    pub(super) const KICK_MIN_ATT_TO_LOW_RATIO: f64 = 0.015;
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
    pub(super) inv_fft_len: f64,
    pub(super) hop: u64,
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
        const BAND_HZ: [(f64, f64); consts::BANDS] = [
            (40.0, 130.0),
            (130.0, 320.0),
            (320.0, 1_200.0),
            (1_200.0, 4_500.0),
            (5_500.0, 12_000.0),
        ];
        const HARM_RANGE_HZ: (f64, f64) = (80.0, 2_500.0);
        const REFRACTORY_SECONDS: f64 = 0.035;

        let fft_len = crate::consts::percussion_fft_len(rate)?;
        let inv_fft_len = 1.0 / fft_len.to_f64()?;
        let hop_usize = (fft_len / crate::consts::PERCUSSION_FFT_HOP_DIVISOR).max(1);
        let bins = fft_len / 2 + 1;
        let bands = BAND_HZ.map(|hz| BinRange::for_band(hz, rate, fft_len, bins));
        let (log_lo, log_span) = (
            HARM_RANGE_HZ.0.ln(),
            HARM_RANGE_HZ.1.ln() - HARM_RANGE_HZ.0.ln(),
        );
        let denom = consts::HARM_BANDS.to_f64()?;
        let harm = std::array::from_fn(|i| {
            let a = (log_lo + log_span * i.to_f64()? / denom).exp();
            let b = (log_lo + log_span * (i + 1).to_f64()? / denom).exp();
            BinRange::for_band((a, b), rate, fft_len, bins)
        });
        let refractory_frames = (REFRACTORY_SECONDS * f64::from(rate))
            .round()
            .to_u64()
            .unwrap_or(0);
        let center_offset = u64::try_from((fft_len - hop_usize) / 2).unwrap_or(0);
        let hop = u64::try_from(hop_usize).unwrap_or(1);
        Some(Self {
            rate,
            fft_len,
            inv_fft_len,
            hop,
            bands,
            harm,
            refractory_frames,
            center_offset,
        })
    }

    pub(super) fn frame_center(self, idx: u64) -> u64 {
        idx.saturating_mul(self.hop)
            .saturating_add(self.center_offset)
    }
}

#[derive(Default)]
pub(super) struct PercussionRun {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) head_pcm: Vec<f32>,
    pub(super) tail_pcm: Vec<f32>,
    pub(super) window: Option<RunWindow>,
    pub(super) left_flux: Vec<ChannelFlux>,
    left_clamped_until: u64,
    pub(super) right_emitted_any: bool,
    pub(super) right_start_idx: u64,
    pub(super) right_flux: VecDeque<ChannelFlux>,
    pub(super) events: Vec<PercussionEvent>,
}

impl PercussionRun {
    const FLUX_HALO: usize = crate::consts::PERCUSSION_FLUX_HALO;
    const MIN_FLUX_WIN: usize = crate::consts::PERCUSSION_MAX_FLUX_LEN;

    fn drain_ready_right(&mut self, ch: usize, geom: Geometry) {
        if self.start == 0 && self.right_start_idx == 0 {
            while self.left_clamped_until < Self::FLUX_HALO as u64 {
                let offset = self.left_clamped_until.to_usize().unwrap_or(0);
                let right_wins = self.right_flux.len() / ch;
                if offset + Self::FLUX_HALO >= right_wins {
                    break;
                }
                let end = (offset + Self::FLUX_HALO + 1).min(right_wins);
                let idx = self.left_clamped_until;
                let s = self.right_flux.make_contiguous();
                if let Some(ev) = detect_at_slice(s, ch, (0, offset, end), idx, geom, idx == 0) {
                    push_event(&mut self.events, ev);
                }
                self.left_clamped_until = self.left_clamped_until.saturating_add(1);
            }
        }
        while self.right_flux.len() / ch >= Self::MIN_FLUX_WIN {
            let idx = self.right_start_idx + Self::FLUX_HALO as u64;
            let s = self.right_flux.make_contiguous();
            let span = (0, Self::FLUX_HALO, Self::MIN_FLUX_WIN);
            if let Some(ev) = detect_at_slice(s, ch, span, idx, geom, false) {
                push_event(&mut self.events, ev);
            }
            let _ = self.right_flux.drain(..ch);
            self.right_start_idx = self.right_start_idx.saturating_add(1);
            self.right_emitted_any = true;
        }
    }

    pub(super) fn flush_readonly(&self, ch: usize, geom: Geometry, out: &mut Vec<PercussionEvent>) {
        let first_idx = self.window.as_ref().map_or(0, |w| w.first_idx);
        if self.start > 0 {
            let left_wins = self.left_flux.len() / ch;
            let end = if self.right_emitted_any {
                (Self::FLUX_HALO + 1).min(left_wins)
            } else {
                left_wins
            };
            flush_slice(&self.left_flux, ch, first_idx, (1, end), geom, false, out);
            if !self.right_emitted_any {
                return;
            }
        }
        let right: Vec<ChannelFlux> = self.right_flux.iter().copied().collect();
        let start = if self.start == 0 && self.right_start_idx == 0 {
            self.left_clamped_until.to_usize().unwrap_or(0)
        } else {
            Self::FLUX_HALO
        };
        let (r_idx, len, skip0) = (self.right_start_idx, right.len() / ch, self.start == 0);
        flush_slice(&right, ch, r_idx, (start, len), geom, skip0, out);
    }

    pub(super) fn new(start: u64, end: u64, ch: usize, max_edge: usize, pcm: &[f32]) -> Self {
        let edge = (pcm.len() / ch).min(max_edge) * ch;
        let head_pcm = if start > 0 {
            pcm[..edge].to_vec()
        } else {
            Vec::new()
        };
        let tail_pcm = pcm[pcm.len() - edge..].to_vec();
        Self {
            start,
            end,
            head_pcm,
            tail_pcm,
            ..Self::default()
        }
    }

    pub(super) fn push_flux(&mut self, idx: u64, flux: &[ChannelFlux], ch: usize, geom: Geometry) {
        if self.start > 0 {
            if self.left_flux.len() / ch < Self::MIN_FLUX_WIN {
                self.left_flux.extend_from_slice(flux);
            }
            if self.left_flux.len() == ch {
                return;
            }
        }
        if self.right_flux.is_empty() {
            self.right_start_idx = idx;
        }
        self.right_flux.extend(flux.iter().copied());
        self.drain_ready_right(ch, geom);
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
            left_flux: unflatten_flux(&r.left_flux),
            left_clamped_until: shape.left_clamped,
            right_emitted_any: shape.right_emitted,
            right_start_idx: shape.right_start,
            right_flux: unflatten_flux(&r.right_flux).into(),
            events: r
                .events
                .into_iter()
                .map(|(f, k, s, a)| PercussionEvent::from_raw(f, [k, s, a]))
                .collect(),
        }
    }

    pub(super) fn write_resume(&self) -> PercussionRunResume {
        PercussionRunResume {
            start: self.start,
            end: self.end,
            head_pcm: self.head_pcm.clone().into(),
            tail_pcm: self.tail_pcm.clone().into(),
            window: self.window.as_ref().map(|w| PercussionWindowResume {
                first_amps: w.first_amps.clone(),
                last_amps: w.last_amps.clone(),
            }),
            left_flux: self.left_flux.iter().flatten().copied().collect(),
            right_flux: self.right_flux.iter().flatten().copied().collect(),
            events: self
                .events
                .iter()
                .map(|e| {
                    let [k, s, a] = e.raw_voices();
                    (e.frame(), k, s, a)
                })
                .collect(),
        }
    }
}

fn unflatten_flux(flat: &[f32]) -> Vec<ChannelFlux> {
    flat.as_chunks::<{ crate::consts::PERCUSSION_FLUX_SLOTS }>()
        .0
        .to_vec()
}

fn flush_slice(
    frames: &[ChannelFlux],
    ch: usize,
    base_idx: u64,
    (start_center, end_center): (usize, usize),
    geom: Geometry,
    skip_zero: bool,
    out: &mut Vec<PercussionEvent>,
) {
    let wins = frames.len() / ch;
    for center in start_center..end_center {
        let lo = center.saturating_sub(crate::consts::PERCUSSION_FLUX_HALO);
        let hi = (center + crate::consts::PERCUSSION_FLUX_HALO + 1).min(wins);
        let idx = base_idx.saturating_add(center as u64);
        let span = (lo, center, hi);
        if let Some(ev) = detect_at_slice(frames, ch, span, idx, geom, skip_zero && idx == 0) {
            push_event(out, ev);
        }
    }
}

fn kick_channel_ok(cur: &[f64; consts::BANDS], flux: &[f64; consts::BANDS]) -> bool {
    const BAND_HAT: usize = 4;
    const KICK_MAX_HAT_RATIO: f64 = 2.2;
    const KICK_MIN_LOW_TO_ATT_RATIO: f64 = 0.20;

    let (low_body, low_body_flux) = (cur[0].max(cur[1]), flux[0].max(flux[1]));
    let (att, att_flux) = (cur[consts::BAND_ATTACK_MID], flux[consts::BAND_ATTACK_MID]);
    cur[BAND_HAT] <= KICK_MAX_HAT_RATIO * low_body.max(consts::EPS)
        && low_body >= KICK_MIN_LOW_TO_ATT_RATIO * att
        && att >= consts::KICK_MIN_ATT_TO_LOW_RATIO * low_body
        && low_body_flux >= KICK_MIN_LOW_TO_ATT_RATIO * att_flux
        && att_flux >= consts::KICK_MIN_ATT_TO_LOW_RATIO * low_body_flux
}

pub(super) fn reduce_amps(prev: &[f32], curr: &[f32], ch: usize, out: &mut [ChannelFlux]) {
    const BAND_LOW_MID: usize = 2;
    const BAND_HAT: usize = 4;
    const HOP_FLUX_GAIN: f64 = 4.0;
    const SNARE_MAX_HAT_RATIO: f64 = 1.6;
    const ACCENT_MAX_FLATNESS: f64 = 0.32;

    let f = |v: f64| v.to_f32().filter(|x| x.is_finite()).unwrap_or(0.0);
    for (c, row) in out.iter_mut().enumerate().take(ch) {
        let base = c * crate::consts::PERCUSSION_AMP_SLOTS;
        let cur: [f64; consts::BANDS] = std::array::from_fn(|b| f64::from(curr[base + b]));
        let flux: [f64; consts::BANDS] =
            std::array::from_fn(|b| (cur[b] - f64::from(prev[base + b])).max(0.0) * HOP_FLUX_GAIN);
        let flat = f64::from(curr[base + consts::FLATNESS_AMP_SLOT]);
        let mut ch_out = [0.0_f32; crate::consts::PERCUSSION_FLUX_SLOTS];
        ch_out[consts::KICK_LOW_FLUX] = f(flux[0]);
        ch_out[consts::KICK_BODY_FLUX] = f(flux[1]);
        if kick_channel_ok(&cur, &flux) {
            ch_out[consts::KICK_ATT_FLUX] = f(flux[consts::BAND_ATTACK_MID]);
        }
        let body_att = (cur[1] + cur[BAND_LOW_MID] + cur[consts::BAND_ATTACK_MID]).max(consts::EPS);
        if cur[BAND_HAT] <= SNARE_MAX_HAT_RATIO * body_att {
            ch_out[consts::SNARE_FLUX] =
                f(((flux[1] + flux[BAND_LOW_MID]) * flux[consts::BAND_ATTACK_MID]).sqrt());
            ch_out[consts::SNARE_FLAT] = f(flat);
        }
        ch_out[consts::MID_ATT_RMS] = f(cur[BAND_LOW_MID] + cur[consts::BAND_ATTACK_MID]);
        if flat <= ACCENT_MAX_FLATNESS {
            let ch_harm = (0..consts::HARM_BANDS).fold(0.0_f64, |acc, h| {
                let slot = base + consts::BANDS + h;
                acc + (f64::from(curr[slot]) - f64::from(prev[slot])).max(0.0)
            }) * HOP_FLUX_GAIN;
            ch_out[consts::ACCENT_RAW] = f(ch_harm);
        }
        *row = ch_out;
    }
}

pub(super) fn band_rms(re: &[f32], im: &[f32], range: BinRange, inv_n: f64) -> f64 {
    const HANN_POWER_NORM: f64 = 16.0 / 3.0;
    let sum = (range.lo..=range.hi).fold(0.0_f64, |acc, b| {
        let (r, i) = (f64::from(re[b]), f64::from(im[b]));
        acc + r.mul_add(r, i * i)
    });
    (HANN_POWER_NORM * sum).sqrt() * inv_n
}

pub(super) fn spectral_flatness(re: &[f32], im: &[f32], range: BinRange, inv_n: f64) -> f64 {
    let inv = 1.0 / (range.hi - range.lo + 1).max(1).to_f64().unwrap_or(1.0);
    let scale = inv_n * inv_n;
    let (log_sum, lin_sum) = (range.lo..=range.hi).fold((0.0_f64, 0.0_f64), |(l, s), b| {
        let (r, i) = (f64::from(re[b]), f64::from(im[b]));
        let p = r.mul_add(r, i * i) * scale;
        (l + (p + consts::EPS).ln(), s + p)
    });
    if lin_sum <= consts::EPS {
        0.0
    } else {
        ((log_sum * inv).exp() / (lin_sum * inv + consts::EPS)).clamp(0.0, 1.0)
    }
}

fn kick_score(
    frames: &[ChannelFlux],
    ch: usize,
    c: usize,
    (lo, center, hi): (usize, usize, usize),
) -> f64 {
    const KICK_LOW_BACK: usize = 1;
    const KICK_LOW_AHEAD: usize = 2;
    const KICK_BODY_RADIUS: usize = 1;

    let f_att = f64::from(frames[center * ch + c][consts::KICK_ATT_FLUX]);
    if f_att <= 0.0 {
        return 0.0;
    }
    let slice_max = |a: usize, b: usize, slot: usize| {
        (a..b).fold(0.0_f64, |acc, q| {
            acc.max(f64::from(frames[q * ch + c][slot]))
        })
    };
    let f_low = slice_max(
        center.saturating_sub(KICK_LOW_BACK).max(lo),
        (center + KICK_LOW_AHEAD + 1).min(hi),
        consts::KICK_LOW_FLUX,
    );
    let f_body = slice_max(
        center.saturating_sub(KICK_BODY_RADIUS).max(lo),
        (center + KICK_BODY_RADIUS + 1).min(hi),
        consts::KICK_BODY_FLUX,
    );
    if f_att < consts::KICK_MIN_ATT_TO_LOW_RATIO * f_low.max(f_body) {
        return 0.0;
    }
    (f_low * f_body * f_att).cbrt()
}

fn snare_score(frames: &[ChannelFlux], ch: usize, c: usize, center: usize, hi: usize) -> f64 {
    const SNARE_TAIL_START: usize = 8;
    const SNARE_TAIL_END: usize = 16;
    const SNARE_MIN_FLATNESS: f64 = 0.18;
    const SNARE_FULL_FLATNESS: f64 = 0.35;
    const SNARE_DECAY_RATIO: f64 = 1.45;
    const SNARE_FLAT_RMS_FRAC: f64 = 0.5;

    let at = |q: usize, slot: usize| f64::from(frames[q * ch + c][slot]);
    let raw = at(center, consts::SNARE_FLUX);
    if raw <= 0.0 {
        return 0.0;
    }
    let peak_hi = (center + consts::PEAK_HALF_WIDTH + 1).min(hi);
    let peak_rms = (center..peak_hi).fold(0.0_f64, |acc, q| acc.max(at(q, consts::MID_ATT_RMS)));
    let flat = (center..peak_hi)
        .filter(|&q| at(q, consts::MID_ATT_RMS) >= SNARE_FLAT_RMS_FRAC * peak_rms)
        .fold(0.0_f64, |acc, q| acc.max(at(q, consts::SNARE_FLAT)));
    if flat < SNARE_MIN_FLATNESS {
        return 0.0;
    }
    let (tail_lo, tail_hi) = (
        (center + SNARE_TAIL_START).min(hi),
        (center + SNARE_TAIL_END).min(hi),
    );
    if tail_hi > tail_lo {
        let tail_mean = (tail_lo..tail_hi)
            .map(|q| at(q, consts::MID_ATT_RMS))
            .sum::<f64>()
            / (tail_hi - tail_lo).to_f64().unwrap_or(1.0);
        if peak_rms < SNARE_DECAY_RATIO * tail_mean {
            return 0.0;
        }
    }
    raw * ((flat - SNARE_MIN_FLATNESS) / (SNARE_FULL_FLATNESS - SNARE_MIN_FLATNESS)).clamp(0.0, 1.0)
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
    frames: &[ChannelFlux],
    ch: usize,
    (lo, center, hi): (usize, usize, usize),
    idx: u64,
    geom: Geometry,
    skip: bool,
) -> Option<PercussionEvent> {
    const MIN_SLICE_LEN: usize = 3;
    const VOICE_FLOOR: f64 = 1e-4;
    const RATIOS: [f64; consts::NUM_VOICES] = [2.6, 2.8, 2.8];

    let len = hi.saturating_sub(lo);
    if skip || !(MIN_SLICE_LEN..=crate::consts::PERCUSSION_MAX_FLUX_LEN).contains(&len) {
        return None;
    }
    let rel = center - lo;
    let mut scores = [[0.0_f64; crate::consts::PERCUSSION_MAX_FLUX_LEN]; consts::NUM_VOICES];
    for (i, p) in (lo..hi).enumerate() {
        for c in 0..ch {
            scores[0][i] = scores[0][i].max(kick_score(frames, ch, c, (lo, p, hi)));
            scores[1][i] = scores[1][i].max(snare_score(frames, ch, c, p, hi));
            scores[consts::NUM_VOICES - 1][i] = scores[consts::NUM_VOICES - 1][i]
                .max(f64::from(frames[p * ch + c][consts::ACCENT_RAW]));
        }
    }
    let mut scratch = [0.0_f64; crate::consts::PERCUSSION_MAX_FLUX_LEN];
    let mut enc = [0_u16; consts::NUM_VOICES];
    let mut active = None;
    for v in 0..consts::NUM_VOICES {
        let slice = &scores[v][..len];
        scratch[..len].copy_from_slice(slice);
        if is_local_max(slice, rel)
            && slice[rel] > VOICE_FLOOR.max(RATIOS[v] * median_f64(&mut scratch[..len]))
        {
            enc[v] = PercussionEvent::encode_amp(slice[rel]);
            if enc[v] > 0 {
                active.get_or_insert(slice);
            }
        }
    }
    let ev = PercussionEvent::from_raw(sub_hop_frame(active?, rel, idx, geom), enc);
    (!ev.is_empty()).then_some(ev)
}

fn merge_event(dst: &mut PercussionEvent, frame: u64, cur: [u16; consts::NUM_VOICES]) {
    let old = dst.raw_voices();
    *dst = PercussionEvent::from_raw(frame, std::array::from_fn(|v| old[v].max(cur[v])));
}

pub(super) fn push_event(events: &mut Vec<PercussionEvent>, ev: PercussionEvent) {
    if let Some(last) = events.last_mut()
        && last.frame() == ev.frame()
    {
        return merge_event(last, ev.frame(), ev.raw_voices());
    }
    if events.len() < crate::consts::PERCUSSION_MAX_EVENTS {
        events.push(ev);
    }
}

fn apply_voice_refractory(
    prev: &mut PercussionEvent,
    v: usize,
    cur: &mut u16,
    frame: u64,
    min_sep: u64,
) {
    let mut old = prev.raw_voices();
    if prev.frame() == frame {
        old[v] = old[v].max(*cur);
        *cur = 0;
    } else if frame.saturating_sub(prev.frame()) < min_sep {
        *if *cur > old[v] { &mut old[v] } else { cur } = 0;
    }
    *prev = PercussionEvent::from_raw(prev.frame(), old);
}

pub(super) fn merge_refractory(raw: Vec<PercussionEvent>, min_sep: u64) -> Vec<PercussionEvent> {
    let mut out: Vec<PercussionEvent> = Vec::with_capacity(raw.len());
    let mut last_idx = [None::<usize>; consts::NUM_VOICES];
    for ev in raw {
        let (frame, mut cur) = (ev.frame(), ev.raw_voices());
        for v in 0..consts::NUM_VOICES {
            if cur[v] > 0
                && let Some(i) = last_idx[v]
            {
                apply_voice_refractory(&mut out[i], v, &mut cur[v], frame, min_sep);
            }
        }
        if !cur.iter().any(|&a| a > 0) {
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.frame() == frame
        {
            merge_event(last, frame, cur);
        } else {
            out.push(PercussionEvent::from_raw(frame, cur));
        }
        let idx = out.len() - 1;
        for (v, &amp) in cur.iter().enumerate() {
            if amp > 0 {
                last_idx[v] = Some(idx);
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
        let e = |f, k, s, a| PercussionEvent::from_raw(f, [k, s, a]);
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
