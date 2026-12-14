use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Subcommand};
use kithara_devtools_ratchet::{Namespace, SharedIndexes, scan::Scan};

use crate::{
    Ctx, arch, arch::ArchArgs, common::style::bold_cyan, idioms, idioms::IdiomsArgs, style,
    style::StyleArgs,
};

#[derive(Debug, Args)]
pub struct LintArgs {
    #[command(subcommand)]
    pub command: Option<LintCommand>,
    /// When no subcommand is given, restrict the run to specific crates.
    /// Repeatable. Forwarded to arch+style+idioms.
    #[arg(long = "crate", value_name = "NAME", global = true)]
    pub crates: Vec<String>,
    /// When no subcommand is given, restrict the run to specific paths.
    /// Repeatable. Forwarded to arch+style+idioms.
    #[arg(long = "path", value_name = "PATH", global = true)]
    pub paths: Vec<PathBuf>,
    /// Skip the dirty-tree gate that protects `--fix` from mixing with
    /// uncommitted user edits.
    #[arg(long = "allow-dirty", global = true)]
    pub allow_dirty: bool,
    /// When no subcommand is given, apply each namespace's autofix where
    /// available. Forwarded as `--fix` to style and idioms.
    #[arg(long, global = true)]
    pub fix: bool,
}

#[derive(Debug, Subcommand)]
pub enum LintCommand {
    /// Architectural fitness functions (topology, layers, file size, …).
    Arch(ArchArgs),
    /// Code-style fitness functions (const locality, field/item ordering, …).
    Style(StyleArgs),
    /// Idiomatic-construction fitness functions (branch chains, accumulators, …).
    Idioms(IdiomsArgs),
}

pub(crate) fn run_with_plugins(
    args: &LintArgs,
    ctx: &Ctx,
    plugins: &crate::PluginRegistry,
) -> Result<()> {
    let scan = Scan::new(&ctx.root);
    let indexes = SharedIndexes::default();
    match &args.command {
        Some(LintCommand::Arch(a)) => {
            arch::run_with_checks(a, ctx, &plugins.checks(Namespace::Arch), &scan, &indexes)
        }
        Some(LintCommand::Style(a)) => {
            style::run_with_checks(a, ctx, &plugins.checks(Namespace::Style), &scan, &indexes)
        }
        Some(LintCommand::Idioms(a)) => idioms::run_with_checks(
            a,
            ctx,
            arch::redundant_accessor_keys,
            &plugins.checks(Namespace::Idioms),
            &scan,
            &indexes,
        ),
        None => run_all(args, ctx, plugins, &scan, &indexes),
    }
}

fn run_all(
    args: &LintArgs,
    ctx: &Ctx,
    plugins: &crate::PluginRegistry,
    scan: &Scan,
    indexes: &SharedIndexes,
) -> Result<()> {
    let mut failures = Vec::new();
    let arch_args = ArchArgs {
        config_dir: ".config/arch".into(),
        crates: args.crates.clone(),
        paths: args.paths.clone(),
        ..ArchArgs::default()
    };
    let style_args = StyleArgs {
        config_dir: ".config/style".into(),
        crates: args.crates.clone(),
        paths: args.paths.clone(),
        fix: args.fix,
        allow_dirty: args.allow_dirty,
        ..StyleArgs::default()
    };
    let idioms_args = IdiomsArgs {
        config_dir: ".config/idioms".into(),
        crates: args.crates.clone(),
        paths: args.paths.clone(),
        fix: args.fix,
        allow_dirty: args.allow_dirty,
        ..IdiomsArgs::default()
    };

    println!("{}", bold_cyan("══ arch ══"));
    if let Err(error) = arch::run_with_checks(
        &arch_args,
        ctx,
        &plugins.checks(Namespace::Arch),
        scan,
        indexes,
    ) {
        failures.push(format!("arch: {error:#}"));
    }
    println!("\n{}", bold_cyan("══ style ══"));
    if let Err(error) = style::run_with_checks(
        &style_args,
        ctx,
        &plugins.checks(Namespace::Style),
        scan,
        indexes,
    ) {
        failures.push(format!("style: {error:#}"));
    }
    println!("\n{}", bold_cyan("══ idioms ══"));
    if let Err(error) = idioms::run_with_checks(
        &idioms_args,
        ctx,
        arch::redundant_accessor_keys,
        &plugins.checks(Namespace::Idioms),
        scan,
        indexes,
    ) {
        failures.push(format!("idioms: {error:#}"));
    }

    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "{} lint namespace(s) failed: {}",
            failures.len(),
            failures.join(", ")
        )
    }
}

#[cfg(test)]
mod fix_recipe {
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

