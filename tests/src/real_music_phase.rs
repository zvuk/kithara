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

fn band_power(pcm: &[[f32; 2]], rate: u32, center: f32, skip: usize) -> f32 {
    let (sin, cos) = (std::f32::consts::TAU * center / rate as f32).sin_cos();
    let alpha = sin * 0.5;
    let scale = (1.0 + alpha).recip();
    let mut first = 0.0;
    let mut second = 0.0;
    let mut power = 0.0;
    for (i, &frame) in pcm.iter().enumerate() {
        let input = mono(frame) * alpha * scale;
        let output = input + first;
        first = second + 2.0 * cos * scale * output;
        second = -input - (1.0 - alpha) * scale * output;
        if i >= skip {
            power += output * output;
        }
    }
    power
}

fn corroborated(profile: Percussion, pcm: &[[f32; 2]], rate: u32, step: usize) -> bool {
    let Some(attack) = pcm.get(..step * 7) else {
        return false;
    };
    let cross: f32 = attack.iter().map(|[left, right]| left * right).sum();
    let onset: f32 = attack[..step].iter().map(|&x| mono(x).powi(2)).sum();
    let power: f32 = attack[step..].iter().map(|&x| mono(x).powi(2)).sum();
    if cross < 0.0 || power <= 0.1 * onset {
        return false;
    }
    match profile {
        Percussion::Kick => band_power(attack, rate, 85.0, step) > 0.1 * power,
        Percussion::Backbeat => {
            band_power(attack, rate, 850.0, step) > 0.1 * power
                && band_power(attack, rate, 2700.0, step) > 0.1 * power
        }
    }
}

fn leading_edge(pcm: &[[f32; 2]], end: usize, step: usize) -> Option<usize> {
    let begin = end.saturating_sub(2 * step);
    let region = &pcm[begin..(end + 6 * step).min(pcm.len())];
    let peak = region.iter().map(|&x| mono(x).abs()).fold(0.0, f32::max);
    let crest = region.iter().position(|&x| mono(x).abs() == peak)?;
    let edge = region[..crest]
        .iter()
        .rposition(|&x| mono(x).abs() < peak * 0.6)
        .map_or(0, |i| i + 1);
    let sustain = step / 4;
    let run = region.get(edge..edge + sustain)?;
    let active = run
        .iter()
        .filter(|&&x| mono(x).abs() >= peak * 0.25)
        .count();
    (begin + edge < end && active * 2 >= sustain).then_some(begin + edge)
}

fn candidates(profile: Percussion, pcm: &[[f32; 2]], rate: u32, start: i64) -> Vec<i64> {
    let mut slow = 0.0_f32;
    let mut fast = 0.0_f32;
    let mut power = 0.0_f32;
    let mut previous = 0.0_f32;
    let mut result = Vec::new();
    let step = rate as usize / 1000;
    let alpha = |hz: f32| 1.0 - (-std::f32::consts::TAU * hz / rate as f32).exp();
    let low = alpha(160.0);
    let mid = alpha(3200.0);
    let mut total = 0.0_f32;
    let ratio = match profile {
        Percussion::Kick => 0.035,
        Percussion::Backbeat => 0.15,
    };
    for (index, block) in pcm.chunks_exact(step).enumerate() {
        let mut energy = 0.0;
        let mut raw = 0.0;
        for &frame in block {
            let mono = mono(frame);
            slow += low * (mono - slow);
            fast += mid * (mono - fast);
            let band = match profile {
                Percussion::Kick => slow,
                Percussion::Backbeat => fast - slow,
            };
            energy += band * band;
            raw += mono * mono;
        }
        let edge = energy > 0.0001 * step as f32 && energy > 4.0 * previous;
        if edge
            && energy > ratio * raw
            && power < 0.4 * energy
            && total < 0.5 * raw
            && let Some(at) = leading_edge(pcm, (index + 1) * step, step)
            && corroborated(profile, &pcm[at..], rate, step)
        {
            let frame = start + at as i64;
            if result
                .last()
                .is_none_or(|last| frame - last > 2 * step as i64)
            {
                result.push(frame);
            }
        }
        previous = energy;
        power = (power * 0.8).max(energy);
        total = (total * 0.8_f32).max(raw);
    }
    result
}

