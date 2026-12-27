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

const RATIO: f64 = 0.1;
const CONTRAST: f64 = 1.5;

impl Percussion {
    fn bands(self) -> &'static [f32] {
        match self {
            Self::Kick => &[85.0],
            Self::Backbeat => &[850.0, 2700.0],
        }
    }
}

fn backbeat_present(block: &[f32], basis: &[[f32; 4]]) -> bool {
    let n = block.len() as f32;
    let energy = block.iter().map(|x| x * x).sum::<f32>();
    let mut bins = [0.0; 4];
    for (&sample, weights) in block.iter().zip(basis) {
        for (bin, weight) in bins.iter_mut().zip(weights) {
            *bin += sample * weight;
        }
    }
    let body = bins[0].hypot(bins[1]);
    let crack = bins[2].hypot(bins[3]);
    4.0 * body.min(crack).powi(2) > 0.1 * n * energy
}

fn transient_band(pcm: &[[f32; 2]]) -> Vec<f32> {
    let limit = pcm.len() + 4;
    let mut band = vec![0.0; limit + 8];
    let tail = pcm.last().copied().unwrap_or_default();
    for (i, &frame) in pcm.iter().chain(std::iter::repeat_n(&tail, 4)).enumerate() {
        let sample = mono(frame) / 256.0;
        if sample != 0.0 {
            let [a, b, c, d, e, f, g, h, j] = band[i..]
                .first_chunk_mut::<9>()
                .expect("padded filter span");
            *a += sample;
            *b += 8.0 * sample;
            *c += 28.0 * sample;
            *d += 56.0 * sample;
            *e += 70.0 * sample;
            *f += 56.0 * sample;
            *g += 28.0 * sample;
            *h += 8.0 * sample;
            *j += sample;
        }
    }

    band
}

struct Segment {
    frames: Range<usize>,
    noise: f64,
}

fn segments(pcm: &[[f32; 2]], step: usize) -> Vec<Segment> {
    let energy = |[l, r]: [f32; 2]| (f64::from(l).powi(2) + f64::from(r).powi(2)) * 0.5;
    let mut result = Vec::new();
    let mut start = 0;
    let mut noise = 0.0;
    let mut previous = 0.0;
    let mut current = 0.0;
    let mut zeros = 0;
    for (i, &frame) in pcm.iter().enumerate() {
        let power = energy(frame);
        zeros = if power == 0.0 { zeros + 1 } else { 0 };
        current += power;
        if i >= step {
            let passed = energy(pcm[i - step]);
            current -= passed;
            previous += passed;
        }
        if i >= 2 * step {
            previous -= energy(pcm[i - 2 * step]);
        }
        if zeros >= step {
            current = 0.0;
            if zeros >= 2 * step {
                previous = 0.0;
            }
        }
        if i + 1 < step
            || (zeros < step
                && (previous <= 0.0
                    || current > RATIO * RATIO * previous
                    || pcm
                        .get(i + 1)
                        .is_some_and(|&next| energy(next) < energy(pcm[i + 1 - step]))))
        {
            continue;
        }
        let end = i + 1 - step;
        if end > start {
            result.push(Segment {
                frames: start..end,
                noise,
            });
        }
        start = i + 1;
        noise = (current.max(0.0) / step as f64).sqrt();
    }
    if start < pcm.len() {
        result.push(Segment {
            frames: start..pcm.len(),
            noise,
        });
    }
    result
}

fn rms(block: &[f32]) -> f64 {
    (block.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / block.len() as f64).sqrt()
}

