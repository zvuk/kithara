pub(crate) use kithara_devtools_ratchet::Check;

use super::{
    super::config::IdiomsConfig, arc_mutex_collection, await_under_guard, branch_chains,
    derivable_built_default, derivable_clone, derivable_control, derivable_control_painter,
    derivable_debug, derivable_default, derivable_delegation, derivable_deref, derivable_display,
    derivable_enum_str, derivable_error, derivable_event, derivable_from, derivable_getter,
    derivable_into_probe_arg, derivable_mirror, derivable_patch, derivable_phase, derivable_ranged,
    derivable_serialize, derivable_skin_walk, derivable_variants, guard_cascade, loop_allocation,
    no_passthrough_builder, pure_collect_loop, retry_fallback, thin_wrapper_economy,
};

pub(crate) type Context<'a> = kithara_devtools_ratchet::CheckContext<'a, IdiomsConfig>;
pub(crate) type Fixer = kithara_devtools_ratchet::Fixer<IdiomsConfig>;
pub use kithara_devtools_ratchet::RedundantAccessorsLookup;
pub(crate) use kithara_devtools_ratchet::ScanPolicy as CheckPolicy;

pub(crate) fn registry<'a>() -> Vec<Box<dyn Check<IdiomsConfig> + 'a>> {
    vec![
        Box::new(branch_chains::BranchChains),
        Box::new(guard_cascade::GuardCascade),
        Box::new(derivable_delegation::DerivableDelegation),
        Box::new(derivable_clone::DerivableClone),
        Box::new(derivable_control::DerivableControl),
        Box::new(derivable_control_painter::DerivableControlPainter),
        Box::new(derivable_built_default::DerivableBuiltDefault),
        Box::new(derivable_debug::DerivableDebug),
        Box::new(derivable_default::DerivableDefault),
        Box::new(derivable_from::DerivableFrom),
        Box::new(derivable_ranged::DerivableRanged),
        Box::new(derivable_serialize::DerivableSerialize),
        Box::new(derivable_skin_walk::DerivableSkinWalk),
        Box::new(derivable_patch::DerivablePatch),
        Box::new(derivable_phase::DerivablePhase),
        Box::new(derivable_deref::DerivableDeref),
        Box::new(derivable_display::DerivableDisplay),
        Box::new(derivable_error::DerivableError),
        Box::new(derivable_event::DerivableEvent),
        Box::new(derivable_getter::DerivableGetter),
        Box::new(derivable_into_probe_arg::DerivableIntoProbeArg),
        Box::new(derivable_mirror::DerivableMirror),
        Box::new(derivable_enum_str::DerivableEnumStr),
        Box::new(derivable_variants::DerivableVariants),
        Box::new(loop_allocation::LoopAllocation),
        Box::new(pure_collect_loop::PureCollectLoop),
        Box::new(arc_mutex_collection::ArcMutexCollection),
        Box::new(await_under_guard::AwaitUnderGuard),
        Box::new(retry_fallback::RetryFallback),
        Box::new(no_passthrough_builder::NoPassthroughBuilder),
        Box::new(thin_wrapper_economy::ThinWrapperEconomy),
    ]
}

#[cfg(test)]
mod removed_rules {
    use super::registry;

    #[test]
    fn pure_collect_loop_is_registered_and_old_heuristics_stay_out() {
        let ids: Vec<_> = registry().into_iter().map(|check| check.id()).collect();
        assert!(
            ids.contains(&"pure_collect_loop"),
            "pure push/extend collect must stay registered"
        );
        for absent in [
            "accumulator_loops",
            "box_concrete_type",
            "const_group_enum_shape",
            "fat_loop_body",
            "function_branch_density",
            "loop_flag_accumulator",
            "manual_question_mark",
            "multi_accumulator_loop",
            "nested_if_let_pyramid",
            "parallel_loops",
            "pointwise_loop",
        ] {
            assert!(
                ids.iter().all(|id| *id != absent),
                "{absent} is not the pure-collect predicate"
            );
        }
    }
}

#[cfg(test)]
mod per_file_declaration_tests {
    use std::path::Path;

    use anyhow::Result;
    use cargo_metadata::{Metadata, MetadataCommand};
    use kithara_devtools_context::common::scope::Scope;
    use kithara_devtools_ratchet::{scan::Scan, violation::Violation};
    use rayon::prelude::*;

    use super::{Check, Context, registry};
    use crate::config::IdiomsConfig;

    /// The keys `check` finds over the whole scope, and the keys it finds
    /// over each file of the scope alone, each sorted.
    fn both_ways(check: &dyn Check<IdiomsConfig>, ctx: &Context<'_>) -> (Vec<String>, Vec<String>) {
        let keys = |violations: Vec<Violation>| {
            violations
                .into_iter()
                .map(|violation| violation.key)
                .collect::<Vec<_>>()
        };
        let mut together = keys(check.run(ctx).expect("a whole-scope run"));
        let mut apart = Vec::new();
        for path in ctx.scan.rs_files(ctx.scope).expect("walk the scope").iter() {
            let view = ctx.scan.for_file(path);
            apart.extend(keys(
                check
                    .run(&Context {
                        scan: &view,
                        ..*ctx
                    })
                    .expect("a single-file run"),
            ));
        }
        together.sort();
        apart.sort();
        (together, apart)
    }

