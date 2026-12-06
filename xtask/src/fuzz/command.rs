//! CLI planning and execution for `just test fuzz`.

use std::path::PathBuf;

use anyhow::{Result, ensure};
use clap::Args;
use kithara_devtools::Ctx;
use tracing::info;

use super::{
    consts,
    invoke::{self, Classification, Scope},
    policy::{Inventory, Target},
    record,
};

#[derive(Debug, Args)]
pub(crate) struct FuzzArgs {
    /// Campaign seconds passed to libFuzzer as `-max_total_time`.
    #[arg(long)]
    seconds: Option<u64>,
    /// Replay this input once through the selected target instead of a campaign.
    #[arg(long, value_name = "FILE")]
    input: Option<PathBuf>,
    /// Sealed invocation record binding a replay to its canonical target and limits.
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
        info!(
            target = %target.name,
            classification = ?outcome.classification,
            invocation = %outcome.sealed.path.display(),
            invocation_checksum = %outcome.sealed.checksum,
            outcome = %outcome.outcome_path.display(),
            "fuzz invocation finished"
        );
        ensure!(
            outcome.classification == Classification::Completed,
            "fuzz target `{}` ended as {:?}; record {}",
            target.name,
            outcome.classification,
            outcome.sealed.path.display()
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
            let target = record::admit_replay(inventory, &record::read(record_path)?.record)?;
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
        return Ok(InvocationPlan {
            targets: vec![target],
            scope: PlanScope::Replay {
                input: input.clone(),
            },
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
    Ok(InvocationPlan {
        targets,
        scope: PlanScope::Campaign { seconds },
    })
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

    fn mk(
        seconds: Option<u64>,
        input: Option<&str>,
        record: Option<PathBuf>,
        rest: &[&str],
    ) -> FuzzArgs {
        FuzzArgs {
            seconds,
            input: input.map(PathBuf::from),
            record,
            args: rest.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn campaign_replay_and_record_planning() {
        let inv = Inventory::load(&crate::testing::workspace::root()).expect("inventory");
        let def = plan_invocation(&mk(None, None, None, &[]), &inv).expect("default");
        assert!(matches!(
            def.scope,
            PlanScope::Campaign {
                seconds: consts::DEFAULT_CAMPAIGN_SECONDS
            }
        ));
        assert_eq!(def.targets.len(), 9);

        let pos = plan_invocation(&mk(None, None, None, &["30", "encoded_media_decode"]), &inv)
            .expect("pos");
        assert!(
            matches!(pos.scope, PlanScope::Campaign { seconds: 30 })
                && pos.targets[0].name == "encoded_media_decode"
        );

        let flag =
            plan_invocation(&mk(Some(45), None, None, &["aes_decrypt"]), &inv).expect("flag");
        assert!(
            matches!(flag.scope, PlanScope::Campaign { seconds: 45 })
                && flag.targets[0].name == "aes_decrypt"
        );

        for bad in [
            mk(Some(0), None, None, &[]),
            mk(None, None, None, &["no_such_target"]),
            mk(Some(10), Some("s"), None, &["aes_decrypt"]),
            mk(None, Some("s"), None, &["aes_decrypt", "file_config"]),
        ] {
            assert!(plan_invocation(&bad, &inv).is_err());
        }

        let target = inv.target("encoded_media_decode").expect("target");
        let dir = tempdir().expect("tempdir");
        let rec_path = dir.path().join("inv.json");
        test_record(
            &inv,
            &target.name,
            target.policy.clone(),
            InvocationMode::Replay,
        )
        .seal(&rec_path)
        .expect("seal");
        let guided = plan_invocation(&mk(None, Some("seed"), Some(rec_path.clone()), &[]), &inv)
            .expect("guided");
        assert_eq!(guided.targets[0].name, "encoded_media_decode");
        assert!(
            plan_invocation(
                &mk(None, Some("seed"), Some(rec_path), &["aes_decrypt"]),
                &inv
            )
            .is_err()
        );
    }
}
