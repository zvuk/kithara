use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use anyhow::{Context as _, Result, bail, ensure};
use clap::Args;
use serde::Deserialize;

use crate::{
    Ctx,
    ast_rules::{Rules, excluded_globs, filter_file_paths, source_paths, test_module_globs},
    common::{
        exclude::cfg_test_byte_ranges,
        report::{print_autofix, print_check_block},
        walker::matches_any,
    },
    util::ensure_clean_tree,
    verdict::NotClean,
};

#[derive(Debug, Args)]
pub struct AstGrepArgs {
    /// Optional paths to scan. Empty = whole workspace.
    pub paths: Vec<String>,
    /// Skip the dirty-tree gate that protects `--fix` from mixing with
    /// uncommitted user edits. Mirrors `cargo fmt`/`cargo fix` UX.
    #[arg(long = "allow-dirty")]
    pub allow_dirty: bool,
    /// Apply rule fixes by passing `--update-all` to ast-grep. Only rules
    /// that declare a `fix:` block in `.config/ast-grep/*.yml` actually
    /// rewrite anything; rules without one stay reporting-only.
    /// Refuses to run on a dirty working tree unless `--allow-dirty`.
    #[arg(long)]
    pub fix: bool,
    /// Print one diagnostic per line instead of grouping by rule.
    #[arg(long)]
    pub raw: bool,
    /// Promote every warning to an error (passes `--warning` to ast-grep).
    /// Use for exhaustive sweeps when warning-level rules should also fail.
    #[arg(long)]
    pub strict: bool,
}

#[derive(Debug, Deserialize)]
struct Match {
    range: Range,
    file: String,
    message: String,
    #[serde(rename = "ruleId")]
    rule_id: String,
    severity: String,
    metadata: Option<RuleMetadata>,
    replacement: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RuleMetadata {
    category: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Range {
    #[serde(rename = "byteOffset")]
    byte_offset: ByteOffset,
    start: Position,
}

#[derive(Debug, Deserialize)]
struct ByteOffset {
    start: usize,
}

#[derive(Debug, Deserialize)]
struct Position {
    column: u32,
    line: u32,
}

pub(crate) fn run(args: &AstGrepArgs, ctx: &Ctx) -> Result<()> {
    if args.fix {
        ensure!(
            std::fs::canonicalize(std::env::current_dir()?)? == std::fs::canonicalize(&ctx.root)?,
            "ast-grep --fix must run from its workspace root so the dirty-tree gate protects the target",
        );
        ensure_clean_tree(&ctx.root, args.allow_dirty, "ast-grep")?;
        run_native(args, ctx)?;
    }
    run_grouped(args, ctx)
}

/// Exclude test code from ast-grep at the source, consistent with the
/// `arch`/`style`/`idioms` namespaces. Each `[lint_exclude].paths` glob is
/// passed as a negated `--globs` so ast-grep skips those files for scanning
/// AND `--fix`, uniformly across all rules (per-rule `ignores:` blocks vary).
/// ast-grep's `--globs` "always overrides any other ignore logic". A file a
/// `#[cfg(test)] mod name;` declaration brings in is excluded the same way:
/// ast-grep does no cfg evaluation and reads one file at a time, so the
/// attribute standing in the parent is invisible to every rule. Inline
/// test-only items are filtered from the structured diagnostics below.
fn add_exclude_globs(cmd: &mut Command, ctx: &Ctx) {
    let project = &ctx.config;
    for pat in &project.lint_exclude.runtime_paths() {
        cmd.arg("--globs").arg(format!("!{pat}"));
    }
    for pat in test_module_globs(ctx) {
        cmd.arg("--globs").arg(format!("!{pat}"));
    }
}

fn add_source_globs(cmd: &mut Command, ctx: &Ctx) {
    for pattern in &ctx.config.workspace_scan.exclude {
        cmd.arg("--globs").arg(format!("!{pattern}"));
    }
}

fn run_native(args: &AstGrepArgs, ctx: &Ctx) -> Result<()> {
    let rules = Rules::load(ctx)?;
    let paths = filter_file_paths(ctx, &source_paths(ctx, &args.paths)?, false)?;
    if args.fix {
        let root = std::fs::canonicalize(&ctx.root)?;
        for path in &paths {
            ensure!(
                std::fs::canonicalize(ctx.root.join(path))?.starts_with(&root),
                "ast-grep --fix path is outside its workspace: {}",
                path.display(),
            );
        }
    }
    if paths.is_empty() {
        return Ok(());
    }
    let mut cmd = Command::new(ctx.config.tools.program("ast-grep"));
    cmd.current_dir(&ctx.root)
        .arg("scan")
        .arg("--config")
        .arg(rules.config())
        .arg("--report-style")
        .arg("short");
    add_exclude_globs(&mut cmd, ctx);
    add_source_globs(&mut cmd, ctx);
    if args.strict {
        cmd.arg("--warning");
    }
    if args.fix {
        cmd.arg("--update-all");
    }
    cmd.arg("--");
    for p in &paths {
        cmd.arg(p);
    }
    let status = cmd.status()?;
    if !status.success() && status.code() != Some(1) {
        bail!("ast-grep autofix failed (exit code {:?})", status.code());
    }
    Ok(())
}

/// Group scoped native rules under their declared report category.
fn parse_into(stdout: &str, by_rule: &mut BTreeMap<String, RuleGroup>) -> Result<()> {
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let m: Match = serde_json::from_str(line).context("parse ast-grep diagnostic")?;
        let rule_id = m
            .metadata
            .and_then(|metadata| metadata.category)
            .unwrap_or_else(|| m.rule_id.clone());
        let entry = by_rule.entry(rule_id.clone()).or_insert_with(|| RuleGroup {
            severity: m.severity.clone(),
            message: m.message.clone(),
            hits: Vec::new(),
        });
        ensure!(
            entry.severity == m.severity,
            "inconsistent severity for ast-grep category {rule_id}",
        );
        entry.hits.push(Hit {
            autofix: m.replacement.is_some(),
            file: m.file,
            rule_id: m.rule_id,
            column: m.range.start.column + 1,
            line: m.range.start.line + 1,
            byte_offset: m.range.byte_offset.start,
        });
    }
    Ok(())
}

fn parse_output(output: &Output, by_rule: &mut BTreeMap<String, RuleGroup>) -> Result<()> {
    if !output.status.success() && output.status.code() != Some(1) {
        bail!(
            "ast-grep failed (exit code {:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim(),
        );
    }
    let stdout = std::str::from_utf8(&output.stdout).context("decode ast-grep diagnostics")?;
    if !output.status.success() && stdout.trim().is_empty() {
        bail!("ast-grep failed without diagnostics");
    }
    parse_into(stdout, by_rule)
}

fn exclude_test_hits(groups: &mut BTreeMap<String, RuleGroup>, ctx: &Ctx) -> Result<()> {
    let excludes = excluded_globs(ctx, false)?;
    let mut ranges_by_file: BTreeMap<String, Option<Vec<std::ops::Range<usize>>>> = BTreeMap::new();
    for group in groups.values_mut() {
        group.hits.retain(|hit| {
            let path = Path::new(&hit.file);
            if matches_any(&excludes, path.strip_prefix(&ctx.root).unwrap_or(path)) {
                return false;
            }
            let ranges = ranges_by_file.entry(hit.file.clone()).or_insert_with(|| {
                let source = std::fs::read_to_string(ctx.root.join(&hit.file)).ok()?;
                cfg_test_byte_ranges(&source)
            });
            ranges
                .as_ref()
                .is_none_or(|ranges| !ranges.iter().any(|range| range.contains(&hit.byte_offset)))
        });
    }
    groups.retain(|_, group| !group.hits.is_empty());
    Ok(())
}

fn native_fixable_hits(
    groups: &BTreeMap<String, RuleGroup>,
    paths: &[PathBuf],
    ctx: &Ctx,
) -> Result<BTreeSet<(PathBuf, usize, String)>> {
    let root = ctx.root.canonicalize()?;
    if !paths.iter().all(|path| {
        root.join(path)
            .canonicalize()
            .is_ok_and(|path| path.starts_with(&root))
    }) {
        return Ok(BTreeSet::new());
    }
    Ok(groups
        .values()
        .flat_map(|group| &group.hits)
        .filter(|hit| hit.autofix)
        .filter_map(|hit| hit.autofix_key(&root))
        .collect())
}

fn restrict_autofix_scope(
    groups: &mut BTreeMap<String, RuleGroup>,
    fixable: &BTreeSet<(PathBuf, usize, String)>,
    ctx: &Ctx,
) -> Result<()> {
    let root = ctx.root.canonicalize()?;
    for group in groups.values_mut() {
        for hit in &mut group.hits {
            hit.autofix = hit.autofix
                && hit
                    .autofix_key(&root)
                    .is_some_and(|key| fixable.contains(&key));
        }
    }
    Ok(())
}

/// Runs a second pass for hard-correctness rules that must also see tests: the main scan applies
/// `[lint_exclude].paths` (production-only), so scan-all rules run together
/// without exclude globs, replacing their production-only findings.
fn run_grouped(args: &AstGrepArgs, ctx: &Ctx) -> Result<()> {
    let rules = Rules::load(ctx)?;
    let paths = filter_file_paths(ctx, &source_paths(ctx, &args.paths)?, true)?;
    let production_paths = filter_file_paths(ctx, &paths, false)?;

    let mut cmd = Command::new(ctx.config.tools.program("ast-grep"));
    cmd.current_dir(&ctx.root)
        .arg("scan")
        .arg("--config")
        .arg(rules.config())
        .arg("--include-metadata")
        .arg("--json=stream");
    add_exclude_globs(&mut cmd, ctx);
    add_source_globs(&mut cmd, ctx);
    if args.strict {
        cmd.arg("--warning");
    }
    cmd.arg("--");
    for p in &production_paths {
        cmd.arg(p);
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut by_rule: BTreeMap<String, RuleGroup> = BTreeMap::new();
    let mut fixable = BTreeSet::new();
    if !production_paths.is_empty() {
        let output = cmd.output()?;
        parse_output(&output, &mut by_rule)?;
        fixable = native_fixable_hits(&by_rule, &production_paths, ctx)?;
        exclude_test_hits(&mut by_rule, ctx)?;
    }

    if !paths.is_empty() && !rules.scan_all().is_empty() {
        let selected = rules.scan_all();
        let filter = selected
            .iter()
            .map(|id| regex::escape(id))
            .collect::<Vec<_>>()
            .join("|");
        let mut rule_cmd = Command::new(ctx.config.tools.program("ast-grep"));
        rule_cmd
            .current_dir(&ctx.root)
            .arg("scan")
            .arg("--config")
            .arg(rules.config())
            .arg("--filter")
            .arg(format!("^(?:{filter})$"))
            .arg("--include-metadata")
            .arg("--json=stream");
        if args.strict {
            rule_cmd.arg("--warning");
        }
        add_source_globs(&mut rule_cmd, ctx);
        rule_cmd.arg("--");
        for p in &paths {
            rule_cmd.arg(p);
        }
        rule_cmd.stdout(Stdio::piped());
        rule_cmd.stderr(Stdio::piped());
        let rule_out = rule_cmd.output()?;
        for group in by_rule.values_mut() {
            group.hits.retain(|hit| !selected.contains(&hit.rule_id));
        }
        by_rule.retain(|_, group| !group.hits.is_empty());
        parse_output(&rule_out, &mut by_rule)?;
    }

    restrict_autofix_scope(&mut by_rule, &fixable, ctx)?;
    if args.raw {
        for (rule, group) in &by_rule {
            for hit in &group.hits {
                println!(
                    "{}:{}:{}: {}[{rule}]: {}",
                    hit.file,
                    hit.line,
                    hit.column,
                    group.severity,
                    group.message.trim(),
                );
            }
        }
    } else {
        print_grouped(&by_rule);
    }

    let findings = print_failing_rules(&by_rule, args.strict);
    if findings > 0 {
        return Err(NotClean::raised("ast-grep", findings));
    }
    Ok(())
}

struct RuleGroup {
    message: String,
    severity: String,
    hits: Vec<Hit>,
}

impl RuleGroup {
    fn autofix_hint(&self) -> Option<&'static str> {
        self.hits
            .iter()
            .any(|hit| hit.autofix)
            .then_some("just lint ast-grep --fix")
    }
}

struct Hit {
    autofix: bool,
    file: String,
    rule_id: String,
    column: u32,
    line: u32,
    byte_offset: usize,
}

impl Hit {
    fn autofix_key(&self, root: &Path) -> Option<(PathBuf, usize, String)> {
        root.join(&self.file)
            .canonicalize()
            .ok()
            .filter(|path| path.starts_with(root))
            .map(|path| (path, self.byte_offset, self.rule_id.clone()))
    }
}

fn severity_rank(s: &str) -> u8 {
    match s {
        "error" => 0,
        "warning" => 1,
        "info" => 2,
        "hint" => 3,
        _ => 4,
    }
}

/// Print ONLY the rules that FAIL the run — error-severity always, plus
/// warning-severity under `--strict` (the severities ast-grep exits non-zero
/// on) — to stderr with each hit's `file:line:col`, so the actionable subset
/// stands out from the full grouped dump above instead of being buried in it.
/// Mirrors the arch ratchet's focused-failure block.
fn print_failing_rules(groups: &BTreeMap<String, RuleGroup>, strict: bool) -> usize {
    let threshold = if strict { 1 } else { 0 };
    let mut failing: Vec<(&String, &RuleGroup)> = groups
        .iter()
        .filter(|(_, g)| severity_rank(&g.severity) <= threshold)
        .collect();
    if failing.is_empty() {
        return 0;
    }
    failing.sort_by(|a, b| {
        severity_rank(&a.1.severity)
            .cmp(&severity_rank(&b.1.severity))
            .then_with(|| a.0.cmp(b.0))
    });
    let total: usize = failing.iter().map(|(_, g)| g.hits.len()).sum();
    eprintln!(
        "\n🛑 ast-grep: {total} failing hit(s) across {} rule(s) — fix these:",
        failing.len(),
    );
    for (rule_id, group) in failing {
        eprintln!("  [{}] {rule_id}", group.severity);
        for h in &group.hits {
            eprintln!("      ▸ {}:{}:{}", h.file, h.line, h.column);
        }
        if let Some(command) = group.autofix_hint() {
            eprintln!("      {}", crate::common::report::autofix_note(command));
        }
    }
    total
}

fn print_grouped(groups: &BTreeMap<String, RuleGroup>) {
    if groups.is_empty() {
        return;
    }
    let mut rules: Vec<(&String, &RuleGroup)> = groups.iter().collect();
    rules.sort_by(|a, b| {
        severity_rank(&a.1.severity)
            .cmp(&severity_rank(&b.1.severity))
            .then_with(|| b.1.hits.len().cmp(&a.1.hits.len()))
            .then_with(|| a.0.cmp(b.0))
    });

    let total: usize = rules.iter().map(|(_, g)| g.hits.len()).sum();

    for (i, (rule_id, group)) in rules.iter().enumerate() {
        if i > 0 {
            println!();
        }
        let summary = format!("×{} {}", group.hits.len(), group.severity);
        print_check_block(
            rule_id,
            &group.severity,
            &summary,
            Some(group.message.trim()),
            group.hits.iter().map(|h| {
                let location = format!("{}:{}:{}", h.file, h.line, h.column);
                (location, None)
            }),
        );
        print_autofix(group.autofix_hint());
    }

    println!();
    println!(
        "ast-grep: {total} hit{plural} in {rules_n} rule{rules_plural}",
        plural = if total == 1 { "" } else { "s" },
        rules_n = rules.len(),
        rules_plural = if rules.len() == 1 { "" } else { "s" },
    );
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fs, path::PathBuf, process::Command};

