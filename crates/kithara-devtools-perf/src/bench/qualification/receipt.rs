use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::de::DeserializeOwned;

use super::{Arm, ArmEvidence, CaseEvidence, Declaration, Invocation, PairEvidence, Receipt};
use crate::{
    bench::{
        case::Case,
        command::sha256,
        observation::UniqueValue,
        result::{
            CanonicalCase, CpuObservation, Observation, allocator_identities, read_allocation,
            read_observations,
        },
        source::target_parts,
    },
    evidence,
};

const BINARIES: &str = "binaries";
const DECLARATION: &str = "declaration.json";
const RECEIPT: &str = "receipt.json";

/// Convert counts without truncating their high bits; values above 2^53 round.
fn count(value: u64) -> f64 {
    let [a, b, c, d, e, f, g, h] = value.to_be_bytes();
    let high = u32::from_be_bytes([a, b, c, d]);
    let low = u32::from_be_bytes([e, f, g, h]);
    f64::from(high) * 4_294_967_296.0 + f64::from(low)
}

fn metric(case: &CanonicalCase, name: &str) -> Option<f64> {
    match name {
        "allocations" => Some(count(case.allocations)),
        "allocated_bytes" => Some(count(case.allocated_bytes)),
        "cpu_seconds" => case.cpu.as_ref().map(CpuObservation::total_seconds),
        "rss_bytes" => case
            .os_memory
            .as_ref()
            .map(|memory| count(memory.rss_bytes)),
        "physical_footprint_bytes" => case
            .os_memory
            .as_ref()
            .and_then(|memory| memory.physical_footprint_bytes)
            .map(count),
        _ => None,
    }
}

/// Read one retained run back from disk and reject anything that cannot carry a
/// verdict: a changed digest, a missing, duplicated, retried or failed
/// invocation, an arm whose allocator selection is not established, or a pair
/// whose arms did not do the same work.
pub(super) fn read_run(root: &Path) -> Result<(Declaration, String, Vec<PairEvidence>)> {
    let receipt: Receipt = read_json(&root.join(RECEIPT))?;
    ensure!(
        receipt.format_version == 1,
        "unsupported qualification receipt format"
    );
    let declaration_bytes = fs::read(root.join(DECLARATION))
        .with_context(|| format!("read {}", root.join(DECLARATION).display()))?;
    let digest = sha256(&declaration_bytes);
    ensure!(
        digest == receipt.declaration_sha256,
        "qualification declaration digest mismatch"
    );
    let declaration = Declaration::parse(
        std::str::from_utf8(&declaration_bytes)
            .context("qualification declaration is not UTF-8")?,
    )?;
    ensure!(
        sha256(&fs::read(root.join("provenance.txt"))?) == receipt.provenance_sha256,
        "qualification provenance digest mismatch"
    );
    let expected: BTreeSet<String> = std::iter::once(BINARIES.to_owned())
        .chain((1..=declaration.pairs).map(|pair| format!("pair-{pair:03}")))
        .collect();
    ensure!(
        evidence::directories(root)? == expected,
        "qualification run directories differ from the declared pairs"
    );
    let mut pairs = Vec::new();
    let mut previous_finish = 0;
    let mut expected_invocations = BTreeMap::new();
    for pair in 1..=declaration.pairs {
        let directory = root.join(format!("pair-{pair:03}"));
        let arms = evidence::directories(&directory)?;
        ensure!(
            arms == BTreeSet::from(["candidate".to_owned(), "system".to_owned()]),
            "qualification pair {pair} does not retain exactly one invocation per arm"
        );
        for name in &declaration.pair_order[usize::try_from(pair - 1)?] {
            let relative = format!("pair-{pair:03}/{name}/meta.json");
            let path = root.join(&relative);
            let digest = sha256(&fs::read(&path)?);
            ensure!(
                receipt.invocations.get(&relative) == Some(&digest),
                "qualification invocation metadata digest mismatch: {relative}"
            );
            expected_invocations.insert(relative, digest);
            let invocation: Invocation = read_json(&path)?;
            ensure!(
                invocation.started_unix_ms >= previous_finish,
                "qualification invocation order differs from frozen pair order"
            );
            previous_finish = invocation.finished_unix_ms;
        }
        let system = read_arm(
            root,
            &directory.join("system"),
            &declaration,
            pair,
            "system",
        )?;
        let candidate = read_arm(
            root,
            &directory.join("candidate"),
            &declaration,
            pair,
            "candidate",
        )?;
        ensure!(
            system.cases.keys().eq(candidate.cases.keys()),
            "qualification pair {pair} arms resolved different cases"
        );
        for (identity, system_case) in &system.cases {
            let candidate_case = &candidate.cases[identity];
            ensure!(
                system_case.frames == candidate_case.frames,
                "qualification pair {pair} case {identity:?} rendered different frame counts"
            );
        }
        pairs.push(PairEvidence {
            pair,
            system,
            candidate,
        });
    }
    ensure!(
        receipt.invocations == expected_invocations,
        "qualification receipt contains unexpected invocations"
    );
    for (name, targets) in [
        (
            "system",
            pairs
                .iter()
                .map(|pair| pair.system.target.clone())
                .collect::<BTreeSet<String>>(),
        ),
        (
            "candidate",
            pairs
                .iter()
                .map(|pair| pair.candidate.target.clone())
                .collect::<BTreeSet<String>>(),
        ),
    ] {
        ensure!(
            targets.len() == 1,
            "qualification arm {name:?} retains more than one bench target"
        );
    }
    ensure!(
        pairs
            .first()
            .is_some_and(|pair| pair.system.target != pair.candidate.target),
        "qualification arms retain the same bench target"
    );
    Ok((declaration, digest, pairs))
}