fn attack_frame(
    pcm: &[[f32; 2]],
    crest: Range<usize>,
    peak: f64,
    noise: f64,
    step: usize,
) -> Option<usize> {
    let level = |i: usize| f64::from(mono(pcm[i]).abs());
    let rise = RATIO * (peak - noise);
    let quiet = noise + rise / (step as f64).sqrt();
    let high = noise + 2.0 * rise;
    let last = crest.rev().find(|&i| level(i) >= high)?;
    let mut first = last.saturating_sub(7 * step);
    let mut run = 0;
    for i in (first..last).rev() {
        run = if level(i) <= quiet { run + 1 } else { 0 };
        if run == 4 {
            first = i + 4;
            break;
        }
    }
    let a = (first..=last).find(|&i| level(i) >= noise + rise)?;
    let b = (a..=last).find(|&i| level(i) >= high)?;
    let at = if a == b {
        a
    } else {
        let lead = ((b - a) as f64 * (level(a) - noise) / (level(b) - level(a))).round() as usize;
        let baseline = (first.saturating_sub(4)..first)
            .rev()
            .find(|&i| level(i) <= noise)
            .unwrap_or_else(|| first.saturating_sub(1));
        a.saturating_sub(lead).max(baseline)
    };
    let mut run = 0;
    for i in a..(at + step).min(pcm.len()) {
        run = if level(i) <= quiet { run + 1 } else { 0 };
        if run == 4 {
            return None;
        }
    }
    Some(at)
}

fn low_pass(input: &[f64], width: usize) -> Vec<f64> {
    let delay = 3 * (width - 1);
    let mut band = vec![0.0; input.len() + 2 * delay];
    band[..input.len()].copy_from_slice(input);
    let mut work = vec![0.0; band.len()];
    for _ in 0..6 {
        let mut sum = 0.0;
        for (i, &sample) in band.iter().enumerate() {
            sum += sample;
            if i >= width {
                sum -= band[i - width];
            }
            work[i] = sum / width as f64;
        }
        std::mem::swap(&mut band, &mut work);
    }
    band.copy_within(delay..delay + input.len(), 0);
    band.truncate(input.len());
    band
}

fn power(samples: &[f64]) -> f64 {
    samples.iter().map(|x| x * x).sum::<f64>() / samples.len() as f64
}

#[derive(Clone, Copy)]
struct Projection {
    outer: f64,
    inner: f64,
}

impl Projection {
    fn apply(self, w: &[f64]) -> f64 {
        w[2] + self.outer * (w[0] + w[4] - 2.0 * w[2]) + self.inner * (w[1] + w[3] - 2.0 * w[2])
    }

    fn fit(samples: &[f64], energy: f64) -> Self {
        let mut xx = 0.0;
        let mut xy = 0.0;
        let mut yy = 0.0;
        let mut xc = 0.0;
        let mut yc = 0.0;
        for w in samples.windows(7) {
            let detail = |i: usize| w[i] - 2.0 * w[i + 1] + w[i + 2];
            let c = detail(2);
            let x = detail(0) + detail(4) - 2.0 * c;
            let y = detail(1) + detail(3) - 2.0 * c;
            xx += x * x;
            xy += x * y;
            yy += y * y;
            xc -= x * c;
            yc -= y * c;
        }
        let ridge = (xx + yy) * 1e-8 + energy * 1e-13;
        xx += ridge;
        yy += ridge;
        let det = xx * yy - xy * xy;
        if det <= 0.0 {
            return Self {
                outer: 0.0,
                inner: 0.0,
            };
        }
        Self {
            outer: (xc * yy - yc * xy) / det,
            inner: (yc * xx - xc * xy) / det,
        }
    }
}

struct Trend {
    level: f64,
    slope: f64,
    bend: f64,
    variance: f64,
}

impl Trend {
    fn at(&self, x: f64) -> f64 {
        self.level + x * (self.slope + x * self.bend)
    }

