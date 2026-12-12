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
    use std::{fs, path::PathBuf};

    fn recipe_body<'a>(text: &'a str, name: &str) -> &'a str {
        let header = format!("{name}:");
        let mut offset = 0;
        let mut body_start = None;
        for line in text.split_inclusive('\n') {
            if let Some(start) = body_start {
                let content = line.trim_end_matches(['\n', '\r']);
                if !content.is_empty() && !content.starts_with(char::is_whitespace) {
                    return &text[start..offset];
                }
            } else if line.trim_end() == header {
                body_start = Some(offset + line.len());
            }
            offset += line.len();
        }
        body_start.map_or_else(
            || panic!("recipe `{name}` is declared"),
            |start| &text[start..],
        )
    }

    #[test]
    fn lint_fix_uses_existing_fixers_and_formats_last() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.config/just/lint.just");
        let text = fs::read_to_string(&path).expect("lint recipes");
        let lines: Vec<_> = recipe_body(&text, "fix")
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(
            lines,
            [
                "#!/usr/bin/env bash",
                "set -uo pipefail",
                "status=0",
                "just lint ast-grep --fix --allow-dirty || status=1",
                "just lint style --fix --allow-dirty || status=1",
                "just lint idioms --fix --allow-dirty || status=1",
                "just lint typos --fix --allow-dirty || status=1",
                "just fmt || status=1",
                "exit \"$status\"",
            ]
        );
    }
}
