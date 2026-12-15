use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io::Cursor,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail};
use cargo_metadata::{
    Message,
    diagnostic::{Applicability, Diagnostic, DiagnosticLevel},
};
use clap::Args;

use crate::{
    Ctx,
    common::report::{autofix_note, print_autofix, print_check_block},
    util::ensure_clean_tree,
};

#[derive(Debug, Args)]
pub struct AuditClippyArgs {
    /// Optional cargo scope arguments passed before the clippy options.
    #[arg(
        value_name = "SCOPE",
        num_args = 0..,
        allow_hyphen_values = true,
        trailing_var_arg = true
    )]
    pub paths: Vec<String>,
    /// Skip the dirty-tree guard before applying fixes.
    #[arg(long = "allow-dirty")]
    pub allow_dirty: bool,
    /// Apply every machine-applicable suggestion emitted by the configured
    /// advisory lints, then rerun the grouped report over the same scope.
    #[arg(long)]
    pub fix: bool,
    /// Print cargo's JSON message stream instead of the grouped report.
    #[arg(long)]
    pub raw: bool,
}

pub(crate) fn run(args: &AuditClippyArgs, ctx: &Ctx) -> Result<()> {
    if args.fix {
        ensure_clean_tree(&ctx.root, args.allow_dirty, "audit-clippy")?;
    }
    let fix = args.fix.then(|| clippy_command(args, ctx, true));
    let report = clippy_command(args, ctx, false);
    run_clippy_passes(fix, report, args.raw)
}

fn run_clippy_passes(mut fix: Option<Command>, mut report: Command, raw: bool) -> Result<()> {
    if let Some(cmd) = fix.as_mut() {
        let status = cmd.status().context("run cargo clippy audit fix")?;
        if !status.success() {
            bail!(
                "cargo clippy audit fix failed (exit code {:?})",
                status.code()
            );
        }
    }

    report.stdout(Stdio::piped());
    report.stderr(Stdio::inherit());

    let output = report.output().context("run cargo clippy audit sweep")?;
    if raw {
        print!("{}", String::from_utf8_lossy(&output.stdout));
    } else {
        let diagnostics = parse_diagnostics(&output.stdout)?;
        print_grouped(&diagnostics.advisory);
        for error in &diagnostics.errors {
            eprint!("{error}");
        }
    }
    if !output.status.success() {
        bail!(
            "cargo clippy audit sweep failed (exit code {:?})",
            output.status.code()
        );
    }
    Ok(())
}

/// The report pass keeps going past a target that fails to build, so one sweep
/// names every broken target instead of only the first few cargo scheduled.
fn clippy_command(args: &AuditClippyArgs, ctx: &Ctx, fix: bool) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.arg("clippy");
    if fix {
        cmd.arg("--fix");
    }
    if !has_explicit_package_selector(&args.paths) {
        cmd.arg("--workspace");
    }
    if !fix {
        cmd.arg("--message-format=json");
    }
    cmd.arg("--all-targets");
    if !fix {
        cmd.arg("--keep-going");
    }
    if fix && args.allow_dirty {
        cmd.arg("--allow-dirty").arg("--allow-staged");
    }
    cmd.args(&args.paths).arg("--");
    for lint in &ctx.config.audit_clippy.lints {
        cmd.arg("--force-warn").arg(format!("clippy::{lint}"));
    }
    cmd.env("CARGO_INCREMENTAL", "0")
        .env("CARGO_TARGET_DIR", ctx.root.join("target-audit-clippy"));
    cmd
}

fn has_explicit_package_selector(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-p" | "--package" | "--manifest-path" | "--workspace" | "--all"
        ) || arg
            .strip_prefix("-p")
            .is_some_and(|value| !value.is_empty())
            || arg.starts_with("--package=")
            || arg.starts_with("--manifest-path=")
    })
}

fn parse_diagnostics(stdout: &[u8]) -> Result<Diagnostics> {
    let mut diagnostics = Diagnostics::default();
    for message in Message::parse_stream(Cursor::new(stdout)) {
        match message.context("read cargo clippy JSON stream")? {
            Message::CompilerMessage(message) => diagnostics.record(message.message),
            Message::TextLine(line) if !line.trim().is_empty() => {
                bail!("non-JSON output from cargo clippy: {line}");
            }
            _ => {}
        }
    }
    Ok(diagnostics)
}

