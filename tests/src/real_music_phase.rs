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

const MIN_LEVEL: f32 = 0.01;

impl Percussion {
    fn bands(self) -> &'static [f32] {
        match self {
            Self::Kick => &[85.0],
            Self::Backbeat => &[850.0, 2700.0],
        }
    }

    fn envelope(self, block: &[f32], basis: &[[f32; 4]]) -> f32 {
        if block.iter().all(|&x| x == 0.0) {
            return 0.0;
        }
        let n = block.len() as f32;
        match self {
            Self::Kick => block.iter().sum::<f32>().abs() / n,
            Self::Backbeat => {
                let mut bins = [0.0; 4];
                for (&sample, weights) in block.iter().zip(basis) {
                    for (bin, weight) in bins.iter_mut().zip(weights) {
                        *bin += sample * weight;
                    }
                }
                let body = bins[0].hypot(bins[1]);
                let crack = bins[2].hypot(bins[3]);
                let amplitude = 2.0 * body.min(crack) / n;
                let energy = block.iter().map(|x| x * x).sum::<f32>();
                if amplitude * amplitude * n > 0.1 * energy {
                    amplitude
                } else {
                    0.0
                }
            }
        }
    }

    fn sustained(self, before: &[f32], onset: &[f32], basis: &[[f32; 4]]) -> bool {
        match self {
            Self::Kick => {
                let mut energy = 0.0;
                for &sample in onset {
                    if sample.abs() < MIN_LEVEL {
                        return false;
                    }
                    energy += sample * sample;
                }
                let prior = before.iter().map(|x| x * x).sum::<f32>();
                energy > 1.5 * prior
            }
            Self::Backbeat => self.envelope(onset, basis) >= MIN_LEVEL,
        }
    }
}

fn transient_band(pcm: &[[f32; 2]], step: usize) -> Vec<f32> {
    let limit = pcm.len() + 4;
    let mut band = vec![0.0; limit + step];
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
    let last = band[limit - 1];
    band[limit..].fill(last);
    band
}

fn attack_frame(
    profile: Percussion,
    band: &[f32],
    from: usize,
    end: usize,
    basis: &[[f32; 4]],
) -> Option<usize> {
    let step = basis.len();
    let sum = |part: &[f32]| part.iter().map(|&x| f64::from(x)).sum::<f64>();
    let mut left = sum(&band[from.saturating_sub(step)..from]);
    let mut right = sum(&band[from..from + step]);
    let mut contrast = |i: usize| match profile {
        Percussion::Kick => {
            let value = (right.abs() - left * right.signum()) as f32;
            if i + step < band.len() {
                let entering = f64::from(band[i]);
                left += entering - i.checked_sub(step).map_or(0.0, |j| f64::from(band[j]));
                right += f64::from(band[i + step]) - entering;
            }
            value
        }
        Percussion::Backbeat => {
            let level = |block: &[f32]| profile.envelope(block, basis) * block.len() as f32;
            level(&band[i..i + step]) - level(&band[i.saturating_sub(step)..i])
        }
    };
    let mut previous = contrast(from);
    let mut change = 0.0;
    let mut strongest = 0.0;
    let mut at = None;
    for i in from..end {
        let current = contrast(i + 1);
        let slope = previous - current;
        let edge = slope - change;
        if edge > strongest
            && previous > 0.0
            && profile.sustained(&band[i.saturating_sub(step)..i], &band[i..i + step], basis)
        {
            at = Some(i);
            strongest = edge;
        }
        change = slope;
        previous = current;
    }
    at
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
            let difference: f32 = block
                .iter()
                .map(|&[left, right]| {
                    side((left - right) * 0.5).powi(2) - mid((left + right) * 0.5).powi(2)
                })
                .sum();
            if difference > 0.0001 * block.len() as f32 {
                inverted.push(start + (i * step) as i64);
            }
        }
    }
    inverted
}

fn analyze(deck: &Deck<'_>, rate: u32, start: i64) -> Evidence {
    let step = rate as usize / 1000;
    let basis: Vec<_> = (0..step)
        .map(|i| {
            let phase = std::f32::consts::TAU * (i as f32 - (step - 1) as f32 * 0.5) / step as f32;
            let (s, c) = phase.sin_cos();
            let (s3, c3) = (3.0 * phase).sin_cos();
            [s, c, s3, c3]
        })
        .collect();
    let filtered = transient_band(deck.pcm, step);
    let band = &filtered[4..4 + deck.pcm.len()];
    let mut edges = Vec::new();
    let mut next = 0;
    let mut threshold = 0.0_f32;
    let release = 0.5_f32.powf(1.0 / 12.0);
    let quiet_floor = MIN_LEVEL / (step as f32).sqrt();
    let mut quiet = 0;
    let mut segment = 0;
    for (i, block) in band.chunks(step).enumerate() {
        for (j, sample) in block.iter().enumerate() {
            if sample.abs() < quiet_floor {
                quiet += 1;
            } else {
                if quiet >= step {
                    segment = i * step + j;
                    next = 0;
                    threshold = 0.0;
                }
                quiet = 0;
            }
        }
        if quiet >= block.len() {
            continue;
        }
        threshold *= release;
        if i < next || deck.profile.envelope(block, &basis) < threshold.max(MIN_LEVEL) {
            continue;
        }
        let from = (i.saturating_sub(1) * step).max(segment);
        let end = ((i + 2) * step).min(band.len());
        let Some(at) = attack_frame(deck.profile, &filtered[4..], from, end, &basis) else {
            if i * step + 7 * step > band.len() {
                edges.push((None, start + (i * step) as i64));
            }
            continue;
        };
        let edge = start + at as i64;
        let Some(attack) = band.get(at..at + 7 * step) else {
            edges.push((None, edge));
            break;
        };
        let mut levels = attack
            .chunks_exact(step)
            .map(|block| deck.profile.envelope(block, &basis));
        let onset = levels.next().expect("seven attack blocks");
        let body = levels.next().expect("second attack block");
        let sustain = levels.fold(0.0, f32::max);
        if onset.min(body).min(sustain) < MIN_LEVEL || onset.min(body) < 0.1 * sustain {
            continue;
        }
        next = at / step + 7;
        threshold = 1.5 * onset.max(body).max(sustain);
        let mut owners = deck.attacks.iter().filter(|a| {
            a.consumed
                .is_some_and(|x| x.abs_diff(edge) <= u64::from(rate) / 12)
        });
        let owner = owners
            .next()
            .filter(|_| owners.next().is_none())
            .map(|a| a.host);
        edges.push((owner, edge));
    }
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
    let context = decks.iter().all(|d| {
        d.pcm.len() as i64 == frames.end - frames.start
            && d.pcm.iter().all(|[l, r]| l.is_finite() && r.is_finite())
    }) && beats.windows(2).all(|pair| pair[0] < pair[1]);
    let edges = decks.each_ref().map(|d| analyze(d, rate, frames.start));
    let mut windows = Vec::new();
    let coverage = coverage(&frames, beats);
    for (range, complete_bars) in coverage {
        let sides = [0, 1].map(|i| measure_side(&decks[i], &range, &edges[i], rate));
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