    fn recipe_body<'a>(text: &'a str, name: &str) -> &'a str {
        let mut offset = 0;
        let mut body_start = None;
        for line in text.split_inclusive('\n') {
            if let Some(start) = body_start {
                let content = line.trim_end_matches(['\n', '\r']);
                if !content.is_empty() && !content.starts_with(char::is_whitespace) {
                    return &text[start..offset];
                }
            } else {
                let trimmed = line.trim_end_matches(['\n', '\r']).trim_end();
                let declared = trimmed.ends_with(':')
                    && !trimmed.starts_with(char::is_whitespace)
                    && trimmed.split_whitespace().next() == Some(name);
                if declared {
                    body_start = Some(offset + line.len());
                }
            }
            offset += line.len();
        }
        body_start.map_or_else(
            || panic!("recipe `{name}` is declared"),
            |start| &text[start..],
        )
    }

    fn fix_script() -> String {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.config/just/lint.just");
        let text = fs::read_to_string(&path).expect("lint recipes");
        recipe_body(&text, "fix").to_string()
    }

    struct Harness {
        root: PathBuf,
    }

    impl Harness {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("kithara-lint-fix-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("bin")).expect("bin");
            fs::create_dir_all(root.join("work/owned")).expect("owned");
            fs::create_dir_all(root.join("work/other")).expect("other");
            fs::write(root.join("work/owned/file"), "original\n").expect("owned file");
            fs::write(root.join("work/other/file"), "original\n").expect("other file");
            let stub = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HARNESS_LOG"
for arg in "$@"; do
  if [ "$arg" = "owned" ]; then
    printf 'fixed\n' > "$HARNESS_WORK/owned/file"
  fi
  if [ "$arg" = "other" ]; then
    printf 'touched\n' > "$HARNESS_WORK/other/file"
  fi
  if [ -f "$arg" ]; then
    printf 'formatted\n' > "$arg"
  fi
done
if [ "$FAIL_AST_GREP" = "1" ] && [ "$1" = "lint" ] && [ "$2" = "ast-grep" ]; then
  exit 1
fi
exit 0
"#;
            let just = root.join("bin/just");
            fs::write(&just, stub).expect("stub");
            let mut perms = fs::metadata(&just).expect("stub meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&just, perms).expect("stub exec");
            let script = root.join("fix.sh");
            fs::write(&script, fix_script()).expect("script");
            Self { root }
        }

        fn run(&self, fail_ast_grep: bool, args: &[&str]) -> (i32, String) {
            let log = self.root.join("log");
            let _ = fs::remove_file(&log);
            let path = format!(
                "{}:{}",
                self.root.join("bin").display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let status = Command::new("bash")
                .arg(self.root.join("fix.sh"))
                .args(args)
                .current_dir(self.root.join("work"))
                .env("PATH", path)
                .env("HARNESS_LOG", &log)
                .env("HARNESS_WORK", self.root.join("work"))
                .env("FAIL_AST_GREP", if fail_ast_grep { "1" } else { "0" })
                .status()
                .expect("run fix script");
            let text = fs::read_to_string(&log).unwrap_or_default();
            (status.code().unwrap_or(1), text)
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn lint_fix_requires_a_path_and_continues_after_a_failing_step() {
        let harness = Harness::new("fail");
        let (code, log) = harness.run(false, &[]);
        assert_eq!(code, 2, "{log}");
        assert!(log.is_empty(), "{log}");

        let (code, log) = harness.run(true, &["owned"]);
        assert_eq!(code, 1, "{log}");
        for step in [
            "lint ast-grep --fix --allow-dirty -- owned",
            "lint style --fix --allow-dirty --path owned",
            "lint idioms --fix --allow-dirty --path owned",
            "lint typos --fix --allow-dirty -- owned",
            "_xtask format --allow-dirty -- owned",
        ] {
            assert!(log.contains(step), "missing {step} in {log}");
        }
        assert!(!log.contains("other"), "{log}");
        assert_eq!(
            fs::read_to_string(harness.root.join("work/other/file")).expect("other"),
            "original\n"
        );
        assert_eq!(
            fs::read_to_string(harness.root.join("work/owned/file")).expect("owned"),
            "fixed\n"
        );
    }

    #[test]
    fn lint_fix_is_idempotent_for_the_scoped_path() {
        let harness = Harness::new("idem");
        let (first, _) = harness.run(false, &["owned"]);
        let owned = fs::read_to_string(harness.root.join("work/owned/file")).expect("owned");
        let other = fs::read_to_string(harness.root.join("work/other/file")).expect("other");
        let (second, log) = harness.run(false, &["owned"]);
        assert_eq!(first, 0, "{log}");
        assert_eq!(second, 0, "{log}");
        assert_eq!(
            fs::read_to_string(harness.root.join("work/owned/file")).expect("owned again"),
            owned
        );
        assert_eq!(
            fs::read_to_string(harness.root.join("work/other/file")).expect("other again"),
            other
        );
        assert!(!log.contains("other"), "{log}");
    }

    #[test]
    fn lint_fix_formats_the_given_path_and_leaves_its_neighbor() {
        let harness = Harness::new("fmt-scope");
        let owned = harness.root.join("work/owned/needs_fmt.rs");
        let other = harness.root.join("work/other/needs_fmt.rs");
        fs::write(&owned, "fn  owned( ){}\n").expect("owned rust");
        fs::write(&other, "fn  other( ){}\n").expect("neighbor rust");
        let (code, log) = harness.run(false, &["owned/needs_fmt.rs"]);
        assert_eq!(code, 0, "{log}");
        assert!(
            log.contains("_xtask format --allow-dirty -- owned/needs_fmt.rs"),
            "{log}"
        );
        assert!(!log.contains("other/needs_fmt.rs"), "{log}");
        assert_eq!(fs::read_to_string(&owned).expect("owned"), "formatted\n");
        assert_eq!(
            fs::read_to_string(&other).expect("neighbor"),
            "fn  other( ){}\n"
        );
    }
}