/// One sweep's compiler output: advisory clippy hits grouped by lint, and the
/// errors that stopped a target from building. An error is never advisory,
/// even under a `clippy::` code, because the target it hit was not audited.
#[derive(Default)]
struct Diagnostics {
    advisory: BTreeMap<String, RuleGroup>,
    errors: Vec<String>,
}

impl Diagnostics {
    fn record(&mut self, diagnostic: Diagnostic) {
        let autofix = has_machine_applicable_fix(&diagnostic);
        if diagnostic.level == DiagnosticLevel::Error {
            let mut rendered = diagnostic.rendered.unwrap_or(diagnostic.message);
            if autofix {
                let _ = writeln!(
                    rendered,
                    "\n{}",
                    autofix_note("just lint audit-clippy --fix")
                );
            }
            self.errors.push(rendered);
            return;
        }
        let Some(code) = diagnostic.code.map(|code| code.code) else {
            return;
        };
        if !code.starts_with("clippy::") {
            return;
        }
        let group = self.advisory.entry(code).or_insert_with(|| RuleGroup {
            autofix: false,
            message: diagnostic.message.clone(),
            hits: Vec::new(),
        });
        group.autofix |= autofix;
        let span = diagnostic
            .spans
            .iter()
            .find(|span| span.is_primary)
            .or_else(|| diagnostic.spans.first());
        let location = span.map_or_else(
            || "workspace".to_owned(),
            |span| {
                format!(
                    "{}:{}:{}",
                    span.file_name, span.line_start, span.column_start
                )
            },
        );
        group.hits.push(location);
    }
}

struct RuleGroup {
    autofix: bool,
    message: String,
    hits: Vec<String>,
}

impl RuleGroup {
    fn autofix_hint(&self) -> Option<&'static str> {
        self.autofix.then_some("just lint audit-clippy --fix")
    }
}

fn has_machine_applicable_fix(diagnostic: &Diagnostic) -> bool {
    let mut replacement = false;
    let mut applicable = true;
    for span in &diagnostic.spans {
        if span.suggested_replacement.is_some() {
            replacement = true;
            applicable &= span.suggestion_applicability == Some(Applicability::MachineApplicable);
        }
    }
    replacement && applicable || diagnostic.children.iter().any(has_machine_applicable_fix)
}

