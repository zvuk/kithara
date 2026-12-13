pub(crate) use kithara_devtools_ratchet::Check;

use super::{
    super::config::IdiomsConfig, accumulator_loops, arc_mutex_collection, await_under_guard,
    box_concrete_type, branch_chains, const_group_enum_shape, derivable_built_default,
    derivable_clone, derivable_control, derivable_control_painter, derivable_debug,
    derivable_default, derivable_delegation, derivable_deref, derivable_display,
    derivable_enum_str, derivable_error, derivable_event, derivable_from, derivable_getter,
    derivable_into_probe_arg, derivable_mirror, derivable_patch, derivable_phase, derivable_ranged,
    derivable_serialize, derivable_skin_walk, derivable_variants, fat_loop_body,
    function_branch_density, guard_cascade, loop_allocation, loop_flag_accumulator,
    manual_question_mark, multi_accumulator_loop, nested_if_let_pyramid, no_passthrough_builder,
    parallel_loops, pointwise_loop, pure_collect_loop, retry_fallback, thin_wrapper_economy,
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
        Box::new(accumulator_loops::AccumulatorLoops),
        Box::new(multi_accumulator_loop::MultiAccumulatorLoop),
        Box::new(parallel_loops::ParallelLoops),
        Box::new(pointwise_loop::PointwiseLoop),
        Box::new(manual_question_mark::ManualQuestionMark),
        Box::new(loop_allocation::LoopAllocation),
        Box::new(pure_collect_loop::PureCollectLoop),
        Box::new(box_concrete_type::BoxConcreteType),
        Box::new(arc_mutex_collection::ArcMutexCollection),
        Box::new(await_under_guard::AwaitUnderGuard),
        Box::new(function_branch_density::FunctionBranchDensity),
        Box::new(retry_fallback::RetryFallback),
        Box::new(fat_loop_body::FatLoopBody),
        Box::new(loop_flag_accumulator::LoopFlagAccumulator),
        Box::new(const_group_enum_shape::ConstGroupEnumShape),
        Box::new(nested_if_let_pyramid::NestedIfLetPyramid),
        Box::new(no_passthrough_builder::NoPassthroughBuilder),
        Box::new(thin_wrapper_economy::ThinWrapperEconomy),
    ]
}

#[cfg(test)]
mod restored_idiom_policy {
    use cargo_metadata::MetadataCommand;
    use kithara_devtools_context::common::scope::Scope;
    use kithara_devtools_ratchet::{
        baseline::Baseline,
        scan::Scan,
        violation::{Severity, Violation},
    };

    use super::{CheckPolicy, Context, registry};
    use crate::config::{IdiomsConfig, ThresholdsConfig};

    const RESTORED: &[&str] = &[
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
    ];

    struct Sample {
        id: &'static str,
        severity: Severity,
        source: String,
    }

    /// Restored imperative-idiom checks stay registered and emit warnings.
    /// `pure_collect_loop` stays registered, per-file, and deny for explicit collection calls.
    #[test]
    fn restored_idioms_remain_warn_beside_pure_collect_deny() {
        let checks = registry();
        let ids: Vec<_> = checks.iter().map(|check| check.id()).collect();
        assert_eq!(
            ids.iter().filter(|id| **id == "pure_collect_loop").count(),
            1
        );
        assert!(
            ids.iter().all(|id| *id != "jump"),
            "jump is a shared helper, not a check"
        );
        for &id in RESTORED {
            assert_eq!(
                ids.iter().filter(|found| **found == id).count(),
                1,
                "{id} must stay registered once"
            );
        }
        let pure = checks
            .iter()
            .find(|check| check.id() == "pure_collect_loop")
            .expect("pure_collect_loop");
        assert!(
            pure.caches_by_file(),
            "explicit call targets require no sibling delivery proof"
        );
        assert_eq!(pure.policy(), CheckPolicy::Default);
        for check in &checks {
            if RESTORED.contains(&check.id()) {
                assert!(check.caches_by_file(), "{}", check.id());
                assert_eq!(check.policy(), CheckPolicy::Default, "{}", check.id());
            }
        }

        let config = IdiomsConfig {
            thresholds: ThresholdsConfig::default(),
        };
        assert!(
            config
                .thresholds
                .accumulator_loops
                .detect
                .iter()
                .map(String::as_str)
                .eq(["push", "extend", "sum", "count"])
        );
        assert!(config.thresholds.accumulator_loops.ignore_with_break);
        assert!(config.thresholds.multi_accumulator_loop.ignore_with_break);
        assert_eq!(config.thresholds.function_branch_density.warn_own, 12);
        assert_eq!(config.thresholds.fat_loop_body.for_stmt_threshold, 6);
        assert_eq!(config.thresholds.fat_loop_body.nested_ctrl_threshold, 1);
        assert_eq!(config.thresholds.const_group_enum_shape.min_group_size, 3);
        assert_eq!(config.thresholds.nested_if_let_pyramid.min_depth, 2);

        let metadata = MetadataCommand::new().exec().expect("workspace metadata");
        let scan = Scan::new(metadata.workspace_root.as_std_path());
        let mut warns = Vec::new();
        let mut denies = Vec::new();
        for sample in samples() {
            let found = diagnose(&config, &metadata, &scan, sample.id, &sample.source);
            assert!(
                !found.is_empty(),
                "{} emitted nothing for its positive fixture",
                sample.id
            );
            assert!(
                found
                    .iter()
                    .all(|violation| violation.severity == sample.severity),
                "{} default severity is {:?}, got {:?}",
                sample.id,
                sample.severity,
                found
                    .iter()
                    .map(|violation| violation.severity)
                    .collect::<Vec<_>>()
            );
            match sample.severity {
                Severity::Warn => warns.extend(found),
                Severity::Deny => denies.extend(found),
            }
        }
        assert!(
            !Baseline::default().diff(&warns).has_failures(),
            "a new warning does not fail an empty baseline"
        );
        assert!(
            Baseline::default().diff(&denies).has_failures(),
            "pure_collect_loop deny still fails an empty baseline"
        );
    }

