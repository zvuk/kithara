use std::ops::Range;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum Percussion {
    Kick,
    Backbeat,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Attack {
    pub source: u64,
    pub consumed: Option<i64>,
    pub host: i64,
}

#[derive(Clone, Copy)]
pub struct Deck<'a> {
    pub profile: Percussion,
    pub pcm: &'a [[f32; 2]],
    pub attacks: &'a [Attack],
}

#[derive(Debug, Serialize)]
pub struct Side {
    pub profile: Percussion,
    pub candidates: Vec<i64>,
    pub inverted: Vec<i64>,
    pub annotations: Vec<Attack>,
    pub offsets: Vec<i64>,
    pub p95: Option<u64>,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
pub enum Verdict {
    Indeterminate(&'static str),
    Failed,
    Passed,
}

#[derive(Debug, Serialize)]
pub struct Window {
    pub frames: Range<i64>,
    pub sides: [Side; 2],
    pub mutual: Vec<i64>,
    pub mutual_p95: Option<u64>,
    pub min_kick_correlation: Option<f64>,
    pub min_kick_host_correlation: Option<f64>,
    pub verdict: Verdict,
}

#[derive(Debug, Serialize)]
pub struct PhaseReport {
    pub rate: u32,
    pub windows: Vec<Window>,
    pub worst: Option<usize>,
    pub complete: bool,
}

fn p95(offsets: &[i64]) -> Option<u64> {
    let mut sorted: Vec<_> = offsets.iter().map(|x| x.unsigned_abs()).collect();
    sorted.sort_unstable();
    sorted
        .get((sorted.len() * 95).div_ceil(100).checked_sub(1)?)
        .copied()
}

fn mono([left, right]: [f32; 2]) -> f32 {
    (left + right) * 0.5
}

impl Percussion {
    fn filter(self, rate: u32, signal: &mut [f64]) {
        let (low, high, order) = match self {
            Self::Kick => (35.0, 160.0, 4),
            Self::Backbeat => (800.0, 4500.0, 14),
        };
        for _ in 0..2 {
            butterworth(signal, low / f64::from(rate), 4, true);
            butterworth(signal, high / f64::from(rate), order, false);
            signal.reverse();
        }
    }
}

fn butterworth(signal: &mut [f64], cutoff: f64, order: usize, high_pass: bool) {
    use std::f64::consts::PI;

    let k = (PI * cutoff).tan();
    let square = k * k;
    for i in 0..order / 2 {
        let damping = 2.0 * k * (PI * (i as f64 + 0.5) / order as f64).sin();
        let scale = (1.0 + damping + square).recip();
        let gain = if high_pass { scale } else { square * scale };
        let middle = if high_pass { -2.0 } else { 2.0 };
        let a = 2.0 * (square - 1.0) * scale;
        let b = (1.0 - damping + square) * scale;
        let (mut first, mut second) = (0.0, 0.0);
        for x in signal.iter_mut() {
            let input = gain * *x;
            let output = input + first;
            first = middle * input - a * output + second;
            second = input - b * output;
            *x = output;
        }
    }
}

fn bandpass(rate: u32, center: f32) -> impl FnMut(f32) -> f32 {
    let (sin, cos) = (std::f32::consts::TAU * center / rate as f32).sin_cos();
    let alpha = sin * 0.5;
    let scale = (1.0 + alpha).recip();
    let mut first = 0.0;
    let mut second = 0.0;
    move |sample| {
        let input = sample * alpha * scale;
        let output = input + first;
        first = second + 2.0 * cos * scale * output;
        second = -input - (1.0 - alpha) * scale * output;
        output
    }
}

impl Percussion {
    fn bands(self) -> &'static [f32] {
        match self {
            Self::Kick => &[85.0],
            Self::Backbeat => &[850.0, 2700.0],
        }
    }
}

struct Detected {
    edges: Vec<(usize, bool)>,
    kick_band: Option<Vec<f64>>,
}

struct Evidence {
    edges: Vec<(Option<i64>, i64)>,
    inverted: Vec<i64>,
    kick_band: Option<Vec<f64>>,
}

fn power(signal: &[f64]) -> f64 {
    signal.iter().map(|x| x * x).sum::<f64>() / signal.len() as f64
}

fn flux_regions(band: &[f64], step: usize, guard: usize) -> Vec<Range<usize>> {
    let levels: Vec<_> = band.chunks(step).map(|w| (1e-20 + power(w)).ln()).collect();
    let envelope: Vec<_> = (0..levels.len())
        .map(|i| {
            levels[i.saturating_sub(guard - 1)..=i]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max)
        })
        .collect();
    let mut regions: Vec<Range<usize>> = Vec::new();
    for (i, &level) in levels.iter().enumerate() {
        let end = i.saturating_sub(guard);
        let past = &envelope[end.saturating_sub(9)..end];
        let mut history = [1e-20_f64.ln(); 9];
        history[..past.len()].copy_from_slice(past);
        history.sort_unstable_by(f64::total_cmp);
        let flux = (level - history[4]).max(0.0);
        if flux < 2.0_f64.ln() || i > 0 && level <= envelope[i - 1] {
            continue;
        }
        let start = i.saturating_sub(guard) * step;
        let stop = ((i + guard + 7) * step).min(band.len());
        if let Some(last) = regions.last_mut()
            && last.end >= start
        {
            last.end = stop;
        } else {
            regions.push(start..stop);
        }
    }
    regions
}

const ORDER: usize = 12;

struct Predictor {
    coefficients: [f64; ORDER],
}

impl Predictor {
    fn error(&self, block: &[f64]) -> f64 {
        let predicted: f64 = self
            .coefficients
            .iter()
            .zip(&block[1..])
            .map(|(a, x)| a * x)
            .sum();
        (block[0] - predicted).abs()
    }