    fn fit(block: &[f64]) -> Self {
        let n = block.len() as f64;
        let center = (n - 1.0) / 2.0;
        let moment = (n * n - 1.0) / 12.0;
        let (mut mean, mut slope, mut bend) = (0.0, 0.0, 0.0);
        for (i, &v) in block.iter().enumerate() {
            let x = i as f64 - center;
            mean += v;
            slope += v * x;
            bend += v * (x * x - moment);
        }
        mean /= n;
        slope /= n * moment;
        bend /= n * (n * n - 1.0) * (n * n - 4.0) / 180.0;
        let level = mean - slope * center + bend * (center * center - moment);
        let slope = slope - 2.0 * center * bend;
        let mut trend = Self {
            level,
            slope,
            bend,
            variance: 0.0,
        };
        trend.variance = block
            .iter()
            .enumerate()
            .map(|(i, v)| (v - trend.at(i as f64)).powi(2))
            .sum::<f64>()
            / n;
        trend
    }
}

fn detail([a, b, c, d]: [f64; 4]) -> f64 {
    a - 3.0 * b + 3.0 * c - d
}

fn bass_boundaries(samples: &[f64], step: usize) -> Vec<usize> {
    let cell = step / 4;
    let mut cuts: Vec<usize> = Vec::new();
    let mut band = [0.0; 24];
    for q in (0..samples.len().saturating_sub(2 * cell + 4)).step_by(cell) {
        let flank = &samples[q..q + 2 * cell + 4];
        let energy = power(flank);
        let filter = Projection::fit(flank, energy);
        let values = &mut band[..2 * cell];
        for (v, w) in values.iter_mut().zip(flank.windows(5)) {
            *v = filter.apply(w);
        }
        let level = power(values);
        if level <= 1e-6 * energy {
            continue;
        }
        let trend = Trend::fit(values);
        if trend.variance > RATIO * RATIO * level || trend.bend.abs() > energy.sqrt() * 0.001 {
            continue;
        }
        let noise = (trend.variance * 16.0).max(level * 1e-7);
        let background = values
            .windows(4)
            .map(|w| detail([w[0], w[1], w[2], w[3]]).powi(2))
            .fold(noise, f64::max);
        let boundary = (q.saturating_sub(cell)..q).rev().find(|&i| {
            let value = |k| filter.apply(&samples[k..]);
            detail([i, i + 1, i + 2, i + 3].map(value)).powi(2) > background * 4.0
        });
        let Some(at) = boundary.map(|i| i + 1).or_else(|| (q == 0).then_some(0)) else {
            continue;
        };
        let origin = at as f64 - q as f64 - 2.0;
        let onset = trend.at(origin) - trend.bend * (8.0 * filter.outer + 2.0 * filter.inner);
        let slope = trend.slope + 2.0 * trend.bend * origin;
        let at = if slope.abs() > noise.sqrt() && (onset / slope - 1.0).abs() < 0.5 {
            at.saturating_sub(1)
        } else {
            at
        };
        if let Some(&last) = cuts.last() {
            if at <= last || at + step > samples.len() {
                continue;
            }
            if at - last < 3 * step {
                if at - last >= step && level <= power(&samples[at - step..at]) {
                    continue;
                }
                cuts.pop();
            } else {
                let valley = power(&samples[at - step..at]);
                let prior = samples[last.max(at.saturating_sub(24 * step))..at]
                    .chunks_exact(step)
                    .map(power)
                    .fold(0.0, f64::max);
                let next = power(&samples[at..at + step]);
                if 4.0 * valley > prior.min(next) {
                    continue;
                }
            }
        }
        cuts.push(at);
    }
    cuts
}