fn assigned_edges(deck: &Deck<'_>, rate: u32, start: i64) -> Vec<(i64, i64)> {
    candidates(deck.profile, deck.pcm, rate, start)
        .into_iter()
        .map(|edge| {
            let owner = deck
                .attacks
                .iter()
                .filter_map(|a| {
                    let distance = a.consumed?.abs_diff(edge);
                    (distance <= u64::from(rate) / 12).then_some((distance, a.host))
                })
                .min();
            (owner.map_or(edge, |(_, host)| host), edge)
        })
        .collect()
}

fn inverted_attack(deck: &Deck<'_>, at: i64, start: i64, rate: u32) -> bool {
    let radius = i64::from(rate) / 12;
    let step = rate as usize / 1000;
    let index = |frame: i64| (frame - start).clamp(0, deck.pcm.len() as i64) as usize;
    deck.pcm[index(at - radius)..index(at + radius + 1)]
        .chunks(step)
        .any(|block| {
            let cross: f32 = block.iter().map(|[left, right]| left * right).sum();
            cross < -0.0001 * block.len() as f32
        })
}

fn measure_side(
    deck: &Deck<'_>,
    frames: &Range<i64>,
    edges: &[(i64, i64)],
    rate: u32,
    start: i64,
) -> Side {
    let annotations: Vec<_> = deck
        .attacks
        .iter()
        .copied()
        .filter(|a| frames.contains(&a.host))
        .collect();
    let candidates: Vec<_> = edges
        .iter()
        .filter_map(|&(host, edge)| frames.contains(&host).then_some(edge))
        .collect();
    let offsets: Vec<_> = annotations
        .iter()
        .zip(&candidates)
        .take_while(|(a, x)| {
            a.consumed
                .is_some_and(|at| at.abs_diff(**x) <= u64::from(rate) / 12)
        })
        .map(|(a, x)| x - a.host)
        .collect();
    let inverted = annotations
        .iter()
        .filter_map(|a| a.consumed)
        .filter(|&at| inverted_attack(deck, at, start, rate))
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
    let edges = decks
        .each_ref()
        .map(|d| assigned_edges(d, rate, frames.start));
    let mut windows = Vec::new();
    let start = frames.start;
    let ranges: Vec<_> = beats
        .windows(17)
        .filter(|b| b[0] >= frames.start && b[16] <= frames.end)
        .map(|b| b[0]..b[16])
        .collect();
    let first = ranges.first().map_or(frames.end, |r| r.start);
    let last = ranges.last().map_or(frames.end, |r| r.end);
    let mut coverage: Vec<_> = ranges.into_iter().map(|r| (r, true)).collect();
    if first > frames.start
        && (beats.first().is_none_or(|&b| b > frames.start)
            || decks.iter().any(|d| {
                d.attacks
                    .iter()
                    .any(|a| (frames.start..first).contains(&a.host))
            }))
    {
        coverage.insert(0, (frames.start..first, false));
    }
    if last < frames.end {
        if let Some(b) = beats
            .windows(18)
            .find(|b| b[16] == last && b[17] >= frames.end)
        {
            let offset = 1 + ((frames.end - last) * (b[1] - b[0]) - 1) / (b[17] - last);
            coverage.push((b[0] + offset..frames.end, true));
        } else {
            coverage.push((last..frames.end, false));
        }
    }
    if coverage.is_empty() {
        coverage.push((frames, false));
    }
    for (range, complete_bars) in coverage {
        let sides = [0, 1].map(|i| measure_side(&decks[i], &range, &edges[i], rate, start));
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
