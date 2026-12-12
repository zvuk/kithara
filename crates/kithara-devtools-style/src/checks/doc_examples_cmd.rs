use std::{
    collections::{BTreeMap, BTreeSet},
    fs, mem,
    path::Path,
};

use anyhow::{Context as _, Result};
use cargo_metadata::{Metadata, Package, TargetKind};
use kithara_devtools_context::markdown::is_shell_doctest;
use kithara_devtools_ratchet::violation::Violation;
use toml::Value;

use super::{doc_examples::deny, doc_staleness::CodeFence};

/// Resolved workspace command inventory built from `justfile`, `.config/just/*.just`,
/// `.config/xtask.toml`, and `cargo metadata`.
pub(crate) struct WorkspaceCommands {
    all_bins: BTreeSet<String>,
    doc_packages: BTreeSet<String>,
    just_modules: BTreeMap<String, BTreeSet<String>>,
    just_sources: String,
    just_top: BTreeSet<String>,
    lanes: BTreeSet<String>,
    package_bins: BTreeMap<String, BTreeSet<String>>,
    packages: BTreeSet<String>,
}

impl WorkspaceCommands {
    pub(crate) fn checks_readme(&self, package: &Package) -> bool {
        self.doc_packages.contains(package.name.as_str())
    }

    pub(crate) fn load(workspace_root: &Path, metadata: &Metadata) -> Result<Self> {
        let mut packages = BTreeSet::new();
        let mut package_bins: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut all_bins = BTreeSet::new();
        for pkg in metadata.workspace_packages() {
            let name = pkg.name.to_string();
            packages.insert(name.clone());
            let bins: BTreeSet<String> = pkg
                .targets
                .iter()
                .filter(|t| t.kind.contains(&TargetKind::Bin))
                .map(|t| t.name.clone())
                .collect();
            all_bins.extend(bins.iter().cloned());
            package_bins.insert(name, bins);
        }

        let LoadedJust {
            modules: just_modules,
            sources: just_sources,
            top: just_top,
        } = load_just(workspace_root)?;
        let (lanes, doc_packages) = load_lanes(workspace_root, &packages)?;
        Ok(Self {
            all_bins,
            doc_packages,
            just_modules,
            just_sources,
            just_top,
            lanes,
            package_bins,
            packages,
        })
    }
}

#[derive(Default)]
struct LoadedJust {
    modules: BTreeMap<String, BTreeSet<String>>,
    sources: String,
    top: BTreeSet<String>,
}

fn load_just(workspace_root: &Path) -> Result<LoadedJust> {
    let justfile = workspace_root.join("justfile");
    if !justfile.is_file() {
        return Ok(LoadedJust::default());
    }
    let root_src = fs::read_to_string(&justfile)
        .with_context(|| format!("failed to read {}", justfile.display()))?;
    let mut sources = root_src.clone();
    let top = parse_just_recipes(&root_src);
    let mut modules = BTreeMap::new();

    for line in root_src.lines().map(str::trim) {
        let Some(rest) = line.strip_prefix("mod ") else {
            continue;
        };
        let Some((name, mod_path)) = parse_mod_decl(rest) else {
            continue;
        };
        let full = workspace_root.join(mod_path);
        let Ok(mod_src) = fs::read_to_string(&full) else {
            continue;
        };
        sources.push('\n');
        sources.push_str(&mod_src);
        modules.insert(name, parse_just_recipes(&mod_src));
    }

    Ok(LoadedJust {
        modules,
        sources,
        top,
    })
}

fn parse_mod_decl(rest: &str) -> Option<(String, &str)> {
    let mut parts = rest.split_whitespace();
    let name = parts.next()?.trim_end_matches(':');
    let path_tok = parts.next()?;
    let path = path_tok
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            path_tok
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })?;
    Some((name.to_owned(), path))
}