    fn fit(signal: &[f64], center: bool) -> Self {
        let count = signal.len() - ORDER;
        let mut means = [0.0; ORDER + 1];
        if center {
            for (m, window) in means.iter_mut().zip(signal.windows(count)) {
                *m = window.iter().sum::<f64>() / count as f64;
            }
        }
        let mut normal = [[0.0; ORDER + 1]; ORDER];
        let dc = means[0];
        let energy = signal.iter().map(|x| (x - dc).powi(2)).sum::<f64>();
        let means = means.map(|x| x - dc);
        let sample = |i: usize| signal[i] - dc;
        for lag in 0..=ORDER {
            let mut product: f64 = (0..count).map(|i| sample(i) * sample(i + lag)).sum();
            for i in 0..=ORDER - lag {
                let j = i + lag;
                let covariance = product - count as f64 * means[i] * means[j];
                if j > 0 {
                    normal[j - 1][i] = covariance;
                }
                if i > 0 {
                    normal[i - 1][j] = covariance;
                }
                if j < ORDER {
                    product += sample(i + count) * sample(j + count) - sample(i) * sample(j);
                }
            }
        }
        let ridge = 1e-12 * energy + 1e-25;
        for (i, row) in normal.iter_mut().enumerate() {
            row[i + 1] += ridge;
        }
        for i in 0..ORDER {
            let divisor = normal[i][i + 1];
            for v in &mut normal[i] {
                *v /= divisor;
            }
            let pivot = normal[i];
            for (j, row) in normal.iter_mut().enumerate() {
                if j != i {
                    let factor = row[i + 1];
                    for (v, p) in row.iter_mut().zip(pivot) {
                        *v -= factor * p;
                    }
                }
            }
        }
        Self {
            coefficients: normal.map(|row| row[0]),
        }
    }

    fn inverse_spectrum(&self, rate: u32, hz: u32) -> f64 {
        let phase = std::f64::consts::TAU * f64::from(hz) / f64::from(rate);
        let (sin, cos) = phase.sin_cos();
        let (mut re, mut im) = (0.0, 0.0);
        for &a in self.coefficients.iter().rev() {
            (re, im) = ((re + a) * cos - im * sin, (re + a) * sin + im * cos);
        }
        (1.0 - re).powi(2) + im * im
    }

    fn peak(&self, rate: u32, low: u32, high: u32, bin: u32) -> bool {
        let value = |hz| self.inverse_spectrum(rate, hz);
        let mut previous = value(low - bin);
        let mut center = value(low);
        for hz in (low..=high).step_by(bin as usize) {
            let next = value(hz + bin);
            if center < previous
                && center < next
                && 2.0 * center < value(hz.saturating_sub(8 * bin)).min(value(hz + 8 * bin))
            {
                return true;
            }
            previous = center;
            center = next;
        }
        false
    }

    fn prediction_limit(&self, training: &[f64], profile: Percussion) -> f64 {
        let errors = training
            .windows(ORDER + 1)
            .map(|w| self.error(w).powi(2))
            .sum::<f64>();
        let residual = errors / (training.len() - ORDER) as f64;
        let floor = match profile {
            Percussion::Kick => 1e-8,
            Percussion::Backbeat => 1e-5,
        };
        (64.0 * residual + floor * power(training) + 1e-20).sqrt()
    }
}

fn support(signal: &[f64], step: usize, profile: Percussion) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut end = signal.len();
    let mut cursor = end;
    while cursor > 0 {
        if signal[cursor - 1] == 0.0 && cursor == end {
            cursor -= 1;
            end = cursor;
            continue;
        }
        let width = if cursor == end && end != signal.len() {
            step
        } else {
            step / 2
        }
        .min(cursor);
        if width <= ORDER {
            break;
        }
        let from = cursor - width;
        let training = &signal[from..end.min(from + 2 * step)];
        let model = Predictor::fit(training, false);
        let limit = model.prediction_limit(training, profile);
        let boundary = (from.saturating_sub(step / 2)..from)
            .rev()
            .find(|&i| model.error(&signal[i..i + ORDER + 1]) > limit);
        if let Some(i) = boundary {
            spans.push(i + 1..end);
            end = i + 1;
            cursor = end;
        } else {
            cursor = from;
        }
    }
    if end > 0 {
        spans.push(0..end);
    }
    spans.reverse();
    spans
}

impl Percussion {
    fn bridge_left(self, signal: &[f64], span: Range<usize>, floor: usize, step: usize) -> usize {
        let (at, end) = (span.start, span.end);
        let start = at + usize::from(at < end && signal[at] == 0.0 && end - at > ORDER + 1);
        let tail = step / 4;
        let max_ext = (3 * step).min(start.saturating_sub(floor));
        if tail == 0 || end.saturating_sub(start) <= ORDER || max_ext == 0 {
            return at;
        }
        let training = &signal[start..end.min(start + 2 * step)];
        let model = Predictor::fit(training, false);
        let coeffs = &model.coefficients;
        let limit = 4.0 * model.prediction_limit(training, self);
        let mut state = [0.0; ORDER];
        state.copy_from_slice(&signal[start..start + ORDER]);
        let short = end - at < 3 * step;
        let mut dropout = matches!(self, Self::Kick);
        let (mut bad, mut gap, mut dipped, mut matched, mut best) = (0, false, false, 0_usize, at);
        let (mut err_sq, mut pred_sq, mut act_sq) = (0.0_f64, 0.0_f64, 0.0_f64);
        for k in 1..=max_ext {
            let cur = start - k;
            let pred: f64 = coeffs.iter().zip(&state).map(|(a, x)| a * x).sum();
            if !pred.is_finite() {
                break;
            }
            let actual = signal[cur];
            let err = (actual - pred).abs();
            let next = if err <= limit && (actual != 0.0 || dipped && !gap) {
                if gap {
                    dipped = true;
                    gap = false;
                }
                matched += 1;
                err_sq += err * err;
                pred_sq += pred * pred;
                act_sq += actual * actual;
                best = cur;
                actual
            } else if (!dipped || short) && bad < tail {
                dropout &= matched == 0 && 2.0 * actual.abs() < pred.abs();
                bad += 1;
                gap = true;
                pred
            } else {
                break;
            };
            state.copy_within(..ORDER - 1, 1);
            state[0] = next;
        }
        let ref_sq = pred_sq.max(act_sq);
        let before = &signal[best.saturating_sub(tail)..best];
        let isolated = dropout && dipped && before.iter().all(|&x| x.abs() <= limit);
        let ok = matched > 0
            && act_sq > 0.0
            && (short && (dipped || matched >= tail) || isolated && matched > 1)
            && err_sq < 0.25 * ref_sq
            && (err_sq / matched as f64).sqrt() <= limit;
        if ok { best.min(at) } else { at }
    }

