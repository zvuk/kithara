use std::collections::BTreeSet;

use anyhow::{Context, Result, bail, ensure};

use super::{Arm, Declaration};
use crate::bench::{
    case::Case,
    observation::UniqueValue,
    result::AllocatorPolicy,
    source::{ALLOCATOR_FEATURES, target_parts},
};

const METRICS: [&str; 5] = [
    "allocations",
    "allocated_bytes",
    "cpu_seconds",
    "rss_bytes",
    "physical_footprint_bytes",
];
const POWER_SOURCES: [&str; 2] = ["ac", "battery"];
const THERMAL_STATES: [&str; 4] = ["nominal", "fair", "serious", "critical"];

impl Arm {
    pub(super) fn features(&self) -> Result<Vec<&str>> {
        let parts = target_parts(&self.target)?;
        let mut features: Vec<_> = parts
            .get(2)
            .into_iter()
            .flat_map(|features| features.split(','))
            .filter(|feature| !feature.is_empty())
            .collect();
        features.sort_unstable();
        Ok(features)
    }
}

impl Declaration {
    pub(super) fn parse(input: &str) -> Result<Self> {
        let UniqueValue(value) =
            serde_json::from_str(input).context("parse qualification declaration")?;
        let declaration: Self = serde_json::from_value(value)?;
        declaration.validate()?;
        Ok(declaration)
    }

    pub(super) fn case_ids(&self) -> BTreeSet<String> {
        self.system
            .cases
            .iter()
            .map(|case| case.id.clone())
            .collect()
    }

    pub(super) fn arm(&self, name: &str) -> Result<&Arm> {
        match name {
            "system" => Ok(&self.system),
            "candidate" => Ok(&self.candidate),
            other => bail!("unknown qualification arm {other:?}"),
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.format_version == 1,
            "unsupported qualification declaration format"
        );
        ensure!(
            self.system.policy == AllocatorPolicy::System,
            "the System arm must declare the system allocator policy"
        );
        ensure!(
            self.candidate.policy == AllocatorPolicy::Mimalloc,
            "the candidate arm must declare the mimalloc allocator policy"
        );
        ensure!(
            self.system.target != self.candidate.target,
            "qualification arms must be separate bench artifacts"
        );
        for arm in [&self.system, &self.candidate] {
            target_parts(&arm.target)?;
            validate_cases(&arm.cases)?;
        }
        let system = target_parts(&self.system.target)?;
        let candidate = target_parts(&self.candidate.target)?;
        let system_features = self.system.features()?;
        let mut candidate_features = self.candidate.features()?;
        if system[0] == "kithara-integration-tests" {
            ensure!(
                !system_features
                    .iter()
                    .any(|f| ALLOCATOR_FEATURES.contains(f)),
                "the System arm must not enable mimalloc"
            );
            candidate_features.retain(|f| !ALLOCATOR_FEATURES.contains(f));
        }
        ensure!(
            system[0] == candidate[0]
                && system[1] != candidate[1]
                && system_features == candidate_features,
            "qualification arms must use one package and identical workload features in separate bench targets"
        );
        ensure!(
            self.system.cases == self.candidate.cases,
            "qualification arms declare different case parameters or boundaries"
        );
        ensure!(
            !self.filter.trim().is_empty()
                && !self.filter.starts_with('-')
                && !self.filter.chars().any(char::is_control),
            "qualification needs a valid filter"
        );
        ensure!(self.pairs > 0, "qualification needs at least one pair");
        ensure!(
            self.warmup_pairs < self.pairs,
            "qualification warm-up pairs must leave a retained pair"
        );
        ensure!(
            self.pair_order.len()
                == usize::try_from(self.pairs).context("qualification pair count")?,
            "qualification pair order does not cover every declared pair"
        );
        for order in &self.pair_order {
            let arms: BTreeSet<_> = order.iter().map(String::as_str).collect();
            ensure!(
                order.len() == 2 && arms == BTreeSet::from(["candidate", "system"]),
                "each qualification pair runs the System and candidate arm once"
            );
        }
        for orders in [
            &self.pair_order[..],
            &self.pair_order[usize::try_from(self.warmup_pairs)?..],
        ] {
            let first = orders.iter().filter(|order| order[0] == "system").count();
            ensure!(
                first.abs_diff(orders.len() - first) <= 1,
                "qualification pair order must balance which arm runs first"
            );
        }
        ensure!(
            self.confidence.is_finite() && self.confidence > 0.0 && self.confidence < 1.0,
            "qualification confidence must be a probability"
        );
        ensure!(!self.metrics.is_empty(), "qualification declares no metric");
        for (name, bounds) in &self.metrics {
            ensure!(
                METRICS.contains(&name.as_str()),
                "unknown qualification metric {name:?}"
            );
            ensure!(
                bounds.useful_gain.is_finite()
                    && bounds.useful_gain >= 0.0
                    && bounds.non_regression.is_finite()
                    && bounds.non_regression >= 0.0,
                "qualification metric {name:?} needs finite non-negative bounds"
            );
        }
        ensure!(
            self.metrics.values().any(|bounds| bounds.primary),
            "qualification needs at least one primary metric"
        );
        ensure!(
            POWER_SOURCES.contains(&self.host_policy.power_source.as_str())
                && THERMAL_STATES.contains(&self.host_policy.thermal_state.as_str())
                && self.host_policy.max_competing_cpu_percent.is_finite()
                && self.host_policy.max_competing_cpu_percent >= 0.0,
            "qualification host policy is not a supportable host condition"
        );
        Ok(())
    }
}

fn validate_cases(cases: &[Case]) -> Result<()> {
    ensure!(
        !cases.is_empty(),
        "qualification arm has no case declarations"
    );
    for case in cases {
        case.validate()?;
    }
    let declared: BTreeSet<_> = cases.iter().map(|case| case.id.as_str()).collect();
    ensure!(
        declared.len() == cases.len(),
        "qualification arm has duplicate case declarations"
    );
    Ok(())
}
