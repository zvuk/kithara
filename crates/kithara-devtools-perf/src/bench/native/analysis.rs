use num_traits::AsPrimitive as _;
use rand::{RngExt as _, SeedableRng as _, rngs::StdRng, seq::SliceRandom as _};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Role {
    Optimization,
    Regression,
    Shipping,
    Control,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) enum Verdict {
    Improved,
    NoWorse,
    Control,
    Worse,
    Inconclusive,
    Invalid,
    Incomplete,
    Unavailable,
    RejectedSafety,
}

#[derive(Clone, Debug)]
pub(super) struct Sample {
    pub(super) block: usize,
    pub(super) position: usize,
    pub(super) candidate: bool,
    pub(super) frames: u64,
    pub(super) sample_rate: u32,
    pub(super) phase_cpu: f64,
    pub(super) phase_wall: f64,
    pub(super) process_cpu: f64,
    pub(super) process_wall: f64,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct Interval {
    pub(super) length: usize,
    pub(super) lower: f64,
    pub(super) upper: f64,
    pub(super) ratio: f64,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct Analysis {
    pub(super) verdict: Verdict,
    pub(super) phase_cpu: Vec<Interval>,
    pub(super) phase_wall: Vec<Interval>,
    pub(super) process_cpu: Vec<Interval>,
    pub(super) process_wall: Vec<Interval>,
}

/// Frozen process order; true denotes the candidate.
pub(super) fn orders() -> Vec<[bool; 4]> {
    let mut order = vec![[false, true, true, false]; 15];
    order.extend(vec![[true, false, false, true]; 15]);
    order.shuffle(&mut StdRng::seed_from_u64(20261203));
    order
}

fn validate(samples: &[Sample]) -> Option<Verdict> {
    if samples.len() < 120 {
        return Some(Verdict::Incomplete);
    }
    if samples.len() > 120 {
        return Some(Verdict::Invalid);
    }
    let order = orders();
    let work = (samples[0].frames, samples[0].sample_rate);
    let mut seen = [[false; 4]; 30];
    for (index, s) in samples.iter().enumerate() {
        if s.block >= 30
            || s.position >= 4
            || s.block != index / 4
            || s.position != index % 4
            || seen[s.block][s.position]
            || s.candidate != order[s.block][s.position]
            || (s.frames, s.sample_rate) != work
            || s.frames == 0
            || s.sample_rate == 0
            || [s.phase_cpu, s.phase_wall, s.process_cpu, s.process_wall]
                .iter()
                .any(|v| !v.is_finite() || *v <= 0.0)
            || s.phase_cpu > s.process_cpu
            || s.phase_wall > s.process_wall
        {
            return Some(Verdict::Invalid);
        }
        seen[s.block][s.position] = true;
    }
    None
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    (values[mid - 1] + values[mid]) / 2.0
}

fn intervals(samples: &[Sample], metric: impl Fn(&Sample) -> f64) -> Vec<Interval> {
    let mut blocks = [0.0; 30];
    for s in samples {
        let frames: f64 = s.frames.as_();
        let log = (metric(s) / (frames / f64::from(s.sample_rate))).ln();
        blocks[s.block] += if s.candidate { log / 2.0 } else { -log / 2.0 };
    }
    let mut point = blocks;
    let ratio = median(&mut point).exp();
    [1, 3, 5]
        .into_iter()
        .map(|length| {
            let mut rng = StdRng::seed_from_u64(20261203);
            let mut draws = Vec::with_capacity(10000);
            for _ in 0..10000 {
                let mut draw = [0.0; 30];
                for offset in (0..30).step_by(length) {
                    let start = rng.random_range(0..30);
                    for i in 0..length {
                        draw[offset + i] = blocks[(start + i) % 30];
                    }
                }
                draws.push(median(&mut draw));
            }
            draws.sort_by(f64::total_cmp);
            Interval {
                length,
                ratio,
                lower: (draws[249] * 0.025 + draws[250] * 0.975).exp(),
                upper: (draws[9749] * 0.975 + draws[9750] * 0.025).exp(),
            }
        })
        .collect()
}

fn all_pass(intervals: &[Interval], strict: bool) -> bool {
    intervals.iter().all(|i| {
        if strict {
            i.upper < 1.0
        } else {
            i.upper <= 1.0
        }
    })
}

fn worse(intervals: &[Interval]) -> bool {
    intervals.iter().all(|i| i.lower > 1.0)
}

pub(super) fn analyze(role: Role, samples: &[Sample]) -> Analysis {
    if let Some(verdict) = validate(samples) {
        return Analysis {
            verdict,
            phase_cpu: vec![],
            phase_wall: vec![],
            process_cpu: vec![],
            process_wall: vec![],
        };
    }
    let phase_cpu = intervals(samples, |s| s.phase_cpu);
    let phase_wall = intervals(samples, |s| s.phase_wall);
    let process_cpu = intervals(samples, |s| s.process_cpu);
    let process_wall = intervals(samples, |s| s.process_wall);
    let mut metrics = vec![&phase_cpu, &phase_wall];
    if role == Role::Optimization {
        metrics.extend([&process_cpu, &process_wall]);
    }
    let verdict = if [&phase_cpu, &phase_wall, &process_cpu, &process_wall]
        .iter()
        .flat_map(|m| m.iter())
        .any(|i| {
            !i.lower.is_finite() || !i.upper.is_finite() || !i.ratio.is_finite() || i.lower <= 0.0
        }) {
        Verdict::Invalid
    } else if role == Role::Control {
        Verdict::Control
    } else if metrics.iter().any(|m| worse(m)) {
        Verdict::Worse
    } else if all_pass(&phase_cpu, role == Role::Optimization)
        && all_pass(&phase_wall, false)
        && (role != Role::Optimization
            || (all_pass(&process_cpu, false) && all_pass(&process_wall, false)))
    {
        if role == Role::Optimization {
            Verdict::Improved
        } else {
            Verdict::NoWorse
        }
    } else {
        Verdict::Inconclusive
    };
    Analysis {
        verdict,
        phase_cpu,
        phase_wall,
        process_cpu,
        process_wall,
    }
}

/// Aggregate every required case; optional arms never enter this input.
pub(super) fn combine(required: &[(Role, Verdict)]) -> Verdict {
    if required.is_empty() {
        return Verdict::Incomplete;
    }
    for priority in [
        Verdict::RejectedSafety,
        Verdict::Invalid,
        Verdict::Unavailable,
        Verdict::Incomplete,
        Verdict::Worse,
        Verdict::Inconclusive,
    ] {
        if required.iter().any(|(_, v)| *v == priority) {
            return priority;
        }
    }
    if required.iter().any(|(role, v)| {
        !matches!(
            (role, v),
            (Role::Optimization, Verdict::Improved)
                | (Role::Regression | Role::Shipping, Verdict::NoWorse)
                | (Role::Control, Verdict::Control)
        )
    }) {
        return Verdict::Invalid;
    }
    if required.iter().any(|(r, _)| *r == Role::Optimization) {
        Verdict::Improved
    } else if required
        .iter()
        .any(|(r, _)| matches!(r, Role::Regression | Role::Shipping))
    {
        Verdict::NoWorse
    } else {
        Verdict::Control
    }
}

#[cfg(test)]
#[path = "analysis_tests.rs"]
mod tests;
