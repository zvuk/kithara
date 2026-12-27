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

impl Percussion {
    fn bands(self) -> &'static [f32] {
        match self {
            Self::Kick => &[85.0],
            Self::Backbeat => &[850.0, 2700.0],
        }
    }

    fn corroborated(self, pcm: &[[f32; 2]], rate: u32, step: usize) -> bool {
        let (onset, body) = pcm.split_at(step);
        let power = |part: &[[f32; 2]]| part.iter().map(|&x| mono(x).powi(2)).sum::<f32>();
        let energy = power(body);
        energy > 0.1 * power(onset)
            && self.bands().iter().all(|&center| {
                let mut filter = bandpass(rate, center);
                body.iter().map(|&x| filter(mono(x)).powi(2)).sum::<f32>() > 0.1 * energy
            })
    }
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
    let tau = |hz: f32| rate as f32 / (std::f32::consts::TAU * hz);
    let alpha = |hz| 1.0 - (-tau(hz).recip()).exp();
    let low = alpha(160.0);
    let high = alpha(3200.0);
    let (rise, response) = match deck.profile {
        Percussion::Kick => (tau(160.0).round() as usize, low),
        Percussion::Backbeat => (tau(3200.0).round() as usize, high - low),
    };
    let floor = 0.01;
    let mut strongest = 0.0;
    let mut slow = 0.0;
    let mut fast = 0.0;
    let mut previous = 0.0_f32;
    let mut history = 0.0_f32;
    let mut before = 0.0;
    let mut length = 0;
    let mut edges = Vec::new();
    let decay = 0.8_f32.powf(1.0 / step as f32);
    for (index, &frame) in deck.pcm.iter().enumerate() {
        let sample = mono(frame);
        slow += low * (sample - slow);
        fast += high * (sample - fast);
        let band = match deck.profile {
            Percussion::Kick => slow,
            Percussion::Backbeat => fast - slow,
        };
        let slope = (band - previous).abs();
        if band.abs() <= previous.abs() {
            length = 0;
            strongest = 0.0;
        } else if slope > strongest && slope >= response * floor {
            before = history;
            strongest = slope;
            length = 1;
        } else if length > 0 {
            length += 1;
        }
        previous = band;
        let energy = band * band;
        history = (history * decay).max(energy);
        let partial = index + 1 == deck.pcm.len() && length > 0 && length < rise;
        if energy <= 2.5 * before || (!partial && (length != rise || band.abs() <= floor)) {
            continue;
        }
        let at = index + 1 - length;
        let edge = start + at as i64;
        let Some(attack) = deck.pcm.get(at..at + 7 * step) else {
            edges.push((None, edge));
            continue;
        };
        if !deck.profile.corroborated(attack, rate, step) {
            continue;
        }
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
    let mut candidates = Vec::new();
    let mut offsets = Vec::new();
    for &(owner, edge) in &evidence.edges {
        if frames.contains(&owner.unwrap_or(edge)) {
            candidates.push(edge);
            if let Some(host) = owner
                && annotations
                    .get(offsets.len())
                    .is_some_and(|a| a.host == host)
            {
                offsets.push(edge - host);
            }
        }
    }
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
            && d.pcm.iter().flatten().all(|v| v.is_finite())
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