fn parse_just_recipes(src: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in src.lines() {
        if line.is_empty() || line.starts_with(char::is_whitespace) {
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with('#')
            || trimmed.starts_with('[')
            || trimmed.starts_with("set ")
            || trimmed.starts_with("export ")
            || trimmed.starts_with("mod ")
            || trimmed.starts_with("import")
        {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("alias ") {
            if let Some(name) = rest
                .split(":=")
                .next()
                .map(str::trim)
                .filter(|n| !n.is_empty() && !n.starts_with('_'))
            {
                out.insert(name.to_owned());
            }
            continue;
        }
        if let Some(idx) = top_level_recipe_colon(line)
            && let Some(name) = line[..idx].split_whitespace().next()
        {
            let name = name.trim_start_matches('@');
            if !name.is_empty()
                && !name.starts_with('_')
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
            {
                out.insert(name.to_owned());
            }
        }
    }
    out
}

fn top_level_recipe_colon(line: &str) -> Option<usize> {
    let (mut in_sq, mut in_dq) = (false, false);
    let mut chars = line.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\'' && !in_dq {
            in_sq = !in_sq;
        } else if ch == '"' && !in_sq {
            in_dq = !in_dq;
        } else if ch == ':' && !in_sq && !in_dq {
            if chars.peek().is_some_and(|&(_, next)| next == '=') {
                return None;
            }
            return Some(idx);
        }
    }
    None
}

fn load_lanes(
    workspace_root: &Path,
    packages: &BTreeSet<String>,
) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    let path = workspace_root.join(".config/xtask.toml");
    if !path.is_file() {
        return Ok((BTreeSet::new(), BTreeSet::new()));
    }
    let raw =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let parsed: Value =
        toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))?;
    let mut lanes = BTreeSet::new();
    let mut doc_packages = BTreeSet::new();
    if let Some(tbl) = parsed
        .get("test")
        .and_then(|v| v.get("lanes"))
        .and_then(Value::as_table)
    {
        lanes.extend(tbl.keys().cloned());
        for lane in tbl.values() {
            if lane
                .get("runner")
                .and_then(|v| v.get("cargo"))
                .and_then(|v| v.get("doc"))
                .and_then(Value::as_bool)
                != Some(true)
            {
                continue;
            }
            let Some(cargo) = lane.get("cargo") else {
                continue;
            };
            if cargo.get("workspace").and_then(Value::as_bool) == Some(true) {
                let excluded: BTreeSet<&str> = cargo
                    .get("exclude")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                doc_packages.extend(
                    packages
                        .iter()
                        .filter(|name| !excluded.contains(name.as_str()))
                        .cloned(),
                );
            } else {
                doc_packages.extend(
                    cargo
                        .get("packages")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_owned),
                );
            }
        }
    }
    if let Some(tbl) = parsed
        .get("ext")
        .and_then(|v| v.get("ci"))
        .and_then(|v| v.get("lanes"))
        .and_then(Value::as_table)
    {
        lanes.extend(tbl.keys().cloned());
    }
    Ok((lanes, doc_packages))
}

impl WorkspaceCommands {
    fn allowed_bins(&self, pkg: &Package, selected_pkg: Option<&str>) -> &BTreeSet<String> {
        match selected_pkg {
            Some(sel) if self.packages.contains(sel) => self.package_bins.get(sel),
            Some(_) => None,
            None => self
                .package_bins
                .get(pkg.name.as_str())
                .filter(|b| !b.is_empty()),
        }
        .unwrap_or(&self.all_bins)
    }

    fn check_lane(&self, rel: &str, lane: &str, violations: &mut Vec<Violation>) -> bool {
        if is_placeholder(lane) || self.lanes.contains(lane) {
            return false;
        }
        deny(
            violations,
            rel,
            "unknown-lane",
            &format!("unknown test/CI lane `{lane}`"),
        );
        true
    }

    fn check_package(&self, rel: &str, pkg_name: &str, violations: &mut Vec<Violation>) -> bool {
        if is_placeholder(pkg_name) || self.packages.contains(pkg_name) {
            return false;
        }
        deny(
            violations,
            rel,
            "unknown-package",
            &format!("unknown workspace package `{pkg_name}`"),
        );
        true
    }

    fn check_requested_bins(
        rel: &str,
        allowed: &BTreeSet<String>,
        requested_bins: &[&str],
        violations: &mut Vec<Violation>,
    ) -> bool {
        let mut bad = false;
        for &bin in requested_bins {
            if is_placeholder(bin) {
                continue;
            }
            if !allowed.contains(bin) {
                deny(
                    violations,
                    rel,
                    "unknown-bin-target",
                    &format!("unknown binary target `{bin}`"),
                );
                bad = true;
            }
        }
        bad
    }