    fn samples() -> Vec<Sample> {
        let mut dense = String::from("fn dense(a: bool) {\n");
        for _ in 0..13 {
            dense.push_str("    if a {}\n");
        }
        dense.push_str("}\n");
        vec![
            sample(
                "accumulator_loops",
                Severity::Warn,
                "fn f(xs: &[i32]) -> Vec<i32> { \
                 let mut acc = Vec::new(); \
                 for x in xs { acc.push(*x); } \
                 acc }",
            ),
            sample(
                "accumulator_loops",
                Severity::Warn,
                "fn f(xs: &[i32]) -> i32 { \
                 let mut total = 0; \
                 for x in xs { total += *x; } \
                 total }",
            ),
            sample(
                "accumulator_loops",
                Severity::Warn,
                "fn f(xs: &[i32]) -> usize { \
                 let mut n = 0; \
                 for x in xs { if *x > 0 { n += 1; } } \
                 n }",
            ),
            sample(
                "box_concrete_type",
                Severity::Warn,
                "struct S { x: i32 } fn f() { let _ = Box::new(S { x: 1 }); }",
            ),
            sample(
                "const_group_enum_shape",
                Severity::Warn,
                "pub const STATE_IDLE: u8 = 0; \
                 pub const STATE_RUNNING: u8 = 1; \
                 pub const STATE_DONE: u8 = 2;",
            ),
            sample(
                "fat_loop_body",
                Severity::Warn,
                "fn x(xs: &mut [i32], ys: &[i32]) { \
                 for x in xs.iter_mut() { \
                     *x = 0; *x += 1; *x += 2; *x += 3; *x += 4; *x += 5; \
                     for y in ys { *x += *y; } \
                 } }",
            ),
            Sample {
                id: "function_branch_density",
                severity: Severity::Warn,
                source: dense,
            },
            sample(
                "loop_flag_accumulator",
                Severity::Warn,
                "fn x(xs: &[i32]) -> bool { \
                 let mut started = false; \
                 for v in xs { if *v > 0 { started = true; } } \
                 started }",
            ),
            sample(
                "manual_question_mark",
                Severity::Warn,
                "fn f(r: Result<i32, ()>) -> Result<i32, ()> { \
                 let v = match r { Ok(v) => v, Err(e) => return Err(e) }; \
                 Ok(v) }",
            ),
            sample(
                "multi_accumulator_loop",
                Severity::Warn,
                "fn f(xs: &[i32]) { \
                 let mut a = Vec::new(); \
                 let mut b = Vec::new(); \
                 for x in xs { a.push(*x); b.push(*x); } }",
            ),
            sample(
                "nested_if_let_pyramid",
                Severity::Warn,
                "fn x(state: &mut S) { \
                 if let Some(ctx) = state.ctx.as_mut() { \
                     if let Err(_) = ctx.update() {} \
                     if let Some(backend) = ctx.active_backend_mut() { \
                         let _ = backend.render(0); \
                     } \
                 } }",
            ),
            sample(
                "parallel_loops",
                Severity::Warn,
                "fn f(xs: &[i32]) { \
                 for x in xs { let _ = x; } \
                 for x in xs { let _ = x; } }",
            ),
            sample(
                "pointwise_loop",
                Severity::Warn,
                "fn x(o: &mut [f32], m: &[f32], n: usize) { \
                 for (o, &m) in o.iter_mut().zip(m.iter()).take(n) { *o += m; } }",
            ),
            sample(
                "pure_collect_loop",
                Severity::Deny,
                "fn f(xs: &[u8]) -> Vec<u8> {\n    \
                 let mut out = Vec::new();\n    \
                 for x in xs { ::std::vec::Vec::push(&mut out, *x); }\n    \
                 out\n}\n",
            ),
        ]
    }

    fn sample(id: &'static str, severity: Severity, source: &str) -> Sample {
        Sample {
            id,
            severity,
            source: source.to_string(),
        }
    }

    fn diagnose(
        config: &IdiomsConfig,
        metadata: &cargo_metadata::Metadata,
        scan: &Scan,
        id: &str,
        source: &str,
    ) -> Vec<Violation> {
        let dir = tempfile::tempdir().expect("fixture directory");
        let path = dir.path().join("fixture.rs");
        std::fs::write(&path, source).expect("write fixture");
        let view = scan.for_file(&path);
        let scope = Scope::new(Vec::new(), vec![path]);
        let indexes = kithara_devtools_ratchet::SharedIndexes::default();
        let workspace_root = metadata.workspace_root.as_std_path();
        let ctx = Context {
            indexes: &indexes,
            config,
            metadata,
            workspace_root,
            scan: &view,
            scope: &scope,
            redundant_accessors: None,
        };
        registry()
            .into_iter()
            .find(|check| check.id() == id)
            .expect(id)
            .run(&ctx)
            .expect(id)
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
