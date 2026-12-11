//! CLI planning and execution for `just test fuzz`.

use std::path::PathBuf;

use anyhow::{Result, ensure};
use clap::Args;
use kithara_devtools::Ctx;
use tracing::info;

use super::{
    consts,
    custody::{self, CollectionStatus, Custody},
    invoke::{self, Classification, Scope},
    policy::{Inventory, Target},
    record,
};

#[derive(Debug, Args)]
pub(crate) struct FuzzArgs {
    /// Campaign seconds passed to libFuzzer as `-max_total_time`.
    #[arg(long)]
    seconds: Option<u64>,
    /// Replay this input once through the selected target instead of a campaign; relative paths resolve from CWD.
    #[arg(long, value_name = "FILE")]
    input: Option<PathBuf>,
    /// Sealed invocation record binding a replay to its canonical target and limits; relative paths resolve from CWD.
    #[arg(long, value_name = "FILE", requires = "input")]
    record: Option<PathBuf>,
    /// Optional leading campaign seconds and/or target names.
    args: Vec<String>,
}

enum PlanScope {
    Campaign { seconds: u64 },
    Replay { input: PathBuf },
}

struct InvocationPlan<'a> {
    targets: Vec<&'a Target>,
    scope: PlanScope,
}

pub(crate) fn run(args: &FuzzArgs, ctx: &Ctx) -> Result<()> {
    let inventory = Inventory::load(&ctx.root)?;
    let plan = plan_invocation(args, &inventory)?;
    for target in plan.targets {
        let scope = match &plan.scope {
            PlanScope::Campaign { seconds } => Scope::Campaign { seconds: *seconds },
            PlanScope::Replay { input } => Scope::Replay { input },
        };
        let outcome = invoke::run(&ctx.root, &inventory, target, &scope)?;
        let envelope: Custody = custody::collect(&ctx.root, target, &outcome)?;
        info!(
            target = %target.name,
            classification = ?outcome.classification,
            invocation = %outcome.sealed.path.display(),
            invocation_checksum = %outcome.sealed.checksum,
            outcome = %outcome.outcome_path.display(),
            custody = %envelope.path.display(),
            custody_collection = ?envelope.collection.status,
            "fuzz invocation finished"
        );
        let mut failures = Vec::new();
        if outcome.classification != Classification::Completed {
            failures.push(format!("target ended as {:?}", outcome.classification));
        }
        if envelope.collection.status != CollectionStatus::Collected {
            failures.push(format!(
                "custody collection ended as {:?} ({})",
                envelope.collection.status,
                envelope.collection.notes.join("; ")
            ));
        }
        ensure!(
            failures.is_empty(),
            "fuzz target `{}`: {}; record {}; envelope {}",
            target.name,
            failures.join(" and "),
            outcome.sealed.path.display(),
            envelope.path.display()
        );
    }
    Ok(())
}

fn plan_invocation<'a>(args: &FuzzArgs, inventory: &'a Inventory) -> Result<InvocationPlan<'a>> {
    if let Some(input) = &args.input {
        ensure!(
            args.seconds.is_none(),
            "--seconds cannot combine with --input"
        );
        let target = if let Some(record_path) = &args.record {
            let resolved = invoke::resolve_path(record_path)?;
            let target = record::admit_replay(inventory, &record::read(&resolved)?.record)?;
            ensure!(
                args.args.is_empty() || (args.args.len() == 1 && args.args[0] == target.name),
                "replay target mismatch: record names `{}`",
                target.name
            );
            target
        } else {
            ensure!(args.args.len() == 1, "an input replay names one target");
            inventory.target(&args.args[0])?
        };
        let scope = PlanScope::Replay {
            input: input.clone(),
        };
        return Ok(InvocationPlan {
            targets: vec![target],
            scope,
        });
    }
    let (seconds, names) = resolve_campaign_args(args)?;
    ensure!(seconds > 0, "campaign seconds must be greater than zero");
    let targets = if names.is_empty() {
        inventory.campaign()
    } else {
        names
            .iter()
            .map(|n| inventory.target(n))
            .collect::<Result<Vec<_>>>()?
    };
    ensure!(!targets.is_empty(), "no fuzz target is selected");
    let scope = PlanScope::Campaign { seconds };
    Ok(InvocationPlan { targets, scope })
}

fn resolve_campaign_args(args: &FuzzArgs) -> Result<(u64, &[String])> {
    if let Some(seconds) = args.seconds {
        return Ok((seconds, &args.args));
    }
    if let Some(first) = args.args.first()
        && !first.is_empty()
        && first.chars().all(|ch| ch.is_ascii_digit())
    {
        return Ok((first.parse::<u64>()?, &args.args[1..]));
    }
    Ok((consts::DEFAULT_CAMPAIGN_SECONDS, &args.args))
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::fuzz::record::{InvocationMode, test_record};

    fn mk(s: Option<u64>, i: Option<&str>, r: Option<PathBuf>, args: &[&str]) -> FuzzArgs {
        let args = args.iter().map(|v| (*v).to_owned()).collect();
        FuzzArgs {
            seconds: s,
            input: i.map(PathBuf::from),
            record: r,
            args,
        }
    }

    #[test]
    fn campaign_replay_and_record_planning() {
        let root = crate::testing::workspace::root();
        let inv = Inventory::load(&root).expect("inventory");
        let plan = |a| plan_invocation(&a, &inv);
        let def = plan(mk(None, None, None, &[])).expect("default");
        let secs = consts::DEFAULT_CAMPAIGN_SECONDS;
        assert!(matches!(def.scope, PlanScope::Campaign { seconds } if seconds == secs));
        assert_eq!(def.targets.len(), 9);
        let pos = plan(mk(None, None, None, &["30", "encoded_media_decode"])).expect("pos");
        assert!(matches!(pos.scope, PlanScope::Campaign { seconds: 30 }));
        assert_eq!(pos.targets[0].name, "encoded_media_decode");
        let flag = plan(mk(Some(45), None, None, &["aes_decrypt"])).expect("flag");
        assert!(matches!(flag.scope, PlanScope::Campaign { seconds: 45 }));
        assert_eq!(flag.targets[0].name, "aes_decrypt");
        for bad in [
            mk(Some(0), None, None, &[]),
            mk(None, None, None, &["no_such_target"]),
            mk(Some(10), Some("s"), None, &["aes_decrypt"]),
            mk(None, Some("s"), None, &["aes_decrypt", "file_config"]),
        ] {
            assert!(plan(bad).is_err());
        }
        let target = inv.target("encoded_media_decode").expect("target");
        let dir = tempdir().expect("tempdir");
        let rel_p = "receipts/only_in_temp_inv.json";
        let rec_path = dir.path().join(rel_p);
        let pol = target.policy.clone();
        test_record(&inv, &target.name, pol, InvocationMode::Replay)
            .seal(&rec_path)
            .expect("seal");
        assert!(plan(mk(None, Some("seed"), Some(PathBuf::from(rel_p)), &[])).is_err());
        let via_parent = dir.path().join(format!("receipts/../{rel_p}"));
        let guided = plan(mk(None, Some("seed"), Some(via_parent), &[])).expect("guided");
        assert_eq!(guided.targets[0].name, "encoded_media_decode");
        assert!(plan(mk(None, Some("seed"), Some(rec_path), &["aes_decrypt"])).is_err());
    }
}