    fn validate_cargo_cmd(
        &self,
        rel: &str,
        pkg: &Package,
        args: &[String],
        violations: &mut Vec<Violation>,
    ) -> CommandOutcome {
        let mut idx = 0;
        if args.get(idx).is_some_and(|a| a.starts_with('+')) {
            idx += 1;
        }
        let Some(subcmd) = args.get(idx).map(String::as_str) else {
            return CommandOutcome::Ignored;
        };
        let rest = &args[idx + 1..];

        if subcmd == "install" {
            return CommandOutcome::Ignored;
        }
        if subcmd == "fuzz" {
            return self.validate_fuzz_cmd(rel, pkg, rest, violations);
        }
        if !matches!(
            subcmd,
            "run" | "test" | "check" | "build" | "doc" | "bench" | "clippy"
        ) {
            return self.validate_other_cargo_cmd(rel, subcmd, rest, violations);
        }

        let cargo_args = rest
            .iter()
            .position(|a| a == "--")
            .map_or(rest, |pos| &rest[..pos]);
        let mut bad = false;
        let mut selected_pkg: Option<&str> = None;
        let mut requested_bins: Vec<&str> = Vec::new();
        let mut i = 0;
        while i < cargo_args.len() {
            if let Some(pkg_name) = consume_flag_value(cargo_args, &mut i, "--package", Some("-p"))
            {
                bad |= self.check_package(rel, pkg_name, violations);
                if !is_placeholder(pkg_name) {
                    selected_pkg = Some(pkg_name);
                }
            } else if let Some(bin) = consume_flag_value(cargo_args, &mut i, "--bin", None) {
                requested_bins.push(bin);
            }
            i += 1;
        }

        let allowed = self.allowed_bins(pkg, selected_pkg);
        bad |= Self::check_requested_bins(rel, allowed, &requested_bins, violations);
        if bad {
            CommandOutcome::Invalid
        } else if subcmd == "run"
            && selected_pkg.is_none_or(|selected| selected == pkg.name.as_str())
            && self
                .package_bins
                .get(pkg.name.as_str())
                .is_some_and(|bins| !bins.is_empty())
        {
            CommandOutcome::Binary
        } else {
            CommandOutcome::Valid
        }
    }

    fn validate_command(
        &self,
        rel: &str,
        pkg: &Package,
        tokens: &[String],
        violations: &mut Vec<Violation>,
    ) -> CommandOutcome {
        let Some((prog, rest)) = tokens.split_first() else {
            return CommandOutcome::Ignored;
        };
        match prog.as_str() {
            "just" => self.validate_just_cmd(rel, rest, violations),
            "cargo" => self.validate_cargo_cmd(rel, pkg, rest, violations),
            _ => CommandOutcome::Ignored,
        }
    }

    fn validate_fuzz_cmd(
        &self,
        rel: &str,
        pkg: &Package,
        rest: &[String],
        violations: &mut Vec<Violation>,
    ) -> CommandOutcome {
        if !rest.first().is_some_and(|arg| arg == "run") {
            return CommandOutcome::Valid;
        }
        let mut args = rest.iter().skip(1);
        while let Some(target) = args.next() {
            if target == "--fuzz-dir" {
                args.next();
                continue;
            }
            if target.starts_with('-') {
                continue;
            }
            if is_placeholder(target) {
                return CommandOutcome::Valid;
            }
            let allowed = self.allowed_bins(pkg, None);
            if !allowed.contains(target) {
                deny(
                    violations,
                    rel,
                    "unknown-bin-target",
                    &format!("unknown fuzz target `{target}`"),
                );
                return CommandOutcome::Invalid;
            }
            return CommandOutcome::Binary;
        }
        CommandOutcome::Valid
    }

    fn validate_just_args(
        &self,
        rel: &str,
        tail: &[String],
        violations: &mut Vec<Violation>,
    ) -> bool {
        let mut bad = false;
        let mut i = 0;
        while i < tail.len() {
            let arg = tail[i].as_str();
            if let Some(lane) = consume_flag_value(tail, &mut i, "--lane", None) {
                bad |= self.check_lane(rel, lane, violations);
            } else if let Some(pkg_name) = consume_flag_value(tail, &mut i, "--package", Some("-p"))
            {
                bad |= self.check_package(rel, pkg_name, violations);
            }
            for name in extract_package_predicates(arg) {
                bad |= self.check_package(rel, name, violations);
            }
            i += 1;
        }
        bad
    }

    fn validate_just_cmd(
        &self,
        rel: &str,
        args: &[String],
        violations: &mut Vec<Violation>,
    ) -> CommandOutcome {
        let Some((first, after_first)) = args.split_first() else {
            deny(
                violations,
                rel,
                "unknown-just-recipe",
                "missing recipe after `just`",
            );
            return CommandOutcome::Invalid;
        };
        let (mut bad, tail) = if let Some(mod_recipes) = self.just_modules.get(first.as_str()) {
            if let Some((second, after_second)) = after_first.split_first()
                && !second.starts_with('-')
                && !is_placeholder(second)
            {
                let mut invalid = false;
                if !mod_recipes.contains(second.as_str()) {
                    deny(
                        violations,
                        rel,
                        "unknown-just-recipe",
                        &format!("unknown just recipe `just {first} {second}`"),
                    );
                    invalid = true;
                }
                (invalid, after_second)
            } else {
                (false, after_first)
            }
        } else {
            let mut invalid = false;
            if !is_placeholder(first) && !self.just_top.contains(first.as_str()) {
                deny(
                    violations,
                    rel,
                    "unknown-just-recipe",
                    &format!("unknown just recipe `just {first}`"),
                );
                invalid = true;
            }
            (invalid, after_first)
        };

        bad |= self.validate_just_args(rel, tail, violations);
        if bad {
            CommandOutcome::Invalid
        } else {
            CommandOutcome::Valid
        }
    }

