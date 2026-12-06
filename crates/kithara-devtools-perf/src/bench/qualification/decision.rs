use std::collections::BTreeMap;

use super::{
    Bounds, CaseDecision, Decision, Declaration, MetricDecision, Outcome, PairEvidence, Verdict,
};

/// `P(X <= m)` for `X ~ Binomial(n, 1/2)`, accumulated in log space so a large
/// pair count neither overflows nor underflows.
fn binomial_tail(n: u32, m: u32) -> f64 {
    let mut log_term = -f64::from(n) * std::f64::consts::LN_2;
    let mut total = 0.0_f64;
    for index in 0..=m.min(n) {
        total += log_term.exp();
        if index == n {
            break;
        }
        let remaining = f64::from(n - index);
        let step = f64::from(index + 1);
        log_term += remaining.ln() - step.ln();
    }
    total
}

/// Conservative distribution-free median interval over independent paired
/// differences, with coverage at least 1 - 2 * P(Binomial(n, 1/2) <= k - 1).
pub(super) fn paired_interval(differences: &[f64], confidence: f64) -> Option<(f64, f64)> {
    let n = differences.len();
    if n == 0 {
        return None;
    }
    let mut ordered = differences.to_vec();
    ordered.sort_by(f64::total_cmp);
    let alpha = 1.0 - confidence;
    let mut rank = 0_usize;
    for candidate in 1..=n {
        if 2.0 * binomial_tail(u32::try_from(n).ok()?, u32::try_from(candidate - 1).ok()?) <= alpha
        {
            rank = candidate;
        } else {
            break;
        }
    }
    if rank == 0 || 2 * rank > n + 1 {
        return None;
    }
    Some((ordered[rank - 1], ordered[n - rank]))
}

fn classify(interval: Option<(f64, f64)>, bounds: &Bounds) -> (Outcome, Option<[f64; 2]>) {
    let Some((low, high)) = interval else {
        return (Outcome::Unavailable, None);
    };
    let outcome = if high < -bounds.useful_gain {
        Outcome::Improved
    } else if low > bounds.non_regression {
        Outcome::Regressed
    } else if high <= bounds.non_regression {
        Outcome::Within
    } else {
        Outcome::Undecided
    };
    (outcome, Some([low, high]))
}

/// Every metric guards against regressions; only primary metrics can grant a win.
fn verdict(outcomes: impl Iterator<Item = (bool, Outcome)>) -> (Verdict, String) {
    let mut improved = false;
    let mut regressed = false;
    let mut undecided = Vec::new();
    for (primary, outcome) in outcomes {
        match outcome {
            Outcome::Improved => improved |= primary,
            Outcome::Within => {}
            Outcome::Regressed => regressed = true,
            Outcome::Undecided | Outcome::Unavailable => undecided.push(outcome),
        }
    }
    if let Some(outcome) = undecided.first() {
        let reason = if regressed {
            "a metric regresses and other evidence remains incomplete"
        } else {
            match outcome {
                Outcome::Unavailable => "retained pairs cannot establish the declared confidence",
                _ => "a metric interval spans its declared bound",
            }
        };
        return (Verdict::Inconclusive, reason.to_owned());
    }
    match (improved, regressed) {
        (true, true) => (
            Verdict::Inconclusive,
            "one metric improves while another regresses".to_owned(),
        ),
        (true, false) => (
            Verdict::Candidate,
            "a primary metric improves beyond the declared useful gain".to_owned(),
        ),
        (false, true) => (
            Verdict::SystemRetained,
            "a metric regresses beyond its declared bound".to_owned(),
        ),
        (false, false) => (
            Verdict::Inconclusive,
            "no primary metric establishes the declared useful gain".to_owned(),
        ),
    }
}

/// Decide every declared case from the retained pairs. A case whose evidence is
/// incomplete, whose metric is unavailable, or whose retained pair count cannot
/// reach the declared confidence never grants the candidate a win.
pub(super) fn decide(declaration: &Declaration, digest: &str, pairs: &[PairEvidence]) -> Decision {
    let complete = u32::try_from(pairs.len()).is_ok_and(|count| count == declaration.pairs)
        && pairs.iter().map(|pair| pair.pair).eq(1..=declaration.pairs);
    let retained: Vec<&PairEvidence> = pairs
        .iter()
        .filter(|pair| pair.pair > declaration.warmup_pairs)
        .collect();
    let cases = declaration
        .system
        .cases
        .iter()
        .map(|case| {
            let mut metrics = BTreeMap::new();
            let mut outcomes = Vec::new();
            for (name, bounds) in &declaration.metrics {
                let mut differences = Vec::new();
                let mut available = complete;
                for pair in &retained {
                    let system = pair
                        .system
                        .cases
                        .get(&case.id)
                        .and_then(|value| value.metrics.get(name));
                    let candidate = pair
                        .candidate
                        .cases
                        .get(&case.id)
                        .and_then(|value| value.metrics.get(name));
                    match (system, candidate) {
                        (Some(system), Some(candidate))
                            if system.is_finite()
                                && candidate.is_finite()
                                && *system > 0.0
                                && *candidate >= 0.0 =>
                        {
                            differences.push((candidate - system) / system);
                        }
                        _ => available = false,
                    }
                }
                let interval = available
                    .then(|| paired_interval(&differences, declaration.confidence))
                    .flatten();
                let (outcome, interval) = classify(interval, bounds);
                outcomes.push((bounds.primary, outcome));
                metrics.insert(
                    name.clone(),
                    MetricDecision {
                        primary: bounds.primary,
                        outcome,
                        retained_pairs: differences.len(),
                        interval,
                    },
                );
            }
            let (verdict, reason) = verdict(outcomes.into_iter());
            CaseDecision {
                identity: case.id.clone(),
                fingerprint: case.fingerprint(),
                verdict,
                reason,
                metrics,
            }
        })
        .collect();
    Decision {
        format_version: 1,
        confidence_method: "paired_median_sign_interval",
        measurement: "allocation_diagnostic",
        declaration_sha256: digest.to_owned(),
        platform: std::env::consts::OS,
        architecture: std::env::consts::ARCH,
        system_target: declaration.system.target.clone(),
        candidate_target: declaration.candidate.target.clone(),
        system_policy: declaration.system.policy,
        candidate_policy: declaration.candidate.policy,
        system_executable_sha256: pairs
            .first()
            .map(|pair| pair.system.executable_sha256.clone()),
        candidate_executable_sha256: pairs
            .first()
            .map(|pair| pair.candidate.executable_sha256.clone()),
        pairs: declaration.pairs,
        warmup_pairs: declaration.warmup_pairs,
        retained_pairs: retained.len(),
        confidence: declaration.confidence,
        host_policy: declaration.host_policy.clone(),
        cases,
    }
}