fn print_grouped(groups: &BTreeMap<String, RuleGroup>) {
    println!("Advisory clippy audit sweep (non-gating; findings do not fail the command)");

    let mut rules: Vec<_> = groups.iter().collect();
    rules.sort_by(|a, b| {
        b.1.hits
            .len()
            .cmp(&a.1.hits.len())
            .then_with(|| a.0.cmp(b.0))
    });
    let total: usize = rules.iter().map(|(_, group)| group.hits.len()).sum();

    for (index, (rule, group)) in rules.iter().enumerate() {
        if index > 0 {
            println!();
        }
        print_check_block(
            rule,
            "warning",
            &format!("x{} advisory", group.hits.len()),
            Some(group.message.trim()),
            group.hits.iter().map(|location| (location, None)),
        );
        print_autofix(group.autofix_hint());
    }

    println!();
    println!(
        "audit-clippy: {total} advisory finding(s) across {} lint(s)",
        rules.len()
    );
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        ffi::OsStr,
        fs,
        io::Write as _,
        path::{Path, PathBuf},
        process::Command,
    };

    use tempfile::tempdir;

    use super::*;
    use crate::{common::project::ProjectConfig, consts};

    fn command_args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn command_env(command: &Command, key: &str) -> Option<Option<String>> {
        command.get_envs().find_map(|(name, value)| {
            (name == OsStr::new(key))
                .then(|| value.map(|value| value.to_string_lossy().into_owned()))
        })
    }

    fn context() -> Ctx {
        let mut config = ProjectConfig::default();
        config.audit_clippy.lints = vec!["redundant_clone".to_owned()];
        Ctx::new(PathBuf::from("/workspace"), config)
    }

    fn diagnostic(level: &str, code: &str) -> Diagnostic {
        serde_json::from_value(serde_json::json!({
            "message": "this range is empty so it will yield no values",
            "code": { "code": code, "explanation": null },
            "level": level,
            "spans": [],
            "children": [],
            "rendered": format!("{level}: {code}\n"),
        }))
        .expect("diagnostic json")
    }

    #[test]
    fn autofix_hint_requires_machine_applicable_replacements() {
        for applicability in [
            "MachineApplicable",
            "MaybeIncorrect",
            "HasPlaceholders",
            "Unspecified",
        ] {
            let mut finding = diagnostic("warning", "clippy::example");
            let child: Diagnostic = serde_json::from_value(serde_json::json!({
                "message": "replace", "code": null, "level": "help", "children": [], "rendered": null,
                "spans": [{
                    "file_name": "example.rs", "byte_start": 0, "byte_end": 1,
                    "line_start": 1, "line_end": 1, "column_start": 1, "column_end": 2,
                    "is_primary": true, "text": [], "label": null, "expansion": null,
                    "suggested_replacement": "replacement", "suggestion_applicability": applicability
                }]
            })).unwrap();
            finding.children.push(child);
            let mut denied = finding.clone();
            denied.level = DiagnosticLevel::Error;
            let mut denied_diagnostics = Diagnostics::default();
            denied_diagnostics.record(denied);
            assert_eq!(
                denied_diagnostics.errors[0].contains("--fix"),
                applicability == "MachineApplicable"
            );
            let mut diagnostics = Diagnostics::default();
            diagnostics.record(finding.clone());
            assert_eq!(
                diagnostics.advisory["clippy::example"]
                    .autofix_hint()
                    .is_some(),
                applicability == "MachineApplicable"
            );

            finding.children[0].spans[0].suggested_replacement = None;
            assert!(!has_machine_applicable_fix(&finding));
            let mut diagnostics = Diagnostics::default();
            diagnostics.record(finding);
            assert!(
                diagnostics.advisory["clippy::example"]
                    .autofix_hint()
                    .is_none()
            );
        }
    }

    #[test]
    fn incomplete_multispan_replacement_is_not_automatic() {
        let mut finding = diagnostic("warning", "clippy::example");
        let span: cargo_metadata::diagnostic::DiagnosticSpan = serde_json::from_value(serde_json::json!({
            "file_name": "example.rs", "byte_start": 0, "byte_end": 1,
            "line_start": 1, "line_end": 1, "column_start": 1, "column_end": 2,
            "is_primary": true, "text": [], "label": null, "expansion": null,
            "suggested_replacement": "replacement", "suggestion_applicability": "MachineApplicable"
        })).unwrap();
        finding.spans = vec![span.clone(), span];
        finding.spans[1].suggestion_applicability = Some(Applicability::MaybeIncorrect);
        assert!(!has_machine_applicable_fix(&finding));
    }

    #[test]
    fn a_clippy_error_is_reported_as_a_build_error_not_an_advisory_hit() {
        let mut diagnostics = Diagnostics::default();

        diagnostics.record(diagnostic("error", "clippy::reversed_empty_ranges"));
        diagnostics.record(diagnostic("warning", "clippy::redundant_clone"));

        assert_eq!(
            diagnostics.errors,
            ["error: clippy::reversed_empty_ranges\n"]
        );
        assert_eq!(
            diagnostics.advisory.keys().collect::<Vec<_>>(),
            ["clippy::redundant_clone"]
        );
    }

    #[test]
    fn fix_and_report_commands_share_explicit_scope() {
        let args = AuditClippyArgs {
            paths: vec!["-p".to_owned(), "kithara-ui".to_owned()],
            fix: true,
            allow_dirty: true,
            raw: false,
        };
        let ctx = context();

        let fix = clippy_command(&args, &ctx, true);
        let report = clippy_command(&args, &ctx, false);

        assert_eq!(
            command_args(&fix),
            [
                "clippy",
                "--fix",
                "--all-targets",
                "--allow-dirty",
                "--allow-staged",
                "-p",
                "kithara-ui",
                "--",
                "--force-warn",
                "clippy::redundant_clone",
            ]
        );
        assert_eq!(
            command_args(&report),
            [
                "clippy",
                "--message-format=json",
                "--all-targets",
                "--keep-going",
                "-p",
                "kithara-ui",
                "--",
                "--force-warn",
                "clippy::redundant_clone",
            ]
        );
    }

    #[test]
    fn report_without_scope_keeps_workspace_selection() {
        let args = AuditClippyArgs {
            paths: Vec::new(),
            fix: false,
            allow_dirty: true,
            raw: false,
        };

        let report = clippy_command(&args, &context(), false);

        assert_eq!(
            command_args(&report),
            [
                "clippy",
                "--workspace",
                "--message-format=json",
                "--all-targets",
                "--keep-going",
                "--",
                "--force-warn",
                "clippy::redundant_clone",
            ]
        );
    }

    #[test]
    fn clippy_passes_keep_the_compiler_cache_and_disable_incremental_builds() {
        let args = AuditClippyArgs {
            paths: Vec::new(),
            fix: true,
            allow_dirty: false,
            raw: false,
        };
        let ctx = context();

        for command in [
            clippy_command(&args, &ctx, true),
            clippy_command(&args, &ctx, false),
        ] {
            assert_eq!(command_env(&command, "RUSTC_WRAPPER"), None);
            assert_eq!(
                command_env(&command, "CARGO_INCREMENTAL"),
                Some(Some("0".to_owned()))
            );
        }
    }

    #[test]
    fn implicit_workspace_is_removed_only_by_explicit_package_selectors() {
        let cases: &[(&[&str], bool)] = &[
            (&["--all-features"], true),
            (&["--exclude", "kithara-ui"], true),
            (&["--all-targets"], true),
            (&["-p", "kithara-ui"], false),
            (&["-pkithara-ui"], false),
            (&["--package", "kithara-ui"], false),
            (&["--package=kithara-ui"], false),
            (&["--manifest-path", "crates/kithara-ui/Cargo.toml"], false),
            (&["--manifest-path=crates/kithara-ui/Cargo.toml"], false),
            (&["--workspace"], false),
            (&["--all"], false),
        ];

        for (paths, uses_implicit_workspace) in cases {
            let args = AuditClippyArgs {
                paths: paths.iter().map(ToString::to_string).collect(),
                fix: false,
                allow_dirty: false,
                raw: false,
            };

            let command = command_args(&clippy_command(&args, &context(), false));

            assert_eq!(
                command.get(1).map(String::as_str) == Some("--workspace"),
                *uses_implicit_workspace,
                "scope arguments: {paths:?}"
            );
        }
    }

    fn pass(log: &Path, label: &str, exit: i32) -> Command {
        let mut command = Command::new(env::current_exe().expect("current test executable"));
        command
            .args(kithara_devtools_context::common::child_test_args(
                module_path!(),
                "append_pass_marker",
            ))
            .env(consts::PASS_ENV, label)
            .env(consts::PASS_LOG, log)
            .env(consts::PASS_EXIT, exit.to_string());
        command
    }

    #[test]
    #[ignore = "subprocess entrypoint"]
    fn append_pass_marker() {
        let label = env::var(consts::PASS_ENV).expect("pass label");
        let log = env::var(consts::PASS_LOG).expect("pass log path");
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .expect("open pass log");
        writeln!(file, "{label}").expect("append pass marker");
        let exit = env::var(consts::PASS_EXIT)
            .expect("pass exit code")
            .parse()
            .expect("pass exit code is an integer");
        std::process::exit(exit);
    }

    #[test]
    fn successful_fix_is_followed_by_report() {
        let temp = tempdir().expect("tempdir");
        let log = temp.path().join("passes.log");

        run_clippy_passes(Some(pass(&log, "fix", 0)), pass(&log, "report", 0), true)
            .expect("fix and report");

        assert_eq!(fs::read_to_string(log).expect("pass log"), "fix\nreport\n");
    }

    #[test]
    fn failed_fix_stops_before_report() {
        let temp = tempdir().expect("tempdir");
        let log = temp.path().join("passes.log");

        let error = run_clippy_passes(Some(pass(&log, "fix", 7)), pass(&log, "report", 0), false)
            .expect_err("fix failure");

        assert!(format!("{error:#}").contains("cargo clippy audit fix failed (exit code Some(7))"));
        assert_eq!(fs::read_to_string(log).expect("pass log"), "fix\n");
    }
}