    fn validate_other_cargo_cmd(
        &self,
        rel: &str,
        subcmd: &str,
        rest: &[String],
        violations: &mut Vec<Violation>,
    ) -> CommandOutcome {
        let Some(sub) = rest
            .iter()
            .find(|a| !a.starts_with('-'))
            .map(String::as_str)
            .filter(|s| !is_placeholder(s))
        else {
            return CommandOutcome::Ignored;
        };
        let needle = format!("cargo {subcmd} {sub}");
        if !self.just_sources.contains(&needle) {
            deny(
                violations,
                rel,
                "unknown-command",
                &format!("unknown cargo command `{needle}`"),
            );
            return CommandOutcome::Invalid;
        }
        CommandOutcome::Valid
    }

    pub(crate) fn validate_shell_fences(
        &self,
        rel: &str,
        pkg: &Package,
        fences: &[&CodeFence<'_>],
        violations: &mut Vec<Violation>,
    ) -> (usize, bool, bool, bool) {
        let mut valid = 0usize;
        let mut had_error = false;
        let mut native = false;
        let mut binary = false;
        for fence in fences {
            for tokens in split_shell_commands(&fence.body) {
                let outcome = self.validate_command(rel, pkg, &tokens, violations);
                match outcome {
                    CommandOutcome::Valid | CommandOutcome::Binary => {
                        valid += 1;
                        native |= is_shell_doctest(fence.info)
                            && matches!(outcome, CommandOutcome::Binary);
                        binary |= matches!(outcome, CommandOutcome::Binary);
                    }
                    CommandOutcome::Invalid => had_error = true,
                    CommandOutcome::Ignored => {}
                }
            }
        }
        (valid, had_error, native, binary)
    }
}

#[derive(Clone, Copy)]
enum CommandOutcome {
    Binary,
    Ignored,
    Invalid,
    Valid,
}

fn consume_flag_value<'a>(
    args: &'a [String],
    idx: &mut usize,
    long: &str,
    short: Option<&str>,
) -> Option<&'a str> {
    let arg = args.get(*idx)?.as_str();
    if let Some(val) = arg.strip_prefix(long).and_then(|s| s.strip_prefix('=')) {
        return Some(val);
    }
    if let Some(s) = short
        && let Some(val) = arg.strip_prefix(s).and_then(|r| r.strip_prefix('='))
    {
        return Some(val);
    }
    if arg == long || short.is_some_and(|s| arg == s) {
        let next = args.get(*idx + 1).map(String::as_str)?;
        *idx += 1;
        return Some(next);
    }
    None
}

fn extract_package_predicates(arg: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rem = arg;
    while let Some(start) = rem.find("package(") {
        let after = &rem[start + "package(".len()..];
        let Some(end) = after.find(')') else {
            break;
        };
        out.push(after[..end].trim());
        rem = &after[end + 1..];
    }
    out
}

fn is_placeholder(s: &str) -> bool {
    s.contains('<') || s.contains('>') || s.contains('$') || s.contains('[') || s.contains(']')
}

fn split_shell_commands(body: &str) -> Vec<Vec<String>> {
    let mut logical = Vec::new();
    let mut current = String::new();
    for raw in body.lines() {
        let trimmed = raw.trim();
        if current.is_empty() && (trimmed.is_empty() || trimmed.starts_with('#')) {
            continue;
        }
        if let Some(continued) = trimmed.strip_suffix('\\') {
            current.push_str(continued.trim_end());
            current.push(' ');
        } else {
            current.push_str(trimmed);
            logical.push(mem::take(&mut current));
        }
    }
    if !current.trim().is_empty() {
        logical.push(current);
    }
    logical
        .into_iter()
        .filter_map(|line| {
            let mut tokens = shell_words(&line);
            if tokens.first().is_some_and(|t| t == "$") {
                tokens.remove(0);
            }
            while tokens.first().is_some_and(|t| is_env_assignment(t)) {
                tokens.remove(0);
            }
            (!tokens.is_empty()).then_some(tokens)
        })
        .collect()
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn shell_words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut in_sq, mut in_dq, mut has_tok) = (false, false, false);
    for ch in line.chars() {
        if ch == '\'' && !in_dq {
            in_sq = !in_sq;
            has_tok = true;
        } else if ch == '"' && !in_sq {
            in_dq = !in_dq;
            has_tok = true;
        } else if ch.is_whitespace() && !in_sq && !in_dq {
            if has_tok {
                out.push(mem::take(&mut cur));
                has_tok = false;
            }
        } else {
            cur.push(ch);
            has_tok = true;
        }
    }
    if has_tok {
        out.push(cur);
    }
    out
}