    /// A check that reports the first file of its scope only when another
    /// file is beside it, so its verdict depends on what else was scanned.
    struct Neighbourly;

    impl Check<IdiomsConfig> for Neighbourly {
        fn id(&self) -> &'static str {
            "neighbourly"
        }

        fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
            let files = ctx.scan.rs_files(ctx.scope)?;
            Ok(files
                .get(1)
                .map(|_| {
                    Violation::warn(self.id(), files[0].display().to_string(), "has a neighbour")
                })
                .into_iter()
                .collect())
        }
    }

    /// The workspace, its idioms configuration, and a scope over the checks'
    /// own sources, which are dense with the shapes the checks look for.
    fn fixture() -> (Metadata, IdiomsConfig, Scope) {
        let metadata = MetadataCommand::new().exec().expect("workspace metadata");
        let config = IdiomsConfig::load(
            &metadata
                .workspace_root
                .as_std_path()
                .join(".config")
                .join("idioms"),
        )
        .expect("idioms config");
        let checks = crate::testing::package().join("src").join("checks");
        (metadata, config, Scope::new(Vec::new(), vec![checks]))
    }

    fn no_redundant_accessors(
        _metadata: &Metadata,
        workspace_root: &Path,
        _scope: &Scope,
    ) -> Result<std::collections::BTreeSet<String>> {
        anyhow::ensure!(
            !workspace_root.as_os_str().is_empty(),
            "workspace root must be set"
        );
        Ok(std::collections::BTreeSet::new())
    }

    /// The declaration says a check's verdict about a file depends on that
    /// file alone. Here the claim is exercised rather than trusted: a check
    /// that correlates files loses the correlation file by file and differs.
    #[test]
    fn a_declared_per_file_check_finds_the_same_in_each_file_alone() {
        let (metadata, config, scope) = fixture();
        let workspace_root = metadata.workspace_root.as_std_path();
        let scan = Scan::new(workspace_root);
        let ctx = Context {
            indexes: &kithara_devtools_ratchet::SharedIndexes::default(),
            config: &config,
            metadata: &metadata,
            workspace_root,
            scan: &scan,
            scope: &scope,
            redundant_accessors: Some(no_redundant_accessors),
        };

        let judged: Vec<(&'static str, usize, bool)> = registry()
            .par_iter()
            .filter(|check| check.caches_by_file())
            .map(|check| {
                let effective = check.policy().scope(&scope);
                let (together, apart) = both_ways(
                    check.as_ref(),
                    &Context {
                        scope: &effective,
                        ..ctx
                    },
                );
                (check.id(), together.len(), together == apart)
            })
            .collect();

        assert!(
            judged.iter().map(|(_, found, _)| found).sum::<usize>() > 0,
            "the scope produced no findings, so agreeing about it proves nothing"
        );
        let disagreeing: Vec<&str> = judged
            .iter()
            .filter(|(_, _, agreed)| !agreed)
            .map(|(id, _, _)| *id)
            .collect();
        assert!(
            disagreeing.is_empty(),
            "these checks declare per-file verdicts but correlate files: {disagreeing:?}"
        );
    }

    /// The comparison above must be able to fail.
    #[test]
    fn a_check_that_reads_its_neighbours_is_caught() {
        let (metadata, config, scope) = fixture();
        let workspace_root = metadata.workspace_root.as_std_path();
        let scan = Scan::new(workspace_root);
        let ctx = Context {
            indexes: &kithara_devtools_ratchet::SharedIndexes::default(),
            config: &config,
            metadata: &metadata,
            workspace_root,
            scan: &scan,
            scope: &scope,
            redundant_accessors: Some(no_redundant_accessors),
        };

        let (together, apart) = both_ways(&Neighbourly, &ctx);

        assert_eq!(together.len(), 1);
        assert!(apart.is_empty(), "alone, no file has a neighbour");
    }
}

#[cfg(test)]
mod autofix_tests {
    use kithara_devtools_ratchet::violation::{Report, Violation};

    use super::registry;

    #[test]
    fn registered_checks_offer_autofix_exactly_when_fixable() {
        let mut fixable = 0;
        let mut readonly = 0;
        for check in registry() {
            let can_fix = check.is_fixable();
            if can_fix {
                fixable += 1;
            } else {
                readonly += 1;
            }
            let mut report = Report::default();
            report.extend_with_autofix(
                [
                    Violation::warn(check.id(), "warning.rs", "warning"),
                    Violation::deny(check.id(), "error.rs", "error"),
                ],
                check
                    .autofix_hint(kithara_devtools_ratchet::Namespace::Idioms)
                    .as_deref(),
            );
            assert!(
                report
                    .violations
                    .iter()
                    .all(|finding| finding.autofix.is_some() == can_fix),
                "{}",
                check.id()
            );
            assert_eq!(report.warn_count(), 1);
            assert_eq!(report.deny_count(), 1);
        }
        assert!(fixable > 0);
        assert!(readonly > 0);
    }
}