fn read_arm(
    root: &Path,
    directory: &Path,
    declaration: &Declaration,
    pair: u32,
    name: &str,
) -> Result<ArmEvidence> {
    let arm = declaration.arm(name)?;
    let invocation = read_invocation(root, directory, arm, pair, name)?;
    let allocation = directory.join("allocation.json");
    let observations_path = directory.join("observations.jsonl");
    let report = read_allocation(&allocation)?;
    let declared = declaration.case_ids();
    ensure!(
        report.ids() == declared,
        "qualification arm {name:?} pair {pair} does not retain the declared cases"
    );
    let observations = read_observations(&observations_path, arm.policy)?;
    ensure!(
        observations.keys().cloned().collect::<BTreeSet<_>>() == declared,
        "qualification owner observation inventory differs from declared cases"
    );
    let canonical = report.canonical(
        &invocation.target,
        &invocation.features,
        arm.policy,
        &observations,
    )?;
    let cases = canonical
        .cases
        .iter()
        .map(|case| {
            let observation = observations
                .get(&case.identity)
                .context("qualification case has no owner observation")?;
            Ok((
                case.identity.clone(),
                case_evidence(case, observation, declaration, arm)?,
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    Ok(ArmEvidence {
        target: invocation.target,
        executable_sha256: invocation.executable_sha256,
        cases,
    })
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let UniqueValue(value) =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    serde_json::from_value(value).with_context(|| format!("parse {}", path.display()))
}

fn read_invocation(
    root: &Path,
    directory: &Path,
    arm: &Arm,
    pair: u32,
    name: &str,
) -> Result<Invocation> {
    let invocation: Invocation = read_json(&directory.join("meta.json"))?;
    let requested = target_parts(&arm.target)?;
    let actual = target_parts(&invocation.target)?;
    ensure!(
        requested[..2] == actual[..2]
            && actual.get(2).copied().unwrap_or_default() == invocation.features.join(",")
            && arm.features()?
                == invocation
                    .features
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
        "qualification invocation target/features differ from declaration"
    );
    ensure!(
        invocation.pair == pair && invocation.arm == name,
        "qualification invocation identity mismatch in {}",
        directory.display()
    );
    ensure!(
        invocation.policy == arm.policy && invocation.inner_backend == arm.policy.inner_backend(),
        "qualification arm {name:?} retains a different allocator policy"
    );
    ensure!(
        invocation.exit_code == Some(0),
        "qualification arm {name:?} pair {pair} did not exit successfully"
    );
    ensure!(
        invocation.finished_unix_ms >= invocation.started_unix_ms,
        "qualification arm {name:?} pair {pair} has an invalid execution interval"
    );
    let binary = root.join(BINARIES).join(name);
    ensure!(
        sha256(&fs::read(&binary).with_context(|| format!("read {}", binary.display()))?)
            == invocation.executable_sha256,
        "qualification arm {name:?} executable digest mismatch"
    );
    let allocation = directory.join("allocation.json");
    let observations_path = directory.join("observations.jsonl");
    for (path, recorded) in [
        (&allocation, &invocation.allocation_sha256),
        (&observations_path, &invocation.observations_sha256),
    ] {
        let recorded = recorded.as_deref().with_context(|| {
            format!(
                "qualification arm {name:?} pair {pair} retains no {}",
                path.display()
            )
        })?;
        ensure!(
            sha256(&fs::read(path).with_context(|| format!("read {}", path.display()))?)
                == recorded,
            "qualification arm {name:?} pair {pair} {} digest mismatch",
            path.display()
        );
    }
    Ok(invocation)
}

fn case_evidence(
    case: &CanonicalCase,
    observation: &Observation,
    declaration: &Declaration,
    arm: &Arm,
) -> Result<CaseEvidence> {
    let effective: Case = serde_json::from_value(
        observation
            .other
            .get("case")
            .context("qualification case reports no effective parameters/boundaries")?
            .clone(),
    )?;
    ensure!(
        declaration
            .system
            .cases
            .iter()
            .any(|declared| declared == &effective)
            && effective.id == case.identity,
        "qualification case effective parameters/boundaries differ from declaration"
    );
    let identities = allocator_identities(&observation.other);
    ensure!(
        identities.len() == 1,
        "qualification case {:?} must establish exactly one allocator selection, found {identities:?}",
        case.identity
    );
    let selected = &observation.other[&identities[0]];
    ensure!(
        selected["policy"] == arm.policy.as_str()
            && selected["inner_backend"] == arm.policy.inner_backend(),
        "qualification case {:?} reports a different allocator selection",
        case.identity
    );
    ensure!(
        case.phases.is_some(),
        "qualification case {:?} reports no workload phases",
        case.identity
    );
    let host = observation
        .other
        .get("host")
        .context("qualification case reports no host observation")?;
    let load = host["competing_cpu_percent"]
        .as_f64()
        .context("qualification host observation has no competing CPU")?;
    ensure!(
        host["power_source"] == declaration.host_policy.power_source
            && host["thermal_state"] == declaration.host_policy.thermal_state
            && load.is_finite()
            && load >= 0.0
            && load <= declaration.host_policy.max_competing_cpu_percent,
        "qualification host policy violation"
    );
    let frames = case.frames.as_ref().with_context(|| {
        format!(
            "qualification case {:?} reports no frame count",
            case.identity
        )
    })?;
    ensure!(
        frames.rendered > 0,
        "qualification case reports zero rendered frames"
    );
    ensure!(
        case.cpu.is_some() && case.os_memory.is_some(),
        "qualification case {:?} reports no CPU or OS memory observation",
        case.identity
    );
    let metrics = declaration
        .metrics
        .keys()
        .filter_map(|name| metric(case, name).map(|value| (name.clone(), value)))
        .collect();
    Ok(CaseEvidence {
        frames: frames.rendered,
        metrics,
    })
}