fn kick_edges(pcm: &[[f32; 2]], rate: u32) -> Vec<usize> {
    let step = rate as usize / 1000;
    let width = (rate as usize + 300) / 600;
    let delay = 3 * (width - 1);
    let mut edges = Vec::new();
    let mut samples = Vec::new();
    let mut zeros = 0;
    for i in 0..pcm.len() + 4 {
        let x = if i < pcm.len() {
            f64::from(mono(pcm[i]))
        } else {
            0.0
        };
        if x == 0.0 && samples.is_empty() {
            continue;
        }
        samples.push(x);
        zeros = if x == 0.0 { zeros + 1 } else { 0 };
        if zeros < 4 {
            continue;
        }
        let start = i + 1 - samples.len();
        samples.truncate(samples.len() - 4);
        if start + 7 * step > pcm.len() {
            edges.push(start);
            break;
        }
        if samples.len() + 1 < 3 * step {
            samples.clear();
            continue;
        }
        let mut cuts = bass_boundaries(&samples, step);
        cuts.push(samples.len());
        for pair in cuts.windows(2) {
            let signal = &samples[pair[0]..pair[1]];
            if signal.is_empty() {
                continue;
            }
            let mut at = start + pair[0];
            if at + 7 * step > pcm.len() {
                edges.push(at);
                break;
            }
            if signal.len() + 1 < 3 * step {
                continue;
            }
            let band = low_pass(signal, width);
            let margin = delay.min(signal.len() / 3);
            let core = margin..signal.len() - margin;
            let bass = power(&band[core.clone()]);
            let leakage = if margin == delay { 1e-6 } else { 0.001 };
            if bass <= power(&signal[core]) * leakage {
                continue;
            }
            if pair[0] == 0 && at > 0 {
                let trend = Trend::fit(&signal[..step / 4]);
                if trend.slope.abs() > trend.variance.sqrt()
                    && (trend.level / trend.slope - 1.0).abs() < 0.5
                {
                    at -= 1;
                }
            }
            if start + pair[1] - at >= 3 * step {
                edges.push(at);
            }
        }
        samples.clear();
    }
    edges
}

fn corroborated(attack: &[f32], basis: &[[f32; 4]], noise: f64) -> Option<f64> {
    let mut blocks = attack.chunks_exact(basis.len());
    let first = blocks.next()?;
    let second = blocks.next()?;
    let third = blocks.next()?;
    let present = |block| backbeat_present(block, basis);
    let mut sustain = rms(third);
    let mut supported = present(third);
    for block in blocks {
        sustain = sustain.max(rms(block));
        supported |= present(block);
    }
    let valid = present(first) && present(second) && supported;
    let a = rms(first);
    let b = rms(second);
    let peak = a.max(b).max(sustain);
    let threshold = noise + RATIO * (peak - noise);
    (valid && peak * peak > CONTRAST * noise * noise && a.min(b).min(sustain) >= threshold)
        .then_some(peak)
}