    fn bridge_right(self, signal: &[f64], span: Range<usize>, ceil: usize, step: usize) -> usize {
        let (at, end) = (span.start, span.end);
        let max_ext = (3 * step).min(ceil.saturating_sub(end));
        if max_ext == 0 || end.saturating_sub(at) <= ORDER {
            return end;
        }
        let rev: Vec<_> = signal[at..end + max_ext].iter().copied().rev().collect();
        end + (max_ext - self.bridge_left(&rev, max_ext..rev.len(), 0, step))
    }

    fn corroborates(self, signal: &[f64], rate: u32) -> bool {
        let step = rate as usize / 1000;
        if signal.len() < step {
            return false;
        }
        let interior = signal.len() - step / 4;
        let has_peaks = |slice: &[f64]| {
            let spectrum = Predictor::fit(slice, true);
            match self {
                Self::Kick => spectrum.peak(rate, 35, 160, 5),
                Self::Backbeat => {
                    spectrum.peak(rate, 800, 1800, 50) && spectrum.peak(rate, 2000, 4500, 50)
                }
            }
        };
        has_peaks(&signal[..interior.min(12 * step)])
            || signal.len() >= 2 * step
                && (has_peaks(&signal[..(signal.len() - step).min(12 * step)])
                    || has_peaks(&signal[step..interior.min(13 * step)]))
    }

    fn detect(self, pcm: &[[f32; 2]], rate: u32) -> Detected {
        let step = rate as usize / 1000;
        let guard = match self {
            Self::Kick => 20,
            Self::Backbeat => 7,
        };
        let signal: Vec<_> = pcm.iter().map(|&frame| f64::from(mono(frame))).collect();
        let pad = 3 * guard * step;
        let mut band = vec![0.0; signal.len() + 2 * pad];
        band[pad..pad + signal.len()].copy_from_slice(&signal);
        self.filter(rate, &mut band);
        let mut hits: Vec<(Range<usize>, bool)> = Vec::new();
        for region in flux_regions(&band[pad..pad + signal.len()], step, guard) {
            let context = region.start.saturating_sub(step);
            let spans = support(&signal[context..region.end], step, self);
            for (i, span) in spans.iter().enumerate() {
                let mut at = context + span.start;
                if at < region.start {
                    continue;
                }
                let mut end = context + span.end;
                if at + 7 * step > signal.len() {
                    hits.push((at..end, false));
                    continue;
                }
                if !self.corroborates(&signal[at..end], rate) {
                    continue;
                }
                let raw_len = end - at;
                let mut trusted = raw_len >= 3 * step;
                if raw_len < 3 * step || matches!(self, Self::Kick) {
                    let floor = hits
                        .last()
                        .filter(|(hit, _)| hit.len() >= 3 * step)
                        .map_or(region.start, |(hit, _)| hit.end);
                    let bridged = self.bridge_left(&signal, at..end, floor, step);
                    trusted &= bridged == at;
                    at = bridged;
                    if end - at < 3 * step {
                        let ceil = spans[i + 1..]
                            .iter()
                            .find(|next| next.len() >= 3 * step)
                            .map_or(region.end, |next| context + next.start);
                        let bridged = self.bridge_right(&signal, at..end, ceil, step);
                        trusted &= bridged == end;
                        end = bridged;
                    }
                }
                if let Some((last, last_trusted)) = hits.last_mut()
                    && at < last.end
                    && (raw_len < 3 * step || last.len() >= 3 * step)
                {
                    last.start = last.start.min(at);
                    last.end = last.end.max(end);
                    *last_trusted &= trusted;
                } else {
                    hits.push((at..end, trusted));
                }
            }
        }
        let edges = hits
            .into_iter()
            .filter(|(hit, _)| {
                matches!(self, Self::Kick)
                    || hit.len() >= 3 * step
                    || hit.start + 7 * step > signal.len()
            })
            .map(|(hit, trusted)| (hit.start, trusted))
            .collect();
        let kick_band = matches!(self, Self::Kick).then(|| {
            band.copy_within(pad..pad + signal.len(), 0);
            band.truncate(signal.len());
            band
        });
        Detected { edges, kick_band }
    }
}

fn inverted_blocks(deck: &Deck<'_>, rate: u32, start: i64) -> Vec<i64> {
    if deck.pcm.iter().all(|[left, right]| left == right) {
        return Vec::new();
    }
    let step = rate as usize / 1000;
    let mut inverted = Vec::new();
    for &center in deck.profile.bands() {
        let mut mid = bandpass(rate, center);
        let mut side = bandpass(rate, center);
        for (i, block) in deck.pcm.chunks(step).enumerate() {
            let mut sum = 0.0;
            let mut difference = 0.0;
            for &[left, right] in block {
                sum += mid((left + right) * 0.5).powi(2);
                difference += side((left - right) * 0.5).powi(2);
            }
            if difference > sum {
                inverted.push(start + (i * step) as i64);
            }
        }
    }
    inverted
}

fn analyze(deck: &Deck<'_>, rate: u32, start: i64) -> Evidence {
    let Detected {
        edges: positions,
        kick_band,
    } = deck.profile.detect(deck.pcm, rate);
    let edges = positions
        .into_iter()
        .map(|(at, trusted)| {
            let edge = start + at as i64;
            if !trusted || at == 0 || at + 7 * (rate as usize / 1000) > deck.pcm.len() {
                return (None, edge);
            }
            let mut owners = deck.attacks.iter().filter(|a| {
                a.consumed
                    .is_some_and(|x| x.abs_diff(edge) <= u64::from(rate) / 12)
            });
            let owner = owners
                .next()
                .filter(|_| owners.next().is_none())
                .map(|a| a.host);
            (owner, edge)
        })
        .collect();
    Evidence {
        edges,
        kick_band,
        inverted: inverted_blocks(deck, rate, start),
    }
}

fn kick_correlation(decks: [&Evidence; 2], onsets: [i64; 2], rate: u32) -> Option<f64> {
    let a = decks[0]
        .kick_band
        .as_ref()?
        .get(usize::try_from(onsets[0]).ok()?..)?;
    let b = decks[1]
        .kick_band
        .as_ref()?
        .get(usize::try_from(onsets[1]).ok()?..)?;
    let len = (rate as usize / 50).min(a.len()).min(b.len());
    if len == 0 {
        return None;
    }
    let (a, b) = (&a[..len], &b[..len]);
    let norm = (power(a) * power(b)).sqrt() * len as f64;
    let dot = a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>();
    (norm > 0.0).then(|| (dot / norm).clamp(-1.0, 1.0))
}