    use tempfile::tempdir;

    use super::{AstGrepArgs, parse_into, run_grouped};
    use crate::{Ctx, common::project::ProjectConfig};

    #[test]
    fn autofix_output_fixture() {
        let Ok(case) = std::env::var("KITHARA_AST_AUTOFIX_FIXTURE") else {
            return;
        };
        let (excluded, raw) = case.split_once('.').unwrap();
        let source = "fn production() -> u32 { 42 }";
        let (root, mut ctx, mut args) = grouped_fixture(source, "warning");
        let rule = root.path().join(".config/ast-grep/context.yml");
        let text = fs::read_to_string(&rule).unwrap();
        fs::write(rule, format!("{text}fix: '43'\n")).unwrap();
        ctx.config.lint_exclude.scan_all_rules = vec!["context".to_owned()];
        let path = if excluded == "empty" {
            ctx.config.lint_exclude.paths = vec![String::new()];
            args.paths = vec!["crates/example/src/lib.rs".to_owned()];
            root.path().join("crates/example/src/lib.rs")
        } else if excluded != "production" {
            ctx.config.lint_exclude.paths = vec![match excluded {
                "directory" => "crates/example/tests".to_owned(),
                "nested" => "crates/*/tests".to_owned(),
                _ => "**/tests/**".to_owned(),
            }];
            fs::write(root.path().join("crates/example/src/lib.rs"), "").unwrap();
            let path = root.path().join(if excluded == "nested" {
                "crates/example/nested/tests/regression.rs"
            } else {
                "crates/example/tests/regression.rs"
            });
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, source).unwrap();
            path
        } else {
            root.path().join("crates/example/src/lib.rs")
        };
        args.raw = raw == "raw";
        println!("REPORT_START");
        run_grouped(&args, &ctx).unwrap();
        println!("REPORT_END");
        args.fix = true;
        super::run_native(&args, &ctx).unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap() != source,
            matches!(excluded, "production" | "nested" | "empty"),
            "native rewrite scope",
        );
    }

    fn autofix_output(case: &str) -> String {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ast_grep::tests::autofix_output_fixture",
                "--nocapture",
            ])
            .env("KITHARA_AST_AUTOFIX_FIXTURE", case)
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .split_once("REPORT_START\n")
            .unwrap()
            .1
            .split_once("REPORT_END\n")
            .unwrap()
            .0
            .to_owned()
    }

    #[test]
    fn autofix_hints_follow_native_file_scope() {
        for case in [
            "production.grouped",
            "excluded.grouped",
            "directory.grouped",
        ] {
            let output = autofix_output(case);
            assert_eq!(output.matches(".rs:1:").count(), 1, "{case}: {output}");
            assert_eq!(
                output.contains("just lint ast-grep --fix"),
                case.starts_with("production"),
                "{case}: {output}",
            );
        }
    }

    #[test]
    fn native_fix_scope_respects_segment_wildcards() {
        let output = autofix_output("nested.grouped");
        assert_eq!(output.matches(".rs:1:").count(), 1, "{output}");
        assert!(output.contains("just lint ast-grep --fix"), "{output}");
    }

    #[test]
    fn native_fix_scope_accepts_empty_glob_with_explicit_file() {
        let output = autofix_output("empty.grouped");
        assert_eq!(output.matches(".rs:1:").count(), 1, "{output}");
        assert!(output.contains("just lint ast-grep --fix"), "{output}");
    }

    #[test]
    fn raw_autofix_output_contains_only_diagnostic_lines() {
        for case in ["production.raw", "excluded.raw"] {
            let output = autofix_output(case);
            assert_eq!(output.lines().count(), 1, "{case}: {output}");
            assert!(output.contains("warning[context]"), "{output}");
        }
    }

    #[test]
    fn autofix_hint_requires_a_remaining_native_replacement() {
        for replacement in [None, Some("43"), Some("")] {
            let mut value = serde_json::json!({
                "file": "example.rs", "message": "number", "ruleId": "example", "severity": "warning",
                "range": {"byteOffset": {"start": 0}, "start": {"column": 0, "line": 0}}
            });
            if let Some(text) = replacement {
                value["replacement"] = text.into();
            }
            let mut groups = BTreeMap::new();
            parse_into(&value.to_string(), &mut groups).unwrap();
            let group = groups.get_mut("example").unwrap();
            assert_eq!(group.autofix_hint().is_some(), replacement.is_some());
            value.as_object_mut().unwrap().remove("replacement");
            parse_into(&value.to_string(), &mut groups).unwrap();
            let group = groups.get_mut("example").unwrap();
            group.hits.retain(|hit| !hit.autofix);
            assert!(!group.hits.is_empty());
            assert!(group.autofix_hint().is_none());
        }
    }

    fn grouped_fixture(source: &str, severity: &str) -> (tempfile::TempDir, Ctx, AstGrepArgs) {
        let root = tempdir().expect("tempdir");
        fs::create_dir_all(root.path().join(".config/ast-grep")).expect("rules directory");
        fs::create_dir_all(root.path().join(".config/ast-grep-utils")).expect("utils directory");
        fs::write(
            root.path().join("sgconfig.yml"),
            "ruleDirs: [.config/ast-grep]\nutilDirs: [.config/ast-grep-utils]\n",
        )
        .expect("scan config");
        fs::write(
            root.path().join(".config/ast-grep/context.yml"),
            format!("id: context\nlanguage: Rust\nmessage: domain value\nseverity: {severity}\nrule:\n  kind: integer_literal\n  regex: '^42$'\n"),
        )
        .expect("rule");
        fs::create_dir_all(root.path().join("crates/example/src")).expect("source directory");
        fs::write(root.path().join("crates/example/src/lib.rs"), source).expect("source");
        let ctx = Ctx::new(root.path().to_owned(), ProjectConfig::default());
        let args = AstGrepArgs {
            paths: vec!["crates".to_owned()],
            allow_dirty: false,
            fix: false,
            raw: false,
            strict: false,
        };
        (root, ctx, args)
    }

    #[test]
    fn grouped_scan_filters_test_only_hits_before_deciding_failure() {
        for attr in [
            "cfg(test)",
            "cfg(all(\n test, feature = \"fixtures\"\n))",
            "test",
        ] {
            let source = format!("#[{attr}]\nfn fixture() -> u32 {{ 42 }}");
            let (_root, ctx, mut args) = grouped_fixture(&source, "error");
            assert!(run_grouped(&args, &ctx).is_ok(), "{attr}");
            args.raw = true;
            assert!(run_grouped(&args, &ctx).is_ok(), "raw: {attr}");
        }
    }

    #[test]
    fn standalone_context_scans_its_root_without_cargo_metadata() {
        let (root, ctx, mut args) = grouped_fixture("pub struct Value;", "error");
        fs::write(
            root.path().join("standalone.rs"),
            "fn value() -> u32 { 42 }",
        )
        .expect("standalone source");
        args.paths.clear();
        let error = run_grouped(&args, &ctx).expect_err("root finding remains");
        assert_eq!(
            error
                .downcast_ref::<crate::verdict::NotClean>()
                .expect("lint verdict")
                .findings,
            Some(1),
        );
        fs::write(root.path().join("standalone.rs"), "pub struct Value;")
            .expect("corrected source");
        run_grouped(&args, &ctx).expect("corrected standalone source");
    }

    #[test]
    fn grouped_scan_keeps_production_hits_on_shared_lines_and_inside_functions() {
        for source in [
            "#[cfg(test)] fn fixture() -> u32 { 42 } fn production() -> u32 { 42 }",
            "fn production() -> u32 { #[cfg(test)] fn fixture() -> u32 { 42 } 42 }",
        ] {
            assert_eq!(grouped_findings(source, "error"), Some(1));
        }
    }

    #[test]
    fn grouped_scan_judges_style_rules_on_production_code_only() {
        let body = "struct Probe;\n\
                    impl Probe { fn get_value(&self) -> u8 { 0 } }\n";
        let rules = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.config/ast-grep");
        for (source, findings) in [
            (format!("#[cfg(test)]\nmod tests {{\n{body}}}\n"), None),
            (body.to_owned(), Some(1)),
        ] {
            let (root, ctx, args) = grouped_fixture(&source, "error");
            let rule = "style.no-get-prefix-getter.yml";
            fs::copy(
                rules.join(rule),
                root.path().join(".config/ast-grep").join(rule),
            )
            .expect("copy rule");
            let verdict = run_grouped(&args, &ctx);
            let reported = verdict.err().map(|error| {
                error
                    .downcast_ref::<crate::verdict::NotClean>()
                    .expect("lint verdict")
                    .findings
            });
            assert_eq!(reported.flatten(), findings);
        }
    }

    #[test]
    fn fixer_rejects_a_target_outside_the_checked_worktree() {
        let (root, ctx, mut args) = grouped_fixture("fn production() -> u32 { 42 }", "error");
        args.fix = true;
        let error = super::run(&args, &ctx).expect_err("target and checked tree must coincide");
        assert!(error.to_string().contains("workspace root"));
        assert_eq!(read_example_lib(&root), "fn production() -> u32 { 42 }",);
    }

    #[test]
    fn grouped_scan_retains_production_errors_and_strict_warnings() {
        for attr in [
            "cfg(any(test, feature = \"mock\"))",
            "cfg(not(test))",
            "cfg_attr(feature = \"mock\", cfg(test))",
        ] {
            let source = format!("#[{attr}]\nfn production() -> u32 {{ 42 }}");
            let (_root, ctx, args) = grouped_fixture(&source, "error");
            assert!(run_grouped(&args, &ctx).is_err(), "{attr}");
        }
        let (_root, ctx, mut args) = grouped_fixture("fn production() -> u32 { 42 }", "warning");
        assert!(run_grouped(&args, &ctx).is_ok());
        args.strict = true;
        assert!(run_grouped(&args, &ctx).is_err());
    }

    #[test]
    fn grouped_scan_keeps_full_source_correctness_rules_in_tests() {
        let (root, mut ctx, args) = grouped_fixture("#[cfg(test)] mod fixture;", "error");
        fs::write(
            root.path().join("crates/example/src/fixture.rs"),
            "fn fixture() -> u32 { 42 }",
        )
        .expect("test-only external source");
        assert!(run_grouped(&args, &ctx).is_ok());
        ctx.config
            .lint_exclude
            .scan_all_rules
            .push("context".to_owned());
        assert!(run_grouped(&args, &ctx).is_err());
        ctx.config.lint_exclude.scan_all_rules.clear();
        let rule = root.path().join(".config/ast-grep/context.yml");
        let source = fs::read_to_string(&rule).expect("rule");
        fs::write(&rule, format!("{source}metadata:\n  scan_all: true\n---\nid: ordinary\nlanguage: Rust\nmetadata:\n  category: context\nmessage: domain value\nseverity: error\nrule:\n  kind: integer_literal\n  regex: '^43$'\n")).expect("colliding category");
        let fixture = root.path().join("crates/example/src/fixture.rs");
        fs::write(&fixture, "fn fixture() -> u32 { 43 }").expect("ordinary test finding");
        assert!(
            run_grouped(&args, &ctx).is_ok(),
            "a resolved rule ID must not expand as a category"
        );
        fs::write(&fixture, "fn fixture() -> u32 { 42 }").expect("scan-all test finding");
        assert!(run_grouped(&args, &ctx).is_err());
    }

    #[test]
    fn grouped_scan_rejects_execution_and_diagnostic_errors() {
        let (root, ctx, args) = grouped_fixture("", "error");
        fs::remove_file(root.path().join("sgconfig.yml")).expect("remove config");
        assert!(run_grouped(&args, &ctx).is_err());
        assert!(parse_into("invalid json", &mut BTreeMap::new()).is_err());
    }

    #[test]
    fn native_fixer_applies_edits_before_context_aware_reporting() {
        let (root, ctx, mut args) = grouped_fixture("fn production() -> u32 { 42 }", "error");
        let rule = root.path().join(".config/ast-grep/context.yml");
        let source = fs::read_to_string(&rule).expect("read rule");
        fs::write(&rule, format!("{source}fix: '43'\n")).expect("fix rule");
        args.fix = true;
        super::run_native(&args, &ctx).expect("native rewrite");
        assert_eq!(read_example_lib(&root), "fn production() -> u32 { 43 }",);
        assert!(run_grouped(&args, &ctx).is_ok());
    }

    #[test]
    fn native_fixer_rejects_files_outside_its_workspace() {
        let (root, ctx, mut args) = grouped_fixture("", "error");
        let outside = tempdir().expect("outside workspace");
        let file = outside.path().join("outside.rs");
        fs::write(&file, "fn production() -> u32 { 42 }").expect("outside source");
        let rule = root.path().join(".config/ast-grep/context.yml");
        let text = fs::read_to_string(&rule).expect("rule");
        fs::write(&rule, format!("{text}fix: '43'\n")).expect("fix rule");
        args.fix = true;
        args.paths = vec![file.to_string_lossy().into_owned()];
        let error = super::run_native(&args, &ctx).expect_err("foreign file cannot be fixed");
        assert!(error.to_string().contains("outside"));
        assert_eq!(
            fs::read_to_string(file).expect("unchanged"),
            "fn production() -> u32 { 42 }"
        );
    }

    fn rule_hits_at(rule_file: &str, relative_path: &str, source: &str) -> usize {
        let temp = tempdir().expect("tempdir");
        let source_path = temp.path().join(relative_path);
        fs::create_dir_all(source_path.parent().expect("fixture parent"))
            .expect("create fixture directory");
        fs::write(&source_path, source).expect("write fixture");

        let project = kithara_devtools_context::common::libtest::package().join("../..");
        let mut config: serde_yaml_ng::Value = serde_yaml_ng::from_str(
            &fs::read_to_string(project.join("sgconfig.yml")).expect("project scan config"),
        )
        .expect("project scan config");
        for key in ["ruleDirs", "utilDirs"] {
            if let Some(directories) = config
                .get_mut(key)
                .and_then(serde_yaml_ng::Value::as_sequence_mut)
            {
                for directory in directories {
                    *directory = serde_yaml_ng::Value::String(
                        project
                            .join(directory.as_str().expect("native rule directory"))
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        fs::write(
            temp.path().join("sgconfig.yml"),
            serde_yaml_ng::to_string(&config).expect("native scan config"),
        )
        .expect("scan config");
        let rule_id = rule_file.trim_end_matches(".yml").replace('.', "\\.");
        let output = Command::new("ast-grep")
            .current_dir(temp.path())
            .args(["scan", "--config", "sgconfig.yml", "--filter"])
            .arg(format!("^{rule_id}(\\.|$)"))
            .args(["--json=stream", relative_path])
            .output()
            .expect("run ast-grep");
        let stdout = String::from_utf8(output.stdout).expect("ast-grep stdout");
        assert!(
            output.status.success() || !stdout.is_empty(),
            "ast-grep produced no findings: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count()
    }

    fn rule_hits(rule_file: &str, source: &str) -> usize {
        rule_hits_at(
            rule_file,
            "crates/kithara-audio/src/analysis/fixture.rs",
            source,
        )
    }

    fn assert_rule_hit_table(cases: &[(&str, &str, &str, &str, usize)]) {
        for &(label, rule, relative_path, source, expected_hits) in cases {
            assert_eq!(
                rule_hits_at(rule, relative_path, source),
                expected_hits,
                "{label} ({rule} at {relative_path})",
            );
        }
    }

    #[test]
    fn raw_index_match_reports_selection_dispatch() {
        for (name, source) in [
            (
                "effect parameter",
                "fn set(change: Change) { match change.index { 0 => delay(), 1 => rate(), 2 => depth(), _ => {} } }",
            ),
            (
                "selection index",
                "fn select(index: usize) { match index { 0 => bars(), 1 => seconds(), _ => {} } }",
            ),
            (
                "slot",
                "fn select(slot: usize) { match slot { 1 => a(), 2 => b(), _ => {} } }",
            ),
            (
                "mode",
                "fn select(mode: u8) { match mode { 4 => a(), 5 => b(), _ => {} } }",
            ),
            (
                "tab",
                "fn select(tab: usize) { match tab { 0 => a(), 1 => b(), _ => {} } }",
            ),
            (
                "parameter id",
                "fn set(param_id: u8) { match param_id { 0 => a(), 1 => b(), _ => {} } }",
            ),
            (
                "prefixed identifier",
                "fn set(selected_parameter_id: u8) { match selected_parameter_id { 0 => a(), 1 => b(), _ => {} } }",
            ),
            (
                "field",
                "fn select(state: State) { match state.active_tab { 0 => a(), 1 => b(), _ => {} } }",
            ),
            (
                "accessor",
                "fn select(state: State) { match state.mode() { 0 => a(), 1 => b(), _ => {} } }",
            ),
            (
                "conversion name is insufficient",
                "impl Effect { fn from_index(index: usize) -> usize { match index { 0 => a(), 1 => b(), _ => c() } } }",
            ),
            (
                "boolean binary and unary dispatch",
                "fn check(index: usize, a: u32, b: u32, flag: bool) -> bool { match index { 0 => a == b, 1 => !flag, _ => false } }",
            ),
            (
                "or pattern arms",
                "fn select(index: usize) { match index { 0 | 1 => a(), 2 | 3 => b(), _ => {} } }",
            ),
            (
                "mixed literal and or pattern arms",
                "fn select(index: usize) { match index { 0 => a(), 1 | 2 => b(), _ => {} } }",
            ),
            (
                "executable wildcard fallback dispatch",
                "fn select(index: usize) -> u32 { match index { 0 => 10, 1 => 20, _ => recover() } }",
            ),
            (
                "executable wildcard field-chain dispatch",
                "fn select(index: usize) -> u32 { match index { 0 => 10, 1 => 20, _ => recover().fallback } }",
            ),
        ] {
            assert_eq!(
                rule_hits("idioms.no-raw-index-match.yml", source),
                1,
                "{name}"
            );
        }
    }

    #[test]
    fn raw_index_match_preserves_conversions_tables_and_arithmetic() {
        for (name, source) in [
            (
                "checked enum constructor",
                "impl Param { fn from_index(index: usize) -> Option<Self> { match index { 0 => Some(Self::Delay), 1 => Some(Self::Rate), _ => None } } }",
            ),
            (
                "TryFrom constructor",
                "impl TryFrom<usize> for Param { type Error = (); fn try_from(index: usize) -> Result<Self, Self::Error> { match index { 0 => Ok(Self::Delay), 1 => Ok(Self::Rate), _ => Err(()) } } }",
            ),
            (
                "TryFrom constructor with std::result::Result",
                "impl TryFrom<usize> for Param { type Error = (); fn try_from(index: usize) -> std::result::Result<Self, Self::Error> { match index { 0 => Ok(Self::Delay), 1 => Ok(Self::Rate), _ => Err(()) } } }",
            ),
            (
                "TryFrom constructor with core::result::Result",
                "impl TryFrom<usize> for Param { type Error = (); fn try_from(index: usize) -> core::result::Result<Self, Self::Error> { match index { 0 => Ok(Self::Delay), 1 => Ok(Self::Rate), _ => Err(()) } } }",
            ),
            (
                "From constructor",
                "impl From<u8> for Mode { fn from(mode: u8) -> Self { match mode { 0 => Self::Off, 1 => Self::On, _ => Self::Auto } } }",
            ),
            (
                "count",
                "fn frames(count: usize) { match count { 0 => a(), 1 => b(), 2 => c(), _ => {} } }",
            ),
            (
                "length",
                "fn frames(items: &[u8]) { match items.len() { 0 => a(), 1 => b(), _ => {} } }",
            ),
            (
                "modulo",
                "fn frames(index: usize) { match index % 3 { 0 => a(), 1 => b(), _ => {} } }",
            ),
            (
                "arithmetic",
                "fn frames(index: usize) { match index + 1 { 0 => a(), 1 => b(), _ => {} } }",
            ),
            (
                "numeric lookup table",
                "fn value(index: usize) -> u32 { match index { 0 => 44100, 1 => 48000, _ => 96000 } }",
            ),
            (
                "numeric lookup table with early return fallback",
                "fn value(index: usize) -> u32 { match index { 0 => 44100, 1 => 48000, _ => return 0 } }",
            ),
            (
                "numeric lookup table with identifier fallback",
                "fn value(index: usize, fallback: u32) -> u32 { match index { 0 => 44100, 1 => 48000, _ => fallback } }",
            ),
            (
                "numeric lookup table with field fallback",
                "fn value(&self, index: usize) -> u32 { match index { 0 => 44100, 1 => 48000, _ => self.fallback } }",
            ),
            (
                "arithmetic result",
                "fn value(index: usize) -> usize { match index { 0 => 0, 1 => 1, _ => index * 2 } }",
            ),
            (
                "arithmetic and unary negation result",
                "fn value(index: usize, x: i32) -> i32 { match index { 0 => x + 1, 1 => -x, _ => 0 } }",
            ),
            (
                "one integer arm",
                "fn select(index: usize) { match index { 0 => a(), _ => b() } }",
            ),
            (
                "one or-pattern arm",
                "fn select(index: usize) { match index { 0 | 1 => a(), _ => b() } }",
            ),
            (
                "integers in bodies",
                "fn select(index: usize) -> u8 { match index { 0 => 1, _ => 2 } }",
            ),
            (
                "float arms",
                "fn select(index: f32) { match index { 0.0 => a(), 1.0 => b(), _ => {} } }",
            ),
            (
                "typed variants",
                "fn set(param: Param) { match param { Param::Delay => a(), Param::Rate => b() } }",
            ),
            (
                "bitstream field",
                "fn decode(header: u32) -> u32 { match (header & 3) >> 1 { 0 => 1, 1 => 2, 2 => 4, _ => 0 } }",
            ),
            (
                "channel layout",
                "fn channels(config: Config) -> Layout { match config.channel_configuration { 1 => MONO, 2 => STEREO, 3 => SURROUND, _ => UNKNOWN } }",
            ),
            (
                "channel count",
                "fn channels(channels: usize) -> Layout { match channels { 1 => MONO, 2 => STEREO, _ => UNKNOWN } }",
            ),
            (
                "wire format tag",
                "fn decode(tag: u8) { match tag { 0 => a(), 1 => b(), 2 => c(), _ => {} } }",
            ),
            (
                "nested unrelated match",
                "fn select(index: usize, count: usize) { match index { 0 => { match count { 1 => a(), 2 => b(), _ => {} } }, _ => {} } }",
            ),
        ] {
            assert_eq!(
                rule_hits("idioms.no-raw-index-match.yml", source),
                0,
                "{name}"
            );
        }
    }

    #[test]
    fn raw_index_match_keeps_protocol_sources_and_test_files_out() {
        let project = kithara_devtools_context::common::libtest::package().join("../..");
        for path in [
            "crates/kithara-mpa/src/header.rs",
            "crates/kithara-decode/src/symphonia/codec/fdk.rs",
            "crates/kithara-encode/src/fdk/encoder.rs",
        ] {
            let source = fs::read_to_string(project.join(path)).expect("protocol source");
            assert_eq!(
                rule_hits_at("idioms.no-raw-index-match.yml", path, &source),
                0,
                "{path}"
            );
        }
        let source = "fn scenario(index: usize) { match index { 0 => a(), 1 => b(), _ => {} } }";
        for path in [
            "crates/kithara-audio/tests/scenario.rs",
            "crates/kithara-audio/src/tests/scenario.rs",
            "crates/kithara-audio/src/scenario_tests.rs",
            "crates/kithara-audio/src/tests.rs",
        ] {
            assert_eq!(
                rule_hits_at("idioms.no-raw-index-match.yml", path, source),
                0,
                "{path}"
            );
        }
    }

    fn primitive_pool_hits(source: &str) -> usize {
        rule_hits("perf.prefer-primitive-pool.yml", source)
    }

    #[test]
    fn text_conversion_rules_keep_distinct_grammars() {
        for (name, source, expected) in [
            (
                "single text parser",
                "impl Key { fn from_code(s: &str) -> Result<Self, Error> { todo!() } }",
                (1, 0),
            ),
            (
                "dual notation",
                "impl Key { pub fn from_camelot(s: &str) -> Result<Self, Error> { todo!() } pub fn from_open_key(label: &str) -> Result<Self, Error> { todo!() } }",
                (0, 0),
            ),
            (
                "separate impls",
                "impl A { fn from_a(s: &str) -> Option<Self> { todo!() } } impl B { fn from_b(s: &str) -> Option<Self> { todo!() } }",
                (2, 0),
            ),
            (
                "different input",
                "impl Key { fn from_code(s: &str) -> Option<Self> { todo!() } fn from_number(n: u32) -> Option<Self> { todo!() } }",
                (1, 1),
            ),
            (
                "different output",
                "impl Key { fn from_code(s: &str) -> Option<Self> { todo!() } fn from_name(s: &str) -> Option<Other> { todo!() } }",
                (1, 0),
            ),
            (
                "standard traits",
                "impl FromStr for Key { type Err = Error; fn from_str(s: &str) -> Result<Self, Error> { todo!() } } impl TryFrom<&[u8]> for Key { type Error = Error; fn try_from(b: &[u8]) -> Result<Self, Error> { todo!() } }",
                (0, 0),
            ),
            (
                "byte conversion",
                "impl Key { fn from_bytes(b: &[u8]) -> Result<Self, Error> { todo!() } }",
                (0, 1),
            ),
        ] {
            let actual = (
                rule_hits("rust.prefer-fromstr.yml", source),
                rule_hits("rust.prefer-tryfrom-trait.yml", source),
            );
            assert_eq!(actual, expected, "{name}");
        }
    }

    fn manual_pool_registration_hits(source: &str) -> usize {
        rule_hits("perf.no-manual-pool-registration.yml", source)
    }

    fn local_test_pool_hits(source: &str) -> usize {
        rule_hits("perf.no-local-test-pools.yml", source)
    }

    fn magic_number_hits(source: &str) -> usize {
        rule_hits("style.no-magic-numbers.yml", source)
    }

    /// Copies the raw-test rules and their shared `block-on-*` utils into a
    /// fixture so autofix runs resolve `matches:` references via `utilDirs`.
    fn install_raw_test_rules(root: &tempfile::TempDir) {
        let project = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        for util in ["block-on-fn-ref.yml", "block-on-call.yml"] {
            fs::copy(
                project.join(".config/ast-grep-utils").join(util),
                root.path().join(".config/ast-grep-utils").join(util),
            )
            .expect("copy util");
        }
        for rule in ["arch.no-raw-test.yml", "arch.no-raw-test-block-on.yml"] {
            fs::copy(
                project.join(".config/ast-grep").join(rule),
                root.path().join(".config/ast-grep").join(rule),
            )
            .expect("copy rule");
        }
    }

    fn example_lib(root: &tempfile::TempDir) -> PathBuf {
        root.path().join("crates/example/src/lib.rs")
    }

    fn read_example_lib(root: &tempfile::TempDir) -> String {
        fs::read_to_string(example_lib(root)).expect("example lib source")
    }

    fn native_fix_with_raw_rules(source: &str) -> String {
        let (root, ctx, mut args) = grouped_fixture(source, "error");
        install_raw_test_rules(&root);
        args.fix = true;
        super::run_native(&args, &ctx).expect("native rewrite");
        read_example_lib(&root)
    }

    fn grouped_findings(source: &str, severity: &str) -> Option<usize> {
        let (_root, ctx, args) = grouped_fixture(source, severity);
        run_grouped(&args, &ctx).err().and_then(|error| {
            error
                .downcast_ref::<crate::verdict::NotClean>()
                .expect("lint verdict")
                .findings
        })
    }

    fn assert_rule_count(rule: &str, source: &str, expected: usize) {
        assert_eq!(rule_hits(rule, source), expected, "{source}");
    }

    #[test]
    fn raw_test_without_block_on_autofixes_to_native() {
        let source = "#[test]\nfn t() { assert!(true); }\n";
        assert_eq!(
            native_fix_with_raw_rules(source),
            "#[kithara::test(native)]\nfn t() { assert!(true); }\n",
        );
    }

    #[test]
    fn raw_test_with_block_on_is_flagged_and_not_autofixed() {
        // Every `block_on` invocation shape is diagnosed by the block-on rule
        // and shielded from the native autofix — including macro-wrapped,
        // turbofish, multiline, and attribute/comment-gapped forms.
        for source in [
            "#[test]\nfn t() { runtime.block_on(kithara_platform::time::sleep(1)); }\n",
            "#[test]\nfn t() { block_on(async {}); }\n",
            "#[test]\nfn t() { futures_lite::future::block_on(fut); }\n",
            "#[test]\nfn t() { runtime.block_on::<()>(fut); }\n",
            "#[test]\nfn t() { assert_eq!(runtime.block_on(fut), 1); }\n",
            "#[test]\nfn t() { assert!(runtime.block_on(fut)); }\n",
            "#[test]\nfn t() { assert_eq!(runtime.block_on /* gap */ (fut), 1); }\n",
            "#[test]\nfn t() { (futures_lite::future::block_on)(fut); }\n",
            "#[test]\nfn t() { ((block_on))(fut); }\n",
            "#[test]\nfn t() { (runtime.block_on)(fut); }\n",
            "#[test]\nfn t() { assert_eq!((futures_lite::future::block_on)(timer_future), ()); }\n",
            "#[test]\nfn t() { assert_eq!((runtime.block_on)(fut), 1); }\n",
            "#[test]\nfn t() { futures_lite::future::r#block_on(timer_future); }\n",
            "#[test]\nfn t() { runtime.r#block_on(timer_future); }\n",
            "#[test]\nfn t() { r#block_on(timer_future); }\n",
            "#[test]\nfn t() { assert_eq!(runtime.r#block_on(fut), 1); }\n",
            "#[test]\nfn t() { (futures_lite::future::r#block_on)(timer_future); }\n",
            "#[test]\nfn t() { (&futures_lite::future::block_on)(timer_future); }\n",
            "#[test]\nfn t() { (&block_on)(fut); }\n",
            "#[test]\nfn t() { (&runtime.block_on)(fut); }\n",
            "#[test]\nfn t() { (&mut futures_lite::future::block_on)(timer_future); }\n",
            "#[test]\nfn t() { assert_eq!((&futures_lite::future::block_on)(timer_future), ()); }\n",
            "#[test]\nfn t() {\n    runtime.\n        block_on(fut);\n}\n",
            "#[test]\n#[ignore]\nfn t() { runtime.block_on(fut); }\n",
            "#[test]\n/// doc\nfn t() { runtime.block_on(fut); }\n",
            "#[test]\n// comment\nfn t() { runtime.block_on(fut); }\n",
        ] {
            assert_rule_count("arch.no-raw-test-block-on.yml", source, 1);
            assert_rule_count("arch.no-raw-test.yml", source, 0);
        }

        // Lookalikes are not `block_on` invocations and still autofix.
        for source in [
            "#[test]\nfn t() { runtime.block_on_underrun(false); }\n",
            "#[test]\nfn t() { fn block_on() {} }\n",
            "#[test]\nfn t() { assert!(block_on); }\n",
            "#[test]\nfn t() { let s = \"block_on(fut)\"; }\n",
            "#[test]\nfn t() { /* block_on(fut) */ }\n",
            "#[test]\nfn t() { assert_eq!(some_fn(block_on), 1); }\n",
            "#[test]\nfn t() { assert_eq!(some_fn(block_on), other()); }\n",
            "#[test]\nfn t() { assert_eq!(some_fn(block_on), some_fn2(block_on)); }\n",
        ] {
            assert_rule_count("arch.no-raw-test-block-on.yml", source, 0);
            assert_rule_count("arch.no-raw-test.yml", source, 1);
        }

        // Applying both rules leaves the block_on test untouched.
        let source = "#[test]\nfn t() { runtime.block_on(kithara_platform::time::sleep(1)); }\n";
        assert_eq!(
            native_fix_with_raw_rules(source),
            source,
            "block_on test must not be rewritten to #[kithara::test(native)]",
        );
    }

    #[test]
    fn raw_test_with_a_borrowed_block_on_callee_is_not_autofixed() {
        let source = "#[test]\nfn t() { (&futures_lite::future::block_on)(timer_future); }\n";
        assert_eq!(
            native_fix_with_raw_rules(source),
            source,
            "borrowed block_on callee must not be rewritten to #[kithara::test(native)]",
        );
    }

    #[test]
    fn raw_test_without_block_on_autofixes_next_to_a_block_on_function() {
        // `fn b` drives `block_on`, but `#[test]` belongs to `fn a`, whose empty
        // body must still autofix; the `precedes` search must not bleed past `fn a`.
        let source = "#[test]\n#[ignore]\nfn a() {}\nfn b() { runtime.block_on(fut); }\n";
        assert_eq!(
            native_fix_with_raw_rules(source),
            "#[kithara::test(native)]\n#[ignore]\nfn a() {}\nfn b() { runtime.block_on(fut); }\n",
        );
    }

    #[test]
    fn magic_number_rule_keeps_feature_enabled_and_non_test_code_visible() {
        for cfg in [
            "any(test, feature = \"mock\")",
            "not(test)",
            "feature = \"test\"",
        ] {
            let source = format!("#[cfg({cfg})]\nmod enabled {{ fn value() -> u32 {{ 42 }} }}");
            assert_eq!(magic_number_hits(&source), 1, "{cfg}");
        }
        assert_eq!(
            magic_number_hits(
                "#[cfg_attr(feature = \"mock\", cfg(test))]\nmod enabled { fn value() -> u32 { 42 } }"
            ),
            1,
        );
    }

    #[test]
    fn target_gate_rule_checks_business_code_next_to_abi_wiring() {
        let source = "#[cfg(target_os = \"android\")]\nfn gate() {}\n";
        assert_eq!(
            rule_hits_at(
                "arch.no-target-os-outside-platform.yml",
                "crates/kithara-platform/src/common/gate.rs",
                source,
            ),
            0,
        );
        for path in [
            "crates/kithara-android/src/lib.rs",
            "crates/kithara-android/src/runtime.rs",
            "crates/kithara-android/src/http/client.rs",
            "crates/kithara-ffi/src/lib.rs",
            "crates/kithara-ffi/src/native/mod.rs",
            "crates/kithara-audio/src/gate.rs",
        ] {
            assert_eq!(
                rule_hits_at("arch.no-target-os-outside-platform.yml", path, source),
                1,
                "{path}"
            );
        }
    }

    #[test]
    fn target_gate_rule_allows_structural_abi_shapes() {
        for (path, gate, declarations) in [
            (
                "crates/kithara-android/src/lib.rs",
                "target_os = \"android\"",
                &["mod extra;", "pub mod extra;", "pub(crate) mod extra;"][..],
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "not(target_arch = \"wasm32\")",
                &[
                    "mod extra;",
                    "pub use native::{asset, cipher, config, logging, meter, salt};",
                    "use other::Inner;",
                ][..],
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "target_arch = \"wasm32\"",
                &["pub mod extra;", "pub(crate) use extra::Inner;"][..],
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "all(feature = \"uniffi\", not(target_arch = \"wasm32\"))",
                &[
                    "use other::TrackId;",
                    "uniffi::extra!();",
                    "uniffi::extra! {};",
                    "uniffi::extra! {}",
                    "uniffi::extra![];",
                    "uniffi::custom::extra!();",
                ][..],
            ),
            (
                "crates/kithara-ffi/src/native/mod.rs",
                "target_os = \"android\"",
                &["mod extra;", "pub(crate) mod extra;"][..],
            ),
        ] {
            for declaration in declarations {
                let source = format!("#[cfg({gate})]\n{declaration}");
                assert_eq!(
                    rule_hits_at("arch.no-target-os-outside-platform.yml", path, &source),
                    0,
                    "{path}: {source}",
                );
            }
        }
    }

    #[test]
    fn target_gate_rule_does_not_extend_abi_allowances_to_other_items() {
        for (path, gate) in [
            (
                "crates/kithara-android/src/lib.rs",
                "target_os = \"android\"",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "not(target_arch = \"wasm32\")",
            ),
            ("crates/kithara-ffi/src/lib.rs", "target_arch = \"wasm32\""),
            (
                "crates/kithara-ffi/src/lib.rs",
                "all(feature = \"uniffi\", not(target_arch = \"wasm32\"))",
            ),
            (
                "crates/kithara-ffi/src/native/mod.rs",
                "target_os = \"android\"",
            ),
        ] {
            for declaration in [
                "fn gate() {}",
                "struct Gate;",
                "impl Gate {}",
                "const GATE: bool = true;",
                "static GATE: bool = true;",
                "trait Gate {}",
                "mod extra {}",
            ] {
                let source = format!("#[cfg({gate})]\n{declaration}");
                assert_eq!(
                    rule_hits_at("arch.no-target-os-outside-platform.yml", path, &source),
                    1,
                    "{path}: {source}",
                );
            }
            for declaration in ["mod extra;", "use other::Inner;", "uniffi::extra!();"] {
                let source = format!("mod nested {{ #[cfg({gate})] {declaration} }}");
                assert_eq!(
                    rule_hits_at("arch.no-target-os-outside-platform.yml", path, &source),
                    1,
                    "{path}: {source}",
                );
            }
        }
        for (path, source) in [
            (
                "crates/kithara-android/src/lib.rs",
                "#[cfg(target_os = \"linux\")] mod buffer;",
            ),
            (
                "crates/kithara-android/src/lib.rs",
                "#[cfg(target_os = \"android\")] use other::Inner;",
            ),
            (
                "crates/kithara-android/src/lib.rs",
                "#[cfg(target_os = \"android\")] mod buffer { fn gate() {} }",
            ),
            (
                "crates/kithara-android/src/lib.rs",
                "mod nested { #[cfg(target_os = \"android\")] mod buffer; }",
            ),
            (
                "crates/kithara-android/src/media/sys.rs",
                "#[cfg(target_os = \"android\")] mod buffer;",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "#[cfg(target_os = \"linux\")] mod extra;",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "#[cfg(not(target_arch = \"wasm32\"))] uniffi::extra!();",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "#[cfg(all(feature = \"uniffi\", not(target_arch = \"wasm32\")))] other::extra!();",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "#[cfg(all(feature = \"uniffi\", not(target_arch = \"wasm32\")))] uniffi_extra::extra!();",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "#[cfg(all(feature = \"uniffi\", not(target_arch = \"wasm32\")))] mod extra;",
            ),
            (
                "crates/kithara-audio/src/lib.rs",
                "#[cfg(not(target_arch = \"wasm32\"))] pub use native::{asset, meter};",
            ),
            (
                "crates/kithara-ffi/src/native/mod.rs",
                "#[cfg(target_os = \"android\")] fn android() {}",
            ),
        ] {
            assert_eq!(
                rule_hits_at("arch.no-target-os-outside-platform.yml", path, source),
                1,
                "{path}: {source}",
            );
        }
        let with_attributes = "#[cfg(target_os = \"android\")]\n// ABI module\n#[doc = \"Buffer\"]\nmod buffer;\n#[cfg(target_os = \"android\")]\nfn gate() {}";
        assert_eq!(
            rule_hits_at(
                "arch.no-target-os-outside-platform.yml",
                "crates/kithara-android/src/lib.rs",
                with_attributes,
            ),
            1,
        );
    }

    #[test]
    fn target_gate_rule_reports_redirected_abi_modules() {
        for (path, gate, declaration) in [
            (
                "crates/kithara-android/src/lib.rs",
                "target_os = \"android\"",
                "mod buffer;",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "not(target_arch = \"wasm32\")",
                "mod native;",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "target_arch = \"wasm32\"",
                "pub mod web;",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "not(target_arch = \"wasm32\")",
                "pub use native::{asset, meter};",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "target_arch = \"wasm32\"",
                "pub use web::Inner;",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "all(feature = \"uniffi\", not(target_arch = \"wasm32\"))",
                "use other::TrackId;",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "all(feature = \"uniffi\", not(target_arch = \"wasm32\"))",
                "uniffi::extra!();",
            ),
            (
                "crates/kithara-ffi/src/lib.rs",
                "all(feature = \"uniffi\", not(target_arch = \"wasm32\"))",
                "uniffi::extra! {}",
            ),
            (
                "crates/kithara-ffi/src/native/mod.rs",
                "target_os = \"android\"",
                "pub(crate) mod android;",
            ),
        ] {
            for redirect in [
                "#[path = \"business.rs\"]",
                "#[cfg_attr(feature = \"mock\", path = \"business.rs\")]",
            ] {
                for source in [
                    format!("{redirect}\n#[cfg({gate})]\n{declaration}"),
                    format!("#[cfg({gate})]\n{redirect}\n{declaration}"),
                ] {
                    assert_eq!(
                        rule_hits_at("arch.no-target-os-outside-platform.yml", path, &source),
                        1,
                        "{path}: {source}",
                    );
                }
            }
        }
    }

    #[test]
    fn target_gate_rule_sees_nested_cfg_without_matching_feature_strings() {
        for cfg in [
            "all(feature = \"uniffi\", not(target_arch = \"wasm32\"))",
            "any(feature = \"mock\", all(target_os = \"android\", not(target_arch = \"wasm32\")))",
        ] {
            assert_eq!(
                rule_hits(
                    "arch.no-target-os-outside-platform.yml",
                    &format!("#[cfg({cfg})] fn gate() {{}}")
                ),
                1,
                "{cfg}",
            );
        }
        assert_eq!(
            rule_hits(
                "arch.no-target-os-outside-platform.yml",
                "#[cfg(feature = \"target_os\")] fn gate() {}"
            ),
            0,
        );
    }

    #[test]
    fn grouped_scan_rejects_conflicting_category_severities() {
        let (root, ctx, args) = grouped_fixture("fn value() -> u32 { 42 }", "warning");
        let rule = root.path().join(".config/ast-grep/context.yml");
        let source = fs::read_to_string(&rule).expect("rule");
        fs::write(
            rule,
            format!("{source}\n---\nid: scoped-context\nlanguage: Rust\nmetadata:\n  category: context\nmessage: domain value\nseverity: error\nrule:\n  kind: integer_literal\n  regex: '^42$'\n"),
        )
        .expect("scoped rule");
        let error = run_grouped(&args, &ctx).expect_err("category mismatch must fail");
        assert_eq!(
            error.to_string(),
            "inconsistent severity for ast-grep category context",
        );
    }

    #[test]
    fn grouped_scan_preserves_native_messages_with_different_captures() {
        let (root, ctx, mut args) = grouped_fixture("fn first() {} fn second() {}", "warning");
        fs::write(
            root.path().join(".config/ast-grep/context.yml"),
            "id: context\nlanguage: Rust\nmessage: 'Function $NAME'\nseverity: warning\nrule:\n  pattern: 'fn $NAME() {}'\n",
        )
        .expect("capture rule");
        for raw in [false, true] {
            args.raw = raw;
            args.strict = false;
            assert!(run_grouped(&args, &ctx).is_ok(), "raw: {raw}");
            args.strict = true;
            let error = run_grouped(&args, &ctx).expect_err("both warnings remain findings");
            assert_eq!(
                error
                    .downcast_ref::<crate::verdict::NotClean>()
                    .expect("lint verdict")
                    .findings,
                Some(2),
                "raw: {raw}",
            );
        }
    }

    fn module_root_hits(relative_path: &str, source: &str) -> usize {
        rule_hits_at("style.no-items-in-lib-or-mod-rs.yml", relative_path, source)
    }

    #[test]
    fn module_root_rule_reports_code_in_every_module_root() {
        let source = "mod child;\npub use child::Item;\n\nfn helper() {}\n";
        for path in [
            "crates/kithara-audio/src/lib.rs",
            "crates/kithara-audio/src/engine/mod.rs",
            "crates/kithara-audio/src/engine/tests/mod.rs",
            "crates/kithara-audio/tests/common/mod.rs",
            "tests/crates/core/src/lib.rs",
            "xtask/src/android/mod.rs",
        ] {
            assert_eq!(module_root_hits(path, source), 1, "{path}");
        }
    }

    #[test]
    fn module_root_rule_allows_declarations_and_reexports() {
        let root = "//! Engine.\n\nmod child;\n#[cfg(test)]\nmod tests;\n\npub use child::Item;\npub(crate) use child::{helper, other};\n";
        assert_eq!(
            module_root_hits("crates/kithara-audio/src/engine/mod.rs", root),
            0
        );

        let code = "fn helper() {}\n";
        assert_eq!(
            module_root_hits("crates/kithara-audio/src/engine/child.rs", code),
            0
        );
        assert_eq!(
            module_root_hits(
                "crates/kithara-devtools/tests/fixtures/workspace/crates/demo/src/lib.rs",
                code
            ),
            0
        );

        let carrier = "#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n";
        assert_eq!(
            module_root_hits("crates/kithara-ring/src/lib.rs", carrier),
            0
        );

        let nested_carriers = [
            "#[cfg(all(not(target_arch = \"wasm32\"), doctest))]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
            "#[cfg(all(doctest, feature = \"dsp\", not(target_os = \"ios\")))]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
            "#[doc = include_str!(\"../README.md\")]\n#[cfg(all(not(target_arch = \"wasm32\"), doctest))]\nmod readme {}\n",
        ];
        for nested in nested_carriers {
            assert_eq!(
                module_root_hits("crates/kithara-ring/src/lib.rs", nested),
                0,
                "{nested}"
            );
        }
    }

    #[test]
    fn module_root_rule_rejects_non_carrier_or_non_empty_inline_modules() {
        for source in [
            "mod empty {}\n",
            "#[cfg(test)]\nmod tests {}\n",
            "#[cfg(doctest)]\nmod empty {}\n",
            "#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
            "#[cfg(not(doctest))]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
            "#[cfg(any(test, doctest))]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
            "#[cfg(all(not(doctest), feature = \"foo\"))]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
            "#[cfg(all(any(test, doctest), feature = \"foo\"))]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
            "#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {\n    fn helper() {}\n}\n",
        ] {
            assert!(
                module_root_hits("crates/kithara-ring/src/lib.rs", source) > 0,
                "{source}"
            );
        }
    }

    #[test]
    fn style_and_idiom_rule_hit_counts() {
        const PATH: &str = "crates/kithara-audio/src/analysis/fixture.rs";
        assert_rule_hit_table(&[
            (
                "local_use_rule_only_reports_production_functions",
                "style.no-local-use-in-prod-functions.yml",
                PATH,
                r#"
fn production() {
    use std::fmt::Write;
}

#[cfg(test)]
mod tests {
    fn fixture() {
        use std::fmt::Write;
    }
}

#[kithara::test]
fn macro_test() {
    use std::fmt::Write;
}

#[cfg(test)]
fn cfg_test() {
    use std::fmt::Write;
}

#[cfg(target_arch = "wasm32")]
fn target_function() {
    use std::fmt::Write;
}
"#,
                2,
            ),
            (
                "rustfmt_skip_rule_reports_every_attribute_form",
                "style.no-rustfmt-skip.yml",
                PATH,
                r#"
#[rustfmt::skip]
fn outer() {}

#[cfg_attr(feature = "x", rustfmt::skip)]
fn conditional() {}

mod inner {
    #![rustfmt::skip]
}

#[allow(dead_code)]
fn formatted() {}
"#,
                3,
            ),
            (
                "glob_import_rule_allows_reexports_inline_super_preludes_and_function_bodies",
                "style.no-glob-import.yml",
                PATH,
                r#"
use crate::state::*;
use crate::{geometry::*, settings};
pub use kithara_audio::*;
pub(crate) use crate::types::*;
use bevy::prelude::*;

mod inline {
    use super::*;
}

fn classify(mode: Mode) {
    use Mode::*;
}
"#,
                2,
            ),
            (
                "prelude_rule_reports_inline_and_file_modules",
                "style.no-prelude-module.yml",
                PATH,
                r#"
pub mod prelude {
    pub use crate::Player;
}

mod prelude;

mod preludes {}
"#,
                2,
            ),
            (
                "getter_rule_skips_lookups_and_trait_implementations",
                "style.no-get-prefix-getter.yml",
                PATH,
                r#"
impl Ewma {
    fn get_estimate(&self) -> f64 { 0.0 }
    fn get_buffer(&mut self) -> &mut Vec<u8> { &mut self.buffer }
    fn get_raw_key(&self, url: &Url) -> Key { todo!() }
    fn estimate(&self) -> f64 { 0.0 }
}

trait Source {
    fn get_len(&self) -> usize;
}

impl CredentialApi for Secret {
    fn get_secret(&self) -> Vec<u8> { Vec::new() }
}

fn get_free(value: &Ewma) -> f64 { 0.0 }
"#,
                3,
            ),
        ]);
    }

    #[test]
    fn style_and_idiom_rule_hit_counts_part2() {
        const PATH: &str = "crates/kithara-audio/src/analysis/fixture.rs";
        assert_rule_hit_table(&[
            (
                "lifetime_rule_reports_type_level_single_letters_only",
                "style.descriptive-type-lifetimes.yml",
                PATH,
                r#"
struct Reader<'a> { buf: &'a [u8] }
enum Token<'src> { Word(&'src str) }
trait Visit<'a> {}
type Slice<'a> = &'a [u8];
struct Borrowed<'_x>;

impl<'a> Reader<'a> {
    fn peek<'b>(&'b self) -> &'b [u8] { self.buf }
}

fn split<'a>(text: &'a str) -> &'a str { text }
"#,
                3,
            ),
            (
                "try_new_rule_reports_fallible_new_only",
                "style.prefer-try-new.yml",
                PATH,
                r#"
impl File {
    pub fn new(path: &Path) -> Result<Self> { todo!() }
    fn new_io() -> io::Result<Self> { todo!() }
    pub fn new_unchecked() -> Self { todo!() }
}

impl Config {
    pub fn new() -> Self { Self }
    pub fn try_new() -> Result<Self, Error> { Ok(Self) }
}
"#,
                1,
            ),
            (
                "for_header_rule_reports_closures_in_the_iterated_expression",
                "style.no-closure-in-for-header.yml",
                PATH,
                r#"
fn walk(items: &[Item]) {
    for item in items.iter().filter(|item| item.ok) {}
    let ready = items.iter().filter(|item| item.ok);
    for item in ready {}
    for item in items {}
}
"#,
                1,
            ),
            (
                "named_fields_rule_counts_positional_fields_not_commas",
                "style.prefer-named-fields.yml",
                PATH,
                r#"
struct Span(u64, u64);
struct Pair(#[serde(rename = "a")] u64, u32);
struct Id(u64);
pub(crate) struct Wrapper(pub(crate) Vec<(u8, u8)>);
struct Named { start: u64, end: u64 }
"#,
                2,
            ),
            (
                "bool_param_rule_reports_public_functions_except_setters",
                "style.prefer-enum-over-bool-param.yml",
                PATH,
                r#"
pub fn open(path: &Path, create: bool) {}
pub fn set_enabled(&mut self, enabled: bool) {}
pub(crate) fn internal(flag: bool) {}
fn private(flag: bool) {}
pub fn by_mode(mode: Mode) {}
"#,
                1,
            ),
            (
                "turbofish_rule_reports_untyped_lets_for_inferable_conversions",
                "style.prefer-typed-let-over-turbofish.yml",
                PATH,
                r#"
fn load(rows: &[Row], text: &str) -> Result<(), Error> {
    let ids = rows.iter().map(id).collect::<Vec<_>>();
    let count = text.parse::<u32>()?;
    let typed: Vec<_> = rows.iter().map(id).collect();
    let sized = mem::size_of::<u64>();
    let first = rows.iter().map(id).collect::<Vec<_>>().len();
    Ok(())
}
"#,
                2,
            ),
            (
                "non_exhaustive_rule_reports_open_public_enums_and_named_structs",
                "style.prefer-non-exhaustive-pub-type.yml",
                PATH,
                r#"
pub enum Mode { A, B }

/// Settled.
#[derive(Debug)]
#[non_exhaustive]
pub enum Settled { A }

pub(crate) enum Internal { A }
pub struct Config { pub rate: u32 }
pub struct Newtype(u32);
"#,
                2,
            ),
        ]);
    }

    #[test]
    fn style_and_idiom_rule_hit_counts_part3() {
        const PATH: &str = "crates/kithara-audio/src/analysis/fixture.rs";
        assert_rule_hit_table(&[
            (
                "inline_qualified_path_rule_only_reports_production_functions",
                "style.no-inline-qualified-paths.yml",
                PATH,
                r#"
fn production() {
    let _ = std::io::ErrorKind::NotFound;
}

#[cfg(test)]
mod tests {
    fn fixture() {
        let _ = std::io::ErrorKind::NotFound;
    }
}

#[kithara::test]
fn macro_test() {
    let _ = std::io::ErrorKind::NotFound;
}

#[cfg(test)]
fn cfg_test() {
    let _ = std::io::ErrorKind::NotFound;
}
"#,
                1,
            ),
            (
                "default_rule_ignores_types_that_already_implement_default",
                "style.prefer-default-derive.yml",
                PATH,
                r#"
struct Existing;

impl Existing {
    fn new() -> Self {
        Self::default()
    }
}

impl Default for Existing {
    fn default() -> Self {
        Self
    }
}

struct Missing;

impl Missing {
    fn new() -> Self {
        Self
    }
}

#[derive(Default)]
struct Derived;

impl Derived {
    fn new() -> Self {
        Self::default()
    }
}
"#,
                1,
            ),
            (
                "conversion_rule_only_reports_owned_direct_conversions",
                "idioms.match-self-conversion.yml",
                PATH,
                r#"
enum Input {
    One,
}

enum Output {
    One,
}

impl Input {
    fn convert(self) -> Output {
        match self {
            Self::One => Output::One,
        }
    }

    fn inspect(&self) -> Output {
        match self {
            Self::One => Output::One,
        }
    }

    fn resolve(self) -> Option<Output> {
        match self {
            Self::One => Some(Output::One),
        }
    }
}
"#,
                1,
            ),
        ]);
    }

    #[test]
    fn style_scan_accepts_consumers_requiring_type_information() {
        let source = r#"
fn parallel(items: &[Item]) {
    items.par_iter().for_each(work);
    let jobs = items.par_iter();
    jobs.for_each(work);
}

fn custom(queue: JobQueue) {
    queue.for_each(work);
}

async fn drain(stream: Stream) {
    stream.for_each(work).await;
}

fn fallible(items: &[Item]) -> Result<(), Error> {
    items.iter().try_for_each(check)
}
"#;

        let (root, ctx, args) = grouped_fixture(source, "error");
        fs::rename(
            root.path().join("crates/example/src/lib.rs"),
            root.path().join("crates/example/src/consumer.rs"),
        )
        .expect("consumer source");
        let rules = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.config/ast-grep");
        for entry in fs::read_dir(rules).expect("rule directory") {
            let entry = entry.expect("rule entry");
            if entry.file_name().to_string_lossy().starts_with("style.") {
                fs::copy(
                    entry.path(),
                    root.path().join(".config/ast-grep").join(entry.file_name()),
                )
                .expect("copy style rule");
            }
        }
        run_grouped(&args, &ctx).expect("type-dependent consumers remain valid");
    }

    #[test]
    fn string_rules_report_text_chains_and_literal_templates_only() {
        let source = r#"
fn compose(prefix: String, name: &str, a: u64, b: u64, host: &str) {
    let path = prefix + "/" + name;
    let sum = a + b + 1;
    let call = path + &label("x") + name;
    let page = "{host}/api".replace("{host}", host);
    let cleaned = name.replace("-", "_");
}
"#;

        assert_eq!(rule_hits("style.no-string-concat-chain.yml", source), 1);
        assert_eq!(rule_hits("style.no-literal-replace.yml", source), 1);
    }

    #[test]
    fn direct_time_rule_sees_foreign_clocks_inside_attributes() {
        for foreign in [
            "::std::time::Duration::from_millis(1)",
            "std::time::Duration::from_millis(1)",
            "::tokio::time::Duration::from_millis(1)",
            "web_time::Duration::from_millis(1)",
        ] {
            let source = format!("#[kithara::test(timeout({foreign}))]\nfn timed() {{}}");
            assert_rule_count("arch.no-direct-time.yml", &source, 1);
        }
        let source = "#[kithara::test(timeout(Duration::from_millis(1)))]\nfn scoped() {}\n\
            #[kithara::test(timeout(kithara_platform::time::Duration::from_millis(1)))]\n\
            fn platform() {}";
        assert_eq!(rule_hits("arch.no-direct-time.yml", source), 0);
    }

    #[test]
    fn restored_warning_rules_manifest_imperative_diagnostics_and_separator_policy() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.config/ast-grep");
        for (file, id) in [
            (
                "idioms.derive-setter-candidate.yml",
                "idioms.derive-setter-candidate",
            ),
            (
                "idioms.for-if-filter-shape.yml",
                "idioms.for-if-filter-shape",
            ),
            ("style.bool-naming.yml", "style.bool-naming"),
            (
                "style.descriptive-type-lifetimes.yml",
                "style.descriptive-type-lifetimes",
            ),
            ("style.narrow-pub-inputs.yml", "style.narrow-pub-inputs"),
            (
                "style.no-closure-in-for-header.yml",
                "style.no-closure-in-for-header",
            ),
            ("style.no-magic-numbers.yml", "style.no-magic-numbers"),
            (
                "style.no-stale-file-header-doc.yml",
                "style.no-stale-file-header-doc",
            ),
            ("style.no-trivial-method.yml", "style.no-trivial-method"),
            (
                "style.no-vague-type-suffix.yml",
                "style.no-vague-type-suffix",
            ),
            ("style.prefer-any-is-none.yml", "style.prefer-any-is-none"),
            ("style.prefer-any-is-some.yml", "style.prefer-any-is-some"),
            (
                "style.prefer-enum-over-bool-param.yml",
                "style.prefer-enum-over-bool-param",
            ),
            ("style.prefer-named-fields.yml", "style.prefer-named-fields"),
            (
                "style.prefer-non-exhaustive-pub-type.yml",
                "style.prefer-non-exhaustive-pub-type",
            ),
            ("style.prefer-try-new.yml", "style.prefer-try-new"),
            (
                "style.prefer-typed-let-over-turbofish.yml",
                "style.prefer-typed-let-over-turbofish",
            ),
            (
                "style.pub-primitive-spread.yml",
                "style.pub-primitive-spread",
            ),
        ] {
            let path = root.join(file);
            assert!(path.exists(), "{file}");
            let text = fs::read_to_string(&path).expect(file);
            assert!(
                text.lines().any(|line| line.trim() == format!("id: {id}")),
                "{file} id mismatch"
            );
            assert!(
                text.lines().any(|line| line.trim() == "severity: warning"),
                "{file} must remain warning-level"
            );
        }

        assert_eq!(
            rule_hits(
                "idioms.for-if-filter-shape.yml",
                "fn walk(xs: &[Item]) { for x in xs { if x.ready { handle(x); } } }\n",
            ),
            1,
        );
        assert_eq!(
            rule_hits(
                "idioms.derive-setter-candidate.yml",
                "struct Widget { flag: bool }\nimpl Widget { fn set_flag(&mut self, v: bool) { self.flag = v; } }\n",
            ),
            1,
        );

        let separator = fs::read_to_string(root.join("style.no-separator-comments-rs.yml"))
            .expect("separator rule");
        assert!(separator.contains("severity: error"));
        assert!(separator.lines().any(|line| line.trim() == "fix: \"\""));
        assert!(!separator.contains("plain //"));
        assert_eq!(
            rule_hits(
                "style.no-separator-comments-rs.yml",
                "fn f() {\n    // ----\n}\n",
            ),
            1
        );
        let expect_rule =
            fs::read_to_string(root.join("style.prefer-expect.yml")).expect("expect rule");
        assert!(
            expect_rule
                .lines()
                .all(|line| !line.trim_start().starts_with("fix:")),
            "prefer-expect must not rewrite panic payloads"
        );
    }

    #[test]
    fn magic_number_and_const_rule_hit_counts() {
        const PATH: &str = "crates/kithara-audio/src/analysis/fixture.rs";
        assert_rule_hit_table(&[
            (
                "magic_number_rule_accepts_self_explanatory_math",
                "style.no-magic-numbers.yml",
                PATH,
                r#"
fn math(value: usize, width: f32, values: &[f32]) {
    let _ = value / 2;
    let _ = value * 2;
    let _ = 2 * value;
    let _ = value % 2;
    let _ = width / 2.0;
    let _ = width * 2.0;
    let _ = 2.0 * width;
    let _ = width.rem_euclid(2.0);
    let _ = width.powi(2);
    let _ = values.windows(2);
    let _ = value / 3;
    let _ = value * 3;
    let _ = 3 * value;
    let _ = value / 4;
    let _ = value * 4;
    let _ = 4 * value;
    let _ = width / 3.0;
    let _ = width * 3.0;
    let _ = 3.0 * width;
    let _ = width / 4.0;
    let _ = width * 4.0;
    let _ = 4.0 * width;
    let _ = width + 0.5;
    let _ = 0.5 + width;
    let _ = width - 0.5;
    let _ = width * 0.5;
    let _ = 0.5 * width;
    let _: [u8; 4] = u32::to_be_bytes(0);
    let _ = u32::from_be_bytes([0, 1, 2, 3]);
    let _ = u32::from_le_bytes([0, 1, 2, 3]);
}
"#,
                0,
            ),
            (
                "magic_number_rule_keeps_domain_values_visible",
                "style.no-magic-numbers.yml",
                PATH,
                r#"
fn domain(value: usize, bytes: &[u8]) {
    let _ = value + 2;
    let _ = bytes[2];
    let _ = Duration::from_secs(2);
    let _ = match value { 2 => true, _ => false };
    let _ = Status { code: 2.0 };
}
"#,
                5,
            ),
            (
                "prefer_expect_rule_preserves_formatted_panics",
                "style.prefer-expect.yml",
                PATH,
                r#"
fn values(plain: Option<u8>, captured: Option<u8>, key: &str) {
    let _ = plain.unwrap_or_else(|| panic!("missing value"));
    let _ = captured.unwrap_or_else(|| panic!("missing {key}"));
}
"#,
                1,
            ),
            (
                "impl_only_consts_rule_rejects_a_type_used_as_a_constant_namespace",
                "style.no-impl-only-consts.yml",
                PATH,
                r#"
struct Consts;

impl Consts {
    const FIRST: u32 = 1;
    const SECOND: u32 = 2;
    const THIRD: u32 = 3;
}

pub(crate) enum Limits {}

impl Limits {
    pub(crate) const LOW: u32 = 1;
    pub(crate) const MID: u32 = 2;
    pub(crate) const HIGH: u32 = 3;
}
"#,
                2,
            ),
        ]);
    }

    #[test]
    fn magic_number_and_const_rule_hit_counts_part2() {
        const PATH: &str = "crates/kithara-audio/src/analysis/fixture.rs";
        assert_rule_hit_table(&[
            (
                "impl_only_consts_rule_keeps_constant_modules_and_real_types",
                "style.no-impl-only-consts.yml",
                PATH,
                r#"
mod consts {
    pub(super) const FIRST: u32 = 1;
    pub(super) const SECOND: u32 = 2;
    pub(super) const THIRD: u32 = 3;
}

struct Band {
    gain: f32,
}

impl Band {
    const LOW: u32 = 1;
    const MID: u32 = 2;
    const HIGH: u32 = 3;
}

enum Mode {
    Fast,
    Slow,
}

impl Mode {
    const FIRST: u32 = 1;
    const SECOND: u32 = 2;
    const THIRD: u32 = 3;
}

struct Widget;

impl Widget {
    const FIRST: u32 = 1;
    const SECOND: u32 = 2;
    const THIRD: u32 = 3;
}

impl Clone for Widget {
    fn clone(&self) -> Self {
        Self
    }
}
"#,
                0,
            ),
            (
                "module_consts_rule_rejects_private_constants_outside_a_consts_module",
                "style.module-consts-in-crate-consts.yml",
                PATH,
                r#"
const LOOSE: u32 = 1;
pub(crate) const SHARED: u32 = 2;

mod nested {
    pub(super) const INNER: u32 = 3;
}
"#,
                3,
            ),
            (
                "module_consts_rule_keeps_consts_modules_public_api_and_scoped_constants",
                "style.module-consts-in-crate-consts.yml",
                PATH,
                r#"
pub const EXPORTED: u32 = 1;
const _: () = ();

mod consts {
    pub(super) const GATED: u32 = 2;
}

struct Band;

impl Band {
    const LOW: u32 = 3;
}

fn local() -> u32 {
    const STEP: u32 = 4;
    STEP
}
"#,
                0,
            ),
            (
                "module_consts_rule_skips_the_crate_consts_file",
                "style.module-consts-in-crate-consts.yml",
                "crates/kithara-audio/src/consts.rs",
                "pub(crate) const SHARED: u32 = 1;\n",
                0,
            ),
        ]);
    }

    #[test]
    fn a_reported_hit_names_the_line_an_editor_calls_it() {
        let stdout = r#"{"file":"crates/kithara-ui/src/capture/set.rs","message":"m","ruleId":"perf.prefer-primitive-pool","severity":"error","range":{"byteOffset":{"start":300},"start":{"line":29,"column":4}}}"#;
        let mut by_rule = BTreeMap::new();
        parse_into(stdout, &mut by_rule).expect("valid diagnostic");
        let hit = &by_rule["perf.prefer-primitive-pool"].hits[0];
        assert_eq!(
            hit.line, 30,
            "ast-grep counts lines from zero, a reader from one"
        );
        assert_eq!(
            hit.column, 5,
            "ast-grep counts columns from zero, a reader from one"
        );
    }

    #[test]
    fn component_pool_rule_rejects_non_owner_region_construction() {
        let source = r#"
#[derive(kithara_bufpool::Pool)]
pub struct LocalPools {
    bytes: PoolSlot<u8>,
    samples: PoolSlot<f32>,
    commands: PoolSlot<VecKey<DrawCmd, 1>>,
    text: PoolSlot<StringKey<1>>,
}

impl HasPool<u8> for HandWrittenPools {
    fn __slot(&self) -> &PoolSlot<u8> { todo!() }
}

impl<T: Copy> kithara_bufpool::HasPool<f32> for GenericPools<T> {
    fn __slot(&self) -> &PoolSlot<f32> { todo!() }
}

fn component(overall_budget: OverallBudget) {
    let direct = PoolRegion::__build(OverallBudget(64), |_| Ok(()));
    let typed = PoolRegion::<LocalPools>::__build(OverallBudget(64), |_| Ok(()));
    let qualified = kithara_bufpool::PoolRegion::__build(OverallBudget(64), |_| Ok(()));
    let local = LocalPools::builder(OverallBudget(64));
    let arbitrary_schema = BufferSchema::builder(kithara_bufpool::OverallBudget(64));
    let imported = crate::pools::AppPools::builder(overall_budget);
    let ffi = kithara_ffi::pools::FfiPools::builder(overall_budget);
}

#[cfg(test)]
mod tests {
    fn fixture() {
        let pools = TestPools::builder(OverallBudget(64));
        let region = PoolRegion::__build(OverallBudget(64), |_| Ok(()));
    }
}
"#;

        assert_eq!(
            rule_hits("perf.no-component-pool-construction.yml", source),
            6
        );
        assert_eq!(manual_pool_registration_hits(source), 2);
    }

    #[test]
    fn local_test_pool_rule_requires_the_shared_schema() {
        let source = r#"
#[derive(Pool)]
pub(crate) struct TestPools {
    bytes: PoolSlot<u8>,
    samples: PoolSlot<f32>,
}

mod qualified {
    #[derive(Debug, kithara_bufpool::Pool)]
    pub struct TestPools { bytes: kithara_bufpool::PoolSlot<u8> }
}

mod renamed {
    #[derive(Schema)]
    struct TestPools { samples: PoolSlot<f32> }
}

#[derive(Pool)]
pub struct InlineTestPools { bytes: PoolSlot<u8> }

#[derive(Debug)]
struct TestPools;

mod test_pools;

fn local_region() {
    let pools = TestPools::region(overall, bytes, samples);
}
"#;

        assert_eq!(local_test_pool_hits(source), 5);
        for owner in [
            "crates/kithara-bufpool/src/testing.rs",
            "crates/kithara-test-utils/src/bufpool.rs",
        ] {
            assert_eq!(
                rule_hits_at("perf.no-local-test-pools.yml", owner, source),
                0,
                "shared test pool owner {owner}"
            );
        }
    }

    #[test]
    fn component_pool_rule_allows_only_exact_owner_modules() {
        let source = r#"
#[derive(Pool)]
pub struct AppPools { bytes: PoolSlot<u8> }

impl HasPool<u8> for HandWrittenPools {
    fn __slot(&self) -> &PoolSlot<u8> { todo!() }
}

fn build(overall_budget: OverallBudget) {
    let direct = PoolRegion::__build(overall_budget, |_| Ok(()));
    let generated = AppPools::builder(OverallBudget(1024));
}
"#;

        for owner in [
            "crates/kithara-analyze/src/pools.rs",
            "crates/kithara-app/src/pools.rs",
            "crates/kithara-ffi/src/pools.rs",
            "crates/kithara-ui-draw/src/draw/pool/buffers.rs",
        ] {
            assert_eq!(
                rule_hits_at("perf.no-component-pool-construction.yml", owner, source),
                0,
                "composition owner {owner}"
            );
            assert_eq!(
                rule_hits_at("perf.no-manual-pool-registration.yml", owner, source),
                1,
                "manual registration at {owner}"
            );
        }
        for non_owner in [
            "crates/kithara-app/src/app.rs",
            "crates/kithara-ffi/src/player.rs",
        ] {
            assert_eq!(
                rule_hits_at("perf.no-component-pool-construction.yml", non_owner, source),
                3,
                "non-owner module {non_owner}"
            );
            assert_eq!(
                rule_hits_at("perf.no-manual-pool-registration.yml", non_owner, source),
                1,
                "manual registration at {non_owner}"
            );
        }
    }

    #[test]
    fn component_pool_rule_matches_the_callee_not_the_whole_call_text() {
        // The derive crate emits `PoolRegion::__build` inside `quote!`, so the
        // enclosing `Ok(quote! { ... })` call's text contains `::__build(`.
        // Matching on the whole call text flags that template as construction;
        // matching the callee alone does not, while a real `__build` call nested
        // in another real call is still rejected exactly once.
        let quoted = r#"
fn expand() -> ::proc_macro2::TokenStream {
    ::core::result::Result::Ok(::quote::quote! {
        ::kithara_bufpool::PoolRegion::__build(overall_budget, |context| {
            ::core::result::Result::Ok(Self { bytes: context.slot::<u8>(bytes)? })
        })
    })
}
"#;

        for path in [
            "crates/kithara-derive/src/pool.rs",
            "crates/kithara-app/src/fixture.rs",
        ] {
            assert_eq!(
                rule_hits_at("perf.no-component-pool-construction.yml", path, quoted),
                0,
                "quoted construction at {path}"
            );
        }

        let real = r#"
fn component(overall_budget: OverallBudget) {
    let direct = PoolRegion::__build(overall_budget, |_| Ok(()));
    let nested = Ok(PoolRegion::<LocalPools>::__build(overall_budget, |_| Ok(())));
    let hidden = crate::RoundPools::__build_region(overall_budget, config);
}
"#;
        for path in [
            "crates/kithara-derive/src/pool.rs",
            "crates/kithara-app/src/fixture.rs",
        ] {
            assert_eq!(
                rule_hits_at("perf.no-component-pool-construction.yml", path, real),
                3,
                "direct and nested construction still rejected at {path}"
            );
        }
    }

    #[test]
    fn primitive_pool_rule_allows_typed_non_primitive_collections() {
        // A typed let over a non-primitive element (the derive's own style) is
        // allowed; the primitive and inferred `Vec<_>` forms stay rejected.
        let source = r#"
struct Ident;
struct Type;
struct GenericArgument;

fn collect_slots(fields: &[Ident], keys: &[Type], args: &[GenericArgument], values: &[f32]) {
    let fields_typed: Vec<&Ident> = fields.iter().collect();
    let keys_typed: Vec<&Type> = keys.iter().collect();
    let args_typed: Vec<&GenericArgument> = args.iter().collect();
    let pcm: Vec<f32> = values.iter().copied().collect();
    let inferred = values.iter().copied().collect::<Vec<_>>();
}
"#;

        for path in [
            "crates/kithara-derive/src/pool.rs",
            "crates/kithara-app/src/fixture.rs",
        ] {
            assert_eq!(
                rule_hits_at("perf.prefer-primitive-pool.yml", path, source),
                2,
                "typed collections allowed, primitive and inferred still rejected at {path}"
            );
        }
    }

    #[test]
    fn pool_rules_cover_product_crates_and_ignore_pool_infrastructure() {
        let primitive = "fn scratch() { let values: Vec<f32> = vec![0.0; 8]; }";
        let local = "fn component() { let pools = AppPools::builder(OverallBudget(1024)); }";
        let manual = r#"
impl Registered<u8> for HandWrittenPools {
    fn __slot(&self) -> &PoolSlot<u8> { todo!() }
}
"#;

        for path in [
            "crates/kithara-beat/src/fixture.rs",
            "crates/kithara-encode/src/fixture.rs",
        ] {
            assert_eq!(
                rule_hits_at("perf.prefer-primitive-pool.yml", path, primitive),
                1,
                "primitive allocation at {path}"
            );
            assert_eq!(
                rule_hits_at("perf.no-component-pool-construction.yml", path, local),
                1,
                "local pool at {path}"
            );
            assert_eq!(
                rule_hits_at("perf.no-manual-pool-registration.yml", path, manual),
                1,
                "manual registration at {path}"
            );
        }

        let infrastructure = "crates/kithara-bufpool/src/fixture.rs";
        assert_eq!(
            rule_hits_at("perf.prefer-primitive-pool.yml", infrastructure, primitive),
            0
        );
        assert_eq!(
            rule_hits_at(
                "perf.no-component-pool-construction.yml",
                infrastructure,
                local
            ),
            0
        );
        assert_eq!(
            rule_hits_at(
                "perf.no-manual-pool-registration.yml",
                infrastructure,
                manual
            ),
            0
        );
        assert_eq!(
            rule_hits_at(
                "perf.no-component-pool-construction.yml",
                "crates/kithara-play/src/session/testing.rs",
                local
            ),
            0
        );
        assert_eq!(
            rule_hits_at(
                "perf.prefer-primitive-pool.yml",
                "crates/kithara-host/src/session/testing.rs",
                primitive
            ),
            0
        );
        assert_eq!(
            rule_hits_at(
                "perf.no-manual-pool-registration.yml",
                "crates/kithara-play/src/session/testing.rs",
                manual
            ),
            0
        );

        for (rule, source) in [
            ("perf.prefer-primitive-pool.yml", primitive),
            ("perf.no-component-pool-construction.yml", local),
            ("perf.no-manual-pool-registration.yml", manual),
        ] {
            assert_eq!(
                rule_hits_at(rule, "crates/kithara-audio/src/testing.rs", source),
                1,
                "only the two explicit test facades may be ignored by {rule}"
            );
        }
    }

    #[test]
    fn pool_rules_allow_test_items_and_reject_wasm_construction() {
        let source = r#"
#[cfg(test)]
impl Fixture {
    fn pool() {
        let pools = TestPools::builder(OverallBudget(1024));
        let region = PoolRegion::__build(OverallBudget(1024), |_| Ok(()));
        let values: Vec<f32> = vec![0.0; 8];
    }
}

#[cfg(test)]
impl HasPool<u8> for Fixture {
    fn __slot(&self) -> &PoolSlot<u8> { todo!() }
}

#[cfg(test)]
#[derive(Pool)]
pub struct InlineTestPools { bytes: PoolSlot<u8> }

#[cfg(all(feature = "usdt", test))]
impl HasPool<f32> for AllCfgFixture {
    fn __slot(&self) -> &PoolSlot<f32> { todo!() }
}

#[cfg(all(feature = "usdt", test))]
#[derive(Pool)]
pub struct AllCfgPools { samples: PoolSlot<f32> }

#[cfg(test)]
fn fixture() {
    let pools = TestPools::builder(OverallBudget(1024));
    let region = PoolRegion::__build(OverallBudget(1024), |_| Ok(()));
    let values: Vec<f32> = vec![0.0; 8];
}

#[cfg(all(feature = "usdt", test))]
fn all_cfg_fixture() {
    let region = PoolRegion::__build(OverallBudget(1024), |_| Ok(()));
}

#[kithara::test]
async fn attributed_fixture() {
    let region = PoolRegion::__build(OverallBudget(1024), |_| Ok(()));
}

#[wasm_bindgen(start)]
fn setup() {
    let pools = FfiPools::builder(OverallBudget(1024));
    let region = PoolRegion::__build(OverallBudget(1024), |_| Ok(()));
    let values: Vec<f32> = vec![0.0; 8];
}
"#;

        assert_eq!(
            rule_hits("perf.no-component-pool-construction.yml", source),
            2
        );
        assert_eq!(manual_pool_registration_hits(source), 0);
        assert_eq!(primitive_pool_hits(source), 1);
    }

    #[test]
    fn pool_rule_hit_counts() {
        const PATH: &str = "crates/kithara-audio/src/analysis/fixture.rs";
        assert_rule_hit_table(&[
            (
                "component_pool_rule_covers_derive_spellings_aliases_and_hidden_constructor",
                "perf.no-component-pool-construction.yml",
                PATH,
                r#"
use kithara_bufpool::{Pool as Schema, PoolRegion as Region};
use kithara_derive::Pool as Derived;

#[derive(Clone, kithara_derive::Pool, Debug)]
pub struct ListedPools { bytes: PoolSlot<u8> }

/// Documented schema.
#[derive(Pool)]
#[doc(hidden)]
pub struct AttributedPools { samples: PoolSlot<f32> }

#[derive(Schema)]
pub struct RenamedPools { bytes: kithara_bufpool::PoolSlot<u8> }

#[derive(Debug, PoolConfigDefaults)]
pub struct PoolSettings { config: PoolConfig, pool: Pool }

fn component() {
    let direct = Region::__build(OverallBudget(64), |_| Ok(()));
    let hidden = crate::RoundPools::__build_region(
        OverallBudget(64),
        PoolConfig::builder().max_buffers(8).build(),
    );
    let aliased = AliasedPools::builder(OverallBudget(64));
}
"#,
                7,
            ),
            (
                "primitive_pool_rule_covers_vec_allocation_forms",
                "perf.prefer-primitive-pool.yml",
                PATH,
                r#"
fn scratch(values: &[f64], count: usize) {
    let bytes = Vec::<u8>::with_capacity(count);
    let pcm: Vec<f32> = values.iter().map(|&value| value as f32).collect();
    let inferred_bytes = vec![0_u8; count];
    let collected: Vec<f64> = values.iter().copied().collect();
    let copied: Vec<i16> = [1_i16, 2].to_vec();
    let repeated: Vec<bool> = [true].repeat(count);
    let macro_buffer: Vec<char> = vec!['x'; count];
    let empty = Vec::<u64>::new();
    let reserved = Vec::<usize>::with_capacity(count);
    let converted = Vec::<u32>::from([1_u32, 2]);
}

fn inferred(values: &[f64]) -> Vec<f64> {
    values.iter().copied().collect::<Vec<_>>()
}
"#,
                11,
            ),
            (
                "primitive_pool_rule_rejects_inferred_vec_returns",
                "perf.prefer-primitive-pool.yml",
                PATH,
                r#"
fn vector(values: &[f32]) -> Vec<f32> {
    values.iter().copied().collect()
}
"#,
                1,
            ),
            (
                "primitive_pool_rule_rejects_empty_vectors_that_can_grow",
                "perf.prefer-primitive-pool.yml",
                PATH,
                r#"
fn scratch(bytes: &[u8], count: usize) {
    let mut copied: Vec<u8> = Vec::new();
    copied.extend_from_slice(bytes);

    let mut pcm = Vec::<f32>::new();
    pcm.push(0.0);

    let mut inferred = Vec::new();
    inferred.push(0_u16);

    let mut ids: Vec<u64> = Vec::default();
    ids.reserve(count);

    let mut flags: Vec<bool> = Default::default();
    flags.resize(count, false);
}

fn samples(sample: f32) {
    let mut copied = Vec::new();
    copied.push(sample);
}
"#,
                6,
            ),
            (
                "primitive_pool_rule_rejects_all_inferred_growth_forms",
                "perf.prefer-primitive-pool.yml",
                PATH,
                r#"
struct Item;

fn owner(items: &[Item], count: usize) {
    let mut pushed = Vec::new();
    pushed.push(Item);

    let mut resized = Vec::default();
    resized.resize(count, Item);

    let mut extended = Default::default();
    extended.extend(items.iter());

    let mut copied = Vec::with_capacity(count);
    copied.extend_from_slice(items);

    let mut reserved = Vec::new();
    reserved.reserve(count);

    let mut reserved_exact = Vec::new();
    reserved_exact.reserve_exact(count);
}
"#,
                6,
            ),
        ]);
    }

    #[test]
    fn pool_rule_hit_counts_part2() {
        const PATH: &str = "crates/kithara-audio/src/analysis/fixture.rs";
        assert_rule_hit_table(&[
            (
                "primitive_pool_rule_requires_explicit_non_primitive_collection_types",
                "perf.prefer-primitive-pool.yml",
                PATH,
                r#"
struct Item;

fn owner(count: usize) {
    let mut values: Vec<Item> = Vec::with_capacity(count);
    values.push(Item);
    let explicit = std::iter::repeat_with(|| Item)
        .take(count)
        .collect::<Vec<Item>>();
    let inferred = std::iter::repeat_with(|| Item).take(count).collect::<Vec<_>>();
}
"#,
                1,
            ),
            (
                "primitive_pool_rule_allows_documented_durable_output",
                "perf.prefer-primitive-pool.yml",
                PATH,
                r#"
struct EncodedAccessUnit {
    bytes: Vec<u8>,
}

fn access_unit(output: &[u8]) -> EncodedAccessUnit {
    EncodedAccessUnit {
        bytes: output.to_vec(),
    }
}
"#,
                0,
            ),
            (
                "primitive_pool_rule_rejects_owned_result_and_field_construction",
                "perf.prefer-primitive-pool.yml",
                PATH,
                r#"
struct Owner {
    values: Vec<f64>,
}

fn field(count: usize) -> Owner {
    Owner {
        values: vec![0.0; count],
    }
}

fn local(count: usize) -> Vec<u8> {
    let mut values = vec![0_u8; count];
    values.fill(1);
    return values;
}

fn tuple(count: usize) -> Result<(usize, Vec<u8>), ()> {
    let mut values = vec![0_u8; count];
    values.fill(1);
    return Ok((count, values));
}

fn replace(owner: &mut Owner, count: usize) {
    owner.values = vec![0.0; count];
}
"#,
                4,
            ),
            (
                "primitive_pool_rule_preserves_legacy_byte_and_pcm_coverage",
                "perf.prefer-primitive-pool.yml",
                PATH,
                r#"
fn legacy(count: usize) {
    let _ = vec![0u8; count];
    let _ = vec![0_u8; count];
    let _ = vec![0; count];
    let _ = Vec::<u8>::with_capacity(count);
    let _ = Vec::<u8>::new();
    let _ = vec![0.0f32; count];
    let _ = vec![0_f32; count];
    let _ = vec![0.0_f32; count];
    let _ = vec![0.0; count];
    let _ = Vec::<f32>::with_capacity(count);
    let _ = Vec::<f32>::new();
}
"#,
                11,
            ),
            (
                "primitive_pool_rule_ignores_inline_tests",
                "perf.prefer-primitive-pool.yml",
                PATH,
                r#"
fn production(values: &[f64]) {
    let scratch: Vec<f64> = values.to_vec();
}

#[cfg(test)]
mod tests {
    fn fixture(values: &[f64]) {
        let owned: Vec<f64> = values.to_vec();
    }
}
"#,
                1,
            ),
        ]);
    }
}