struct Evidence {
    edges: Vec<(Option<i64>, i64)>,
    inverted: Vec<i64>,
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

fn backbeat_start(pcm: &[[f32; 2]], step: usize) -> usize {
    let span = &pcm[..pcm.len().min(step * 7)];
    let peak = span.iter().map(|&v| mono(v).abs()).fold(0.0, f32::max);
    let cutoff = 2.0 * (std::f32::consts::PI * 4.0 / step as f32).sin();
    let limit = f64::from(peak * cutoff.powi(3));
    let mut start = 0;
    for (i, w) in span.windows(4).enumerate() {
        if i >= start + step {
            break;
        }
        if detail([w[0], w[1], w[2], w[3]].map(|v| f64::from(mono(v)))).abs() > limit {
            start = i + 1;
        }
    }
    start
}

fn backbeat_edges(deck: &Deck<'_>, rate: u32) -> Vec<usize> {
    let step = rate as usize / 1000;
    let basis: Vec<_> = (0..step)
        .map(|i| {
            let phase = std::f32::consts::TAU * (i as f32 - (step - 1) as f32 * 0.5) / step as f32;
            let (s, c) = phase.sin_cos();
            let (s3, c3) = (3.0 * phase).sin_cos();
            [s, c, s3, c3]
        })
        .collect();
    let filtered = transient_band(deck.pcm);
    let band = &filtered[4..4 + deck.pcm.len()];
    let mut edges = Vec::new();
    for segment in segments(deck.pcm, step) {
        let end = segment.frames.end;
        let levels: Vec<_> = band[segment.frames.clone()].chunks(step).map(rms).collect();
        let mut accepted: Option<(usize, f64)> = None;
        for (i, &peak) in levels.iter().enumerate() {
            if peak <= 0.0
                || (i > 0 && levels[i - 1] >= peak)
                || levels.get(i + 1).is_some_and(|&next| next > peak)
            {
                continue;
            }
            let mut history = [segment.noise; 7];
            let past = &levels[i.saturating_sub(7)..i];
            history[..past.len()].copy_from_slice(past);
            history.sort_unstable_by(f64::total_cmp);
            let noise = history[3];
            if peak * peak <= CONTRAST * noise * noise {
                continue;
            }
            let from = segment.frames.start + i * step;
            let Some(at) = attack_frame(deck.pcm, from..(from + step).min(end), peak, noise, step)
            else {
                continue;
            };
            let at = at + backbeat_start(&deck.pcm[at..end], step);
            if at == end || accepted.is_some_and(|(last, _)| at < last + 7 * step) {
                continue;
            }

            if at + 7 * step > band.len() {
                edges.push(at);
                break;
            }
            let Some(strength) = corroborated(&band[at..end.min(at + 7 * step)], &basis, noise)
            else {
                continue;
            };
            if let Some((last, prior)) = accepted
                && strength
                    < CONTRAST * prior * (-(at.abs_diff(last) as f64) / (12 * step) as f64).exp2()
            {
                continue;
            }
            accepted = Some((at, strength));
            edges.push(at);
        }
    }
    edges
}

fn analyze(deck: &Deck<'_>, rate: u32, start: i64) -> Evidence {
    let positions = match deck.profile {
        Percussion::Kick => kick_edges(deck.pcm, rate),
        Percussion::Backbeat => backbeat_edges(deck, rate),
    };
    let edges = positions
        .into_iter()
        .map(|at| {
            let edge = start + at as i64;
            if at + 7 * (rate as usize / 1000) > deck.pcm.len() {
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
        inverted: inverted_blocks(deck, rate, start),
    }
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
        for (a, x) in sides[0].annotations.iter().zip(&sides[0].offsets) {
            if let Some((_, y)) = sides[1]
                .annotations
                .iter()
                .zip(&sides[1].offsets)
                .find(|(b, _)| b.host == a.host)
            {
                mutual.push(y - x);
            }
        }
        let mut window = Window {
            frames: range,
            sides,
            mutual_p95: p95(&mutual),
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

    use super::{Deck, Percussion, analyze};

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
    fn real_music_phase_two_tone_kick() {
        let mut pcm = vec![[0.0; 2]; 4096];
        let carrier = [0.8, 0.0, -0.4, 0.0, -0.4, 0.0];
        for (i, frame) in pcm[348..384 + 1920].iter_mut().enumerate() {
            *frame = [carrier[i % carrier.len()]; 2];
        }
        for (i, frame) in pcm[384..384 + 1920].iter_mut().enumerate() {
            let time = i as f32 / 48_000.0;
            *frame = [frame[0] + 0.05 * (TAU * 75.0 * time).cos() * (-90.0 * time).exp(); 2];
        }
        assert_eq!(observed(Percussion::Kick, &pcm), [384]);
        pcm.rotate_right(960);
        assert_eq!(observed(Percussion::Kick, &pcm), [1344]);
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
        for (i, frame) in pcm[at..at + 1920].iter_mut().enumerate() {
            let time = i as f32 / 48_000.0;
            *frame = [frame[0] + 0.05 * (TAU * 75.0 * time).cos() * (-90.0 * time).exp(); 2];
        }
        assert_eq!(observed(Percussion::Kick, &pcm), [at as i64]);
        pcm.rotate_right(960);
        assert_eq!(observed(Percussion::Kick, &pcm), [at as i64 + 960]);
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