fn measure_side(deck: &Deck<'_>, frames: &Range<i64>, evidence: &Evidence, rate: u32) -> Side {
    let annotations: Vec<_> = deck
        .attacks
        .iter()
        .copied()
        .filter(|a| frames.contains(&a.host))
        .collect();
    let candidates = evidence
        .edges
        .iter()
        .filter_map(|&(owner, edge)| frames.contains(&owner.unwrap_or(edge)).then_some(edge))
        .collect();
    let offsets: Vec<_> = annotations
        .iter()
        .map_while(|attack| {
            let mut matches = evidence
                .edges
                .iter()
                .filter(|(owner, _)| *owner == Some(attack.host));
            let (_, edge) = matches.next()?;
            matches.next().is_none().then_some(edge - attack.host)
        })
        .collect();
    let inverted = evidence
        .inverted
        .iter()
        .copied()
        .filter(|at| {
            frames.contains(at)
                || annotations.iter().any(|a| {
                    a.consumed
                        .is_some_and(|x| x.abs_diff(*at) <= u64::from(rate) / 12)
                })
        })
        .collect();
    Side {
        profile: deck.profile,
        inverted,
        annotations,
        candidates,
        p95: p95(&offsets),
        offsets,
    }
}

impl Window {
    fn severity(&self) -> u64 {
        self.sides
            .iter()
            .filter_map(|s| s.p95)
            .map(|p| p * 2)
            .chain(self.mutual_p95)
            .max()
            .unwrap_or_default()
    }

    fn verdict(&self, rate: u32) -> Verdict {
        for side in &self.sides {
            if side.annotations.iter().any(|a| a.consumed.is_none()) {
                return Verdict::Indeterminate("missing consumed source position");
            }
            if !side.inverted.is_empty() {
                return Verdict::Indeterminate("inverted stereo in attack search");
            }
            if side.annotations.len() < 4 {
                return Verdict::Indeterminate("insufficient annotated attacks");
            }
            if side.candidates.len() != side.annotations.len()
                || side.offsets.len() != side.annotations.len()
                || !side.annotations.windows(2).all(|pair| {
                    pair[0].host < pair[1].host
                        && pair[0].source < pair[1].source
                        && pair[0].consumed < pair[1].consumed
                })
            {
                return Verdict::Indeterminate("ambiguous or missing attacks");
            }
        }
        if self.mutual.len() < 4 {
            return Verdict::Indeterminate("insufficient common Host beats");
        }
        if self
            .sides
            .iter()
            .any(|side| side.p95.is_some_and(|x| x * 2000 > u64::from(rate) * 15))
            || self
                .mutual_p95
                .is_some_and(|x| x * 1000 > u64::from(rate) * 15)
        {
            return Verdict::Failed;
        }
        if self.min_kick_correlation.is_some_and(|corr| corr < 0.0) {
            return Verdict::Indeterminate("opposite kick polarity across decks");
        }
        if self
            .min_kick_host_correlation
            .is_some_and(|corr| corr < 0.0)
        {
            return Verdict::Indeterminate("kick cancellation on the Host timeline");
        }
        Verdict::Passed
    }
}

fn coverage(frames: &Range<i64>, beats: &[i64]) -> Vec<(Range<i64>, bool)> {
    let project = |at: i64, from: &[i64], to: &[i64]| {
        to[0] + 1 + ((at - from[0]) * (to[1] - to[0]) - 1) / (from[1] - from[0])
    };
    let ranges: Vec<_> = beats
        .windows(17)
        .filter(|b| b[0] >= frames.start && b[16] <= frames.end)
        .map(|b| b[0]..b[16])
        .collect();
    let first = ranges.first().map_or(frames.end, |r| r.start);
    let last = ranges.last().map_or(frames.end, |r| r.end);
    let mut coverage: Vec<_> = ranges.into_iter().map(|r| (r, true)).collect();
    if first > frames.start {
        if let Some(b) = beats
            .windows(18)
            .find(|b| b[0] <= frames.start && b[1] == first && b[17] <= frames.end)
        {
            let end = project(frames.start, b, &b[16..]);
            coverage.insert(0, (frames.start..end, true));
        } else {
            coverage.insert(0, (frames.start..first, false));
        }
    }
    if last < frames.end {
        if let Some(b) = beats
            .windows(18)
            .find(|b| b[16] == last && b[17] >= frames.end)
        {
            let start = project(frames.end, &b[16..], b);
            coverage.push((start..frames.end, true));
        } else {
            coverage.push((last..frames.end, false));
        }
    }
    if coverage.is_empty() {
        coverage.push((frames.clone(), false));
    }
    coverage
}

#[must_use]
pub fn measure_phase(
    rate: u32,
    frames: Range<i64>,
    beats: &[i64],
    decks: &[Deck<'_>; 2],
) -> PhaseReport {
    assert!(matches!(rate, 44_100 | 48_000));
    let outgoing = analyze(&decks[0], rate, frames.start);
    report(rate, frames, beats, decks, &outgoing)
}

#[must_use]
pub fn measure_with_twin(
    rate: u32,
    frames: Range<i64>,
    beats: &[i64],
    decks: [Deck<'_>; 2],
) -> [PhaseReport; 2] {
    assert!(matches!(rate, 44_100 | 48_000));
    let outgoing = analyze(&decks[0], rate, frames.start);
    let incoming = decks[1].pcm;
    let delay = (rate as usize / 50).min(incoming.len());
    let mut shifted = vec![[0.0; 2]; incoming.len()];
    shifted[delay..].copy_from_slice(&incoming[..incoming.len() - delay]);
    [incoming, &shifted].map(|pcm| {
        let pair = [decks[0], Deck { pcm, ..decks[1] }];
        report(rate, frames.clone(), beats, &pair, &outgoing)
    })
}

fn report(
    rate: u32,
    frames: Range<i64>,
    beats: &[i64],
    decks: &[Deck<'_>; 2],
    outgoing: &Evidence,
) -> PhaseReport {
    let context = decks.iter().all(|d| {
        d.pcm.len() as i64 == frames.end - frames.start
            && d.pcm.iter().all(|[l, r]| l.is_finite() && r.is_finite())
    }) && beats.windows(2).all(|pair| pair[0] < pair[1]);
    let incoming = analyze(&decks[1], rate, frames.start);
    let edges = [outgoing, &incoming];
    let mut windows = Vec::new();
    let coverage = coverage(&frames, beats);
    for (range, complete_bars) in coverage {
        let sides = [0, 1].map(|i| measure_side(&decks[i], &range, edges[i], rate));
        let mut mutual = Vec::new();
        let mut min_kick_correlation: Option<f64> = None;
        let mut min_kick_host_correlation: Option<f64> = None;
        for (a, x) in sides[0].annotations.iter().zip(&sides[0].offsets) {
            if let Some((_, y)) = sides[1]
                .annotations
                .iter()
                .zip(&sides[1].offsets)
                .find(|(b, _)| b.host == a.host)
            {
                mutual.push(y - x);
                let host = a.host - frames.start;
                if let Some(corr) = kick_correlation(edges, [host + x, host + y], rate) {
                    min_kick_correlation =
                        Some(min_kick_correlation.map_or(corr, |prev| prev.min(corr)));
                    let overlap = host + x.max(y);
                    if let Some(host_corr) = kick_correlation(edges, [overlap, overlap], rate) {
                        min_kick_host_correlation = Some(
                            min_kick_host_correlation.map_or(host_corr, |prev| prev.min(host_corr)),
                        );
                    }
                }
            }
        }
        let mut window = Window {
            frames: range,
            sides,
            mutual_p95: p95(&mutual),
            min_kick_correlation,
            min_kick_host_correlation,
            mutual,
            verdict: Verdict::Indeterminate("missing PCM or four-bar context"),
        };
        if context
            && complete_bars
            && window
                .sides
                .iter()
                .all(|s| s.annotations.iter().all(|a| beats.contains(&a.host)))
        {
            window.verdict = window.verdict(rate);
        }
        windows.push(window);
    }
    let complete = windows.iter().all(|w| w.verdict == Verdict::Passed);
    let worst = windows
        .iter()
        .enumerate()
        .filter(|(_, w)| !matches!(w.verdict, Verdict::Indeterminate(_)))
        .max_by_key(|(_, w)| w.severity())
        .map(|(i, _)| i);
    PhaseReport {
        rate,
        windows,
        worst,
        complete,
    }
}

impl PhaseReport {
    #[must_use]
    pub fn discriminates_20ms(&self, shifted: &Self) -> bool {
        let delay = i64::from(self.rate) / 50;
        let tolerance = u64::from(self.rate) / 1000;
        self.complete
            && self.rate == shifted.rate
            && !self.windows.is_empty()
            && self.windows.len() == shifted.windows.len()
            && self
                .windows
                .iter()
                .zip(&shifted.windows)
                .all(|(original, twin)| {
                    let before = &original.sides[1].offsets;
                    let after = &twin.sides[1].offsets;
                    original.frames == twin.frames
                        && twin.verdict == Verdict::Failed
                        && original.sides[0].offsets == twin.sides[0].offsets
                        && !before.is_empty()
                        && before.len() == after.len()
                        && before
                            .iter()
                            .zip(after)
                            .all(|(a, b)| (b - a).abs_diff(delay) <= tolerance)
                })
    }
}

#[cfg(test)]
mod regression {
    use std::f32::consts::TAU;

    use kithara_test_utils::kithara;

    use super::{Attack, Deck, Percussion, PhaseReport, analyze, measure_with_twin};

    fn observed(profile: Percussion, pcm: &[[f32; 2]]) -> Vec<i64> {
        let deck = Deck {
            profile,
            pcm,
            attacks: &[],
        };
        analyze(&deck, 48_000, 0)
            .edges
            .into_iter()
            .map(|(_, at)| at)
            .collect()
    }

    #[kithara::test(native)]
    fn real_music_phase_zero_phase_impulse() {
        for rate in [44_100, 48_000] {
            for profile in [Percussion::Kick, Percussion::Backbeat] {
                let center = rate as usize / 4;
                let mut signal = vec![0.0; center * 2 + 1];
                signal[center] = 1.0;
                profile.filter(rate, &mut signal);
                for i in 1..=center {
                    assert!((signal[center - i] - signal[center + i]).abs() < 1e-10);
                }
            }
        }
    }

    #[kithara::test(native)]
    fn real_music_phase_stopband_bursts() {
        for rate in [44_100, 48_000] {
            for hz in [0.0, 6000.0, 16_000.0] {
                let mut pcm = vec![[0.0; 2]; rate as usize / 5];
                for (i, frame) in pcm[960..2880].iter_mut().enumerate() {
                    let phase = std::f64::consts::TAU * hz * i as f64 / f64::from(rate);
                    *frame = [0.8 * phase.cos() as f32; 2];
                }
                for profile in [Percussion::Kick, Percussion::Backbeat] {
                    let hits = profile.detect(&pcm, rate).edges;
                    assert!(hits.is_empty(), "{profile:?} {rate} {hz} Hz, {hits:?}");
                }
            }
        }
    }

    #[kithara::test(native)]
    fn real_music_phase_quiet_hits_over_stationary_carriers() {
        for rate in [44_100, 48_000] {
            for hz in [0.0, 6000.0, 16_000.0] {
                for profile in [Percussion::Kick, Percussion::Backbeat] {
                    for length in [144, 180, 1920] {
                        let mut pcm = vec![[0.0; 2]; rate as usize / 5];
                        let phase = std::f64::consts::TAU / f64::from(rate);
                        for (i, frame) in pcm[..960 + length].iter_mut().enumerate() {
                            *frame = [0.8 * (phase * hz * i as f64).cos() as f32; 2];
                        }
                        for (i, frame) in pcm[960..960 + length].iter_mut().enumerate() {
                            let angle = phase * i as f64;
                            let hit = match profile {
                                Percussion::Kick => (75.0 * angle).sin(),
                                Percussion::Backbeat => {
                                    (1000.0 * angle).cos() + (3000.0 * angle).cos()
                                }
                            };
                            let decay = (-90.0 * i as f64 / f64::from(rate)).exp();
                            *frame = [frame[0] + (0.05 * hit * decay) as f32; 2];
                        }
                        let hits = profile.detect(&pcm, rate).edges;
                        assert_eq!(
                            hits,
                            [(960, true)],
                            "{profile:?} {rate} {hz} Hz, {length} frames"
                        );
                    }
                }
            }
        }
    }

    #[kithara::test(native)]
    fn real_music_phase_filter_response() {
        for rate in [44_100, 48_000] {
            for (profile, pass) in [(Percussion::Kick, 75.0), (Percussion::Backbeat, 2000.0)] {
                for hz in [0.0, 6000.0, 16_000.0, pass] {
                    let wave =
                        |i: usize| (std::f64::consts::TAU * hz * i as f64 / f64::from(rate)).cos();
                    let n = rate as usize;
                    let mut signal: Vec<_> = (0..n).map(wave).collect();
                    profile.filter(rate, &mut signal);
                    let middle = n / 4..3 * n / 4;
                    let input = middle.clone().map(|i| wave(i).powi(2)).sum::<f64>();
                    let error = middle
                        .map(|i| {
                            let expected = if hz == pass { wave(i) } else { 0.0 };
                            (signal[i] - expected).powi(2)
                        })
                        .sum::<f64>();
                    let limit = if hz == pass { 1e-4 } else { 1e-6 };
                    assert!(
                        error < input * limit,
                        "{profile:?} {rate} {hz} Hz, error power {}",
                        error / input
                    );
                }
            }
        }
    }

    #[kithara::test(native)]
    fn real_music_phase_two_tone_kick() {
        let mut pcm = vec![[0.0; 2]; 4096];
        let carrier = [0.8, 0.0, -0.4, 0.0, -0.4, 0.0];
        for (i, frame) in pcm[348..384 + 1920].iter_mut().enumerate() {
            *frame = [carrier[i % carrier.len()]; 2];
        }
        check_delayed_kick(&mut pcm, 384);
    }

    #[kithara::test(native)]
    fn real_music_phase_periodic_carrier() {
        check_carrier(960, 0.8, 0.0);
    }

    #[kithara::test(native)]
    fn real_music_phase_variable_carrier() {
        check_carrier(960, 0.7, 0.0);
        for at in 950..974 {
            check_carrier(at, 0.8, 90.0);
        }
    }

    fn check_carrier(at: usize, first: f32, decay: f32) {
        let mut pcm = vec![[0.0; 2]; 4096];
        for (i, frame) in pcm[..at + 1920].iter_mut().enumerate() {
            let gain = if i < 5 { first } else { 0.8 };
            let wave = [gain, -gain, 0.0, 0.0, 0.0];
            *frame = [wave[i % wave.len()] * (-decay * i as f32 / 48_000.0).exp(); 2];
        }
        check_delayed_kick(&mut pcm, at);
    }

    fn kick_sample(i: f32, gain: f32) -> f32 {
        let time = i / 48_000.0;
        gain * (TAU * 75.0 * time).cos() * (-90.0 * time).exp()
    }

    fn check_delayed_kick(pcm: &mut [[f32; 2]], at: usize) {
        for (i, frame) in pcm[at..at + 1920].iter_mut().enumerate() {
            *frame = [frame[0] + kick_sample(i as f32, 0.05); 2];
        }
        assert_eq!(observed(Percussion::Kick, pcm), [at as i64]);
        pcm.rotate_right(960);
        assert_eq!(observed(Percussion::Kick, pcm), [at as i64 + 960]);
    }

    #[kithara::test(native)]
    fn real_music_phase_dc_carrier_delayed_kick() {
        let mut pcm = vec![[0.0; 2]; 4096];
        let carrier = [0.8, -0.79, 0.0, 0.0, 0.0];
        for (i, frame) in pcm[..2880].iter_mut().enumerate() {
            *frame = [carrier[i % carrier.len()]; 2];
        }
        check_delayed_kick(&mut pcm, 960);
    }

    #[kithara::test(native)]
    fn real_music_phase_masked_double_tempo_kick() {
        let carrier = [0.8, 0.0, -0.8, 0.0, 0.0, 0.0, 0.0, 0.0];
        check_masked(Percussion::Kick, 1920, |i| {
            (kick_sample(i as f32, 0.05), carrier[i % carrier.len()])
        });
    }

    #[kithara::test(native)]
    fn real_music_phase_masked_double_tempo_backbeat() {
        check_masked(Percussion::Backbeat, 180, |i| {
            let phase = TAU * i as f32 / 48.0;
            (
                0.25 * (phase.cos() + (3.0 * phase).cos()),
                0.1 * (16.0 * phase).cos(),
            )
        });
    }

    fn check_masked(profile: Percussion, length: usize, signal: impl Fn(usize) -> (f32, f32)) {
        let mut pcm = vec![[0.0; 2]; 96_000];
        for at in [24_000, 48_000, 72_000] {
            for (i, frame) in pcm[at..at + length].iter_mut().enumerate() {
                let (hit, carrier) = signal(i);
                *frame = [if at == 48_000 { hit + carrier } else { hit }; 2];
            }
        }
        assert_eq!(observed(profile, &pcm), [24_000, 48_000, 72_000]);
        pcm.rotate_right(960);
        assert_eq!(observed(profile, &pcm), [24_960, 48_960, 72_960]);
    }

    #[kithara::test(native)]
    fn real_music_phase_backbeat_dropout() {
        for (width, level) in [(1, 0.0), (1, 1e-5), (4, 0.005)] {
            check_masked(Percussion::Backbeat, 240, |i| {
                let phase = TAU * i as f32 / 48.0;
                let hit = 0.25 * (phase.cos() + (3.0 * phase).cos());
                let dip = (119..119 + width).contains(&i);
                (hit, if dip { level - hit } else { 0.0 })
            });
        }
    }

    #[kithara::test(native)]
    fn real_music_phase_separate_backbeats() {
        for (second, len) in [(1201, 240), (1098, 137)] {
            let want: &[i64] = if len == 240 { &[960, 1201] } else { &[1098] };
            let mut pcm = vec![[0.0; 2]; 4096];
            for (start, len) in [(960, len), (second, 240)] {
                for (i, frame) in pcm[start..start + len].iter_mut().enumerate() {
                    let phase = TAU * i as f32 / 48.0;
                    *frame = [0.25 * (phase.cos() + (3.0 * phase).cos()); 2];
                }
            }
            assert_eq!(observed(Percussion::Backbeat, &pcm), want);
        }
    }

    fn kick_attacks(beats: &[i64], first: usize) -> Vec<Attack> {
        let mut attacks = Vec::new();
        for &host in beats[first..16].iter().step_by(2) {
            attacks.push(Attack {
                host,
                source: host as u64,
                consumed: Some(host),
            });
        }
        attacks
    }

    fn kick_pair(first: usize, edit: impl FnOnce(&mut [[f32; 2]])) -> [PhaseReport; 2] {
        let beats: Vec<i64> = (0..=16).map(|i| i * 24_000).collect();
        let attacks = kick_attacks(&beats, first);
        let mut reference = vec![[0.0; 2]; 384_000];
        for attack in &attacks {
            kick(&mut reference[attack.host as usize..], 0);
        }
        let mut incoming = reference.clone();
        edit(&mut incoming);
        let decks = [&reference, &incoming].map(|pcm| Deck {
            pcm,
            profile: Percussion::Kick,
            attacks: &attacks,
        });
        measure_with_twin(48_000, 0..384_000, &beats, decks)
    }

    fn kick(pcm: &mut [[f32; 2]], skip: usize) {
        for (i, frame) in pcm[..1920 - skip].iter_mut().enumerate() {
            *frame = [kick_sample((i + skip) as f32, 0.3); 2];
        }
    }

    #[kithara::test(native)]
    fn real_music_phase_cropped_leading_kick() {
        let [original, twin] = kick_pair(0, |pcm| {
            pcm[..1920].fill([0.0; 2]);
            kick(pcm, 640);
        });
        assert!(original.windows[0].sides[1].offsets.is_empty());
        assert!(!original.complete && !original.discriminates_20ms(&twin));
    }

    #[kithara::test(native)]
    #[case::silent_240_at_119(0.0, 240, &[119])]
    #[case::silent_168_at_30(0.0, 168, &[30])]
    #[case::silent_168_at_137(0.0, 168, &[137])]
    #[case::silent_168_at_10(0.0, 168, &[10])]
    #[case::silent_153_at_10(0.0, 153, &[10])]
    #[case::silent_145_at_2(0.0, 145, &[2])]
    #[case::silent_144_at_1(0.0, 144, &[1])]
    #[case::silent_144_at_1_10(0.0, 144, &[1, 10])]
    #[case::silent_144_at_143(0.0, 144, &[143])]
    #[case::silent_144_at_142_143(0.0, 144, &[142, 143])]
    #[case::silent_144_at_1_4_10(0.0, 144, &[1, 4, 10])]
    #[case::faint_144_at_1_4_10(1e-6, 144, &[1, 4, 10])]
    #[case::silent_144_at_1_10_143(0.0, 144, &[1, 10, 143])]
    #[case::faint_168_at_10(1e-6, 168, &[10])]
    #[case::faint_153_at_10(1e-6, 153, &[10])]
    #[case::faint_145_at_2(1e-6, 145, &[2])]
    #[case::faint_144_at_1(1e-6, 144, &[1])]
    #[case::faint_144_at_1_10(1e-6, 144, &[1, 10])]
    #[case::audible_144_at_1(0.05, 144, &[1])]
    fn real_music_phase_kick_dropout(#[case] pre: f32, #[case] len: usize, #[case] dips: &[usize]) {
        let [original, twin] = kick_pair(1, |pcm| {
            for at in (48_000..pcm.len()).step_by(48_000) {
                pcm[at - 6] = [pre; 2];
                kick(&mut pcm[at..], 0);
                for &dip in dips {
                    pcm[at + dip] = [0.0; 2];
                }
                pcm[at + len..at + 1920].fill([0.0; 2]);
            }
        });
        for (report, delay) in [(&original, 0), (&twin, 960)] {
            let expected: Vec<i64> = (1..=15).map(|i| i * 24_000 + delay).collect();
            let candidates = &report.windows[0].sides[1].candidates;
            assert_eq!(candidates, &expected, "{pre}/{len}/{dips:?}");
            assert!(!report.complete);
        }
        assert!(!original.discriminates_20ms(&twin));
    }

    #[kithara::test(native)]
    fn real_music_phase_sine_kick_dropout() {
        let [original, twin] = kick_pair(1, |pcm| {
            for at in (48_000..pcm.len()).step_by(48_000) {
                for (i, frame) in pcm[at..at + 144].iter_mut().enumerate() {
                    let time = i as f32 / 48_000.0;
                    let phase = TAU * 75.0 * time;
                    *frame = [0.25 * phase.sin() * (-90.0 * time).exp(); 2];
                }
                pcm[at + 1] = [0.0; 2];
                pcm[at + 10] = [0.0; 2];
            }
        });
        for (report, delay) in [(&original, 0), (&twin, 960)] {
            let expected: Vec<i64> = (1..=15)
                .map(|i| i * 24_000 + delay + if i % 2 == 0 { 2 } else { 0 })
                .collect();
            let side = &report.windows[0].sides[1];
            assert_eq!(side.candidates, expected);
            assert_eq!(side.offsets, vec![delay; 8]);
            assert!(!report.complete);
        }
        assert!(!original.discriminates_20ms(&twin));
    }

    #[kithara::test(native)]
    fn real_music_phase_short_kick_is_untrusted() {
        for len in [96, 120, 137, 142, 143] {
            let mut pcm = vec![[0.0; 2]; 4096];
            for (i, frame) in pcm[960..960 + len].iter_mut().enumerate() {
                *frame = [kick_sample(i as f32, 0.3); 2];
            }
            let hits = Percussion::Kick.detect(&pcm, 48_000).edges;
            assert_eq!(hits, [(960, false)], "{len}");
        }
    }

    #[kithara::test(native)]
    fn real_music_phase_physical_cancellation() {
        for gain in [(-0.6_f32).exp(), 1.0, 0.25] {
            let [original, twin] = kick_pair(1, |pcm| {
                pcm.rotate_right(320);
                for frame in pcm {
                    *frame = [frame[0] * gain; 2];
                }
            });
            let w = &original.windows[0];
            assert_eq!(w.mutual_p95, Some(320));
            assert!(w.min_kick_host_correlation.is_some_and(|c| c < -0.9));
            assert!(!original.complete && !original.discriminates_20ms(&twin));
        }
    }

    #[kithara::test(native)]
    #[case::aligned_2_short(2, 0.3, true, 363, 142, false)]
    #[case::aligned_2_full(2, 0.3, true, 363, 1920, false)]
    #[case::aligned_10_short(10, 0.3, true, 371, 142, false)]
    #[case::quiet_1920(119, 0.05, false, 408, 1920, true)]
    #[case::quiet_120(119, 0.05, false, 408, 120, false)]
    #[case::quiet_137(119, 0.05, false, 408, 137, false)]
    #[case::quiet_142(119, 0.05, false, 362, 142, false)]
    #[case::equal_1920(119, 0.3, false, 408, 1920, true)]
    #[case::equal_120(119, 0.3, false, 408, 120, false)]
    #[case::equal_137(119, 0.3, false, 408, 137, false)]
    #[case::equal_142(119, 0.3, false, 362, 142, false)]
    #[case::loud_1920(119, 0.9817, false, 408, 1920, true)]
    #[case::loud_120(119, 0.9817, false, 408, 120, false)]
    #[case::loud_137(119, 0.9817, false, 408, 137, false)]
    #[case::loud_142(119, 0.9817, false, 362, 142, false)]
    #[case::crossing_1920(1, kick_sample(-2.0, 0.3), false, 408, 1920, true)]
    #[case::crossing_120(1, kick_sample(-2.0, 0.3), false, 408, 120, false)]
    #[case::crossing_137(1, kick_sample(-2.0, 0.3), false, 408, 137, false)]
    #[case::crossing_142(1, kick_sample(-2.0, 0.3), false, 362, 142, false)]
    fn real_music_phase_precursor_cannot_claim_kick(
        #[case] prefix: usize,
        #[case] gain: f32,
        #[case] aligned: bool,
        #[case] main: usize,
        #[case] main_len: usize,
        #[case] expect_main: bool,
    ) {
        let beats: Vec<i64> = (0..=16).map(|i| i * 24_000).collect();
        let attacks = kick_attacks(&beats, 1);
        let start = main - 1 - prefix;
        let shift = if aligned { (prefix + 1) as f32 } else { 0.0 };
        let mut pcm = vec![[0.0; 2]; 384_000];
        for attack in &attacks {
            let base = attack.host as usize;
            for (offset, len, amp, lag) in
                [(start, prefix, gain, shift), (main, main_len, 0.3, 0.0)]
            {
                for (i, f) in pcm[base + offset..base + offset + len]
                    .iter_mut()
                    .enumerate()
                {
                    *f = [kick_sample(i as f32 - lag, amp); 2];
                }
            }
        }
        let deck = Deck {
            profile: Percussion::Kick,
            pcm: &pcm,
            attacks: &attacks,
        };
        let [original, twin] = measure_with_twin(48_000, 0..384_000, &beats, [deck, deck]);
        assert!(!original.complete && !original.discriminates_20ms(&twin));
        let sides = &original.windows[0].sides;
        let offsets = vec![main as i64; if expect_main { 8 } else { 0 }];
        assert_eq!([&sides[0].offsets, &sides[1].offsets], [&offsets; 2]);
    }

    #[kithara::test(native)]
    fn real_music_phase_cross_deck_antiphase() {
        let [aligned, shifted] = kick_pair(1, |_| {});
        assert!(aligned.discriminates_20ms(&shifted));
        for (end, gain) in [(384_000, -1.0), (48_000, -0.25)] {
            let [inverted, twin] = kick_pair(1, |pcm| {
                for frame in &mut pcm[..end] {
                    *frame = [gain * frame[0]; 2];
                }
            });
            let w = &inverted.windows[0];
            assert_eq!(w.mutual_p95, Some(0));
            assert!(w.min_kick_correlation.is_some_and(|v| v < -0.99));
            assert!(!inverted.complete && !inverted.discriminates_20ms(&twin));
        }
    }

    #[kithara::test(native)]
    fn real_music_phase_contiguous_backbeat() {
        check_backbeat(348, 0.0, 0.32);
    }

    #[kithara::test(native)]
    fn real_music_phase_short_hat_backbeat() {
        check_backbeat(360, 0.0, 0.32);
        check_backbeat(364, 0.0, 0.32);
        check_backbeat(360, 90.0, 0.32);
    }

    #[kithara::test(native)]
    fn real_music_phase_variable_hat() {
        check_backbeat(360, 0.0, 0.30);
    }

    fn check_backbeat(start: usize, decay: f32, first: f32) {
        let mut pcm = vec![[0.0; 2]; 2048];
        for (i, frame) in pcm[start..372].iter_mut().enumerate() {
            let gain = if i < 3 { first } else { 0.32 };
            *frame =
                [gain * (TAU * i as f32 / 3.0).cos() * (-decay * i as f32 / 48_000.0).exp(); 2];
        }
        for (i, frame) in pcm[372..start + 192].iter_mut().enumerate() {
            let phase = TAU * i as f32 / 48.0;
            *frame = [0.25 * (phase.cos() + (3.0 * phase).cos()); 2];
        }
        assert_eq!(observed(Percussion::Backbeat, &pcm), [372]);
        pcm.rotate_right(960);
        assert_eq!(observed(Percussion::Backbeat, &pcm), [1332]);
    }

    #[kithara::test(native)]
    fn real_music_phase_minimum_sine_double_tempo() {
        check_sine(&[], 0);
    }

    #[kithara::test(native)]
    fn real_music_phase_prefixed_sine_double_tempo() {
        check_sine(&[0.0, 0.3, -0.3].repeat(12), 36);
    }

    #[kithara::test(native)]
    fn real_music_phase_overlapping_sine_double_tempo() {
        check_sine(&[0.3, -0.3, 0.0].repeat(60), 36);
    }

    fn check_sine(prefix: &[f32], lead: usize) {
        let mut pcm = vec![[0.0; 2]; 96_000];
        for (frame, &sample) in pcm[48_000 - lead..].iter_mut().zip(prefix) {
            *frame = [sample; 2];
        }
        for at in [24_000, 48_000, 72_000] {
            for (i, frame) in pcm[at..at + 144].iter_mut().enumerate() {
                let time = i as f32 / 48_000.0;
                let phase = TAU * 75.0 * time;
                let sample = if at == 48_000 {
                    phase.sin()
                } else {
                    phase.cos()
                };
                *frame = [frame[0] + 0.25 * sample * (-90.0 * time).exp(); 2];
            }
        }
        assert_eq!(observed(Percussion::Kick, &pcm), [24_000, 48_000, 72_000]);
        pcm.rotate_right(960);
        assert_eq!(observed(Percussion::Kick, &pcm), [24_960, 48_960, 72_960]);
    }
}
