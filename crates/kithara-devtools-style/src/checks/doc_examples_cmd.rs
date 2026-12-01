use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context as _, Result};
use cargo_metadata::{Metadata, Package, TargetKind};
use kithara_devtools_ratchet::violation::Violation;

use super::{doc_examples::deny, doc_staleness::CodeFence};

/// Resolved workspace command inventory built from `justfile`, `.config/just/*.just`,
/// `.config/xtask.toml`, and `cargo metadata`.
pub(crate) struct WorkspaceCommands {
    all_bins: BTreeSet<String>,
    just_modules: BTreeMap<String, BTreeSet<String>>,
    just_sources: String,
    just_top: BTreeSet<String>,
    lanes: BTreeSet<String>,
    package_bins: BTreeMap<String, BTreeSet<String>>,
    packages: BTreeSet<String>,
}

impl WorkspaceCommands {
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

        let (just_top, just_modules, just_sources) = load_just(workspace_root)?;
        let lanes = load_lanes(workspace_root)?;
        Ok(Self {
            all_bins,
            just_modules,
            just_sources,
            just_top,
            lanes,
            package_bins,
            packages,
        })
    }
}

fn load_just(
    workspace_root: &Path,
) -> Result<(BTreeSet<String>, BTreeMap<String, BTreeSet<String>>, String)> {
    let justfile = workspace_root.join("justfile");
    if !justfile.is_file() {
        return Ok((BTreeSet::new(), BTreeMap::new(), String::new()));
    }
    let root_src = fs::read_to_string(&justfile)
        .with_context(|| format!("failed to read {}", justfile.display()))?;
    let mut just_sources = root_src.clone();
    let just_top = parse_just_recipes(&root_src);
    let mut just_modules = BTreeMap::new();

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
        just_sources.push('\n');
        just_sources.push_str(&mod_src);
        just_modules.insert(name, parse_just_recipes(&mod_src));
    }

    Ok((just_top, just_modules, just_sources))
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

fn load_lanes(workspace_root: &Path) -> Result<BTreeSet<String>> {
    let path = workspace_root.join(".config/xtask.toml");
    if !path.is_file() {
        return Ok(BTreeSet::new());
    }
    let raw =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let parsed: toml::Value =
        toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))?;
    let mut lanes = BTreeSet::new();
    if let Some(tbl) = parsed
        .get("test")
        .and_then(|v| v.get("lanes"))
        .and_then(toml::Value::as_table)
    {
        lanes.extend(tbl.keys().cloned());
    }
    if let Some(tbl) = parsed
        .get("ext")
        .and_then(|v| v.get("ci"))
        .and_then(|v| v.get("lanes"))
        .and_then(toml::Value::as_table)
    {
        lanes.extend(tbl.keys().cloned());
    }
    Ok(lanes)
}

pub(crate) fn validate_shell_fences(
    rel: &str,
    pkg: &Package,
    fences: &[&CodeFence<'_>],
    cmds: &WorkspaceCommands,
    violations: &mut Vec<Violation>,
) -> (usize, bool) {
    let mut valid = 0usize;
    let mut had_error = false;
    for fence in fences {
        for tokens in split_shell_commands(fence.body) {
            match validate_command(rel, pkg, &tokens, cmds, violations) {
                CommandOutcome::Valid => valid += 1,
                CommandOutcome::Invalid => had_error = true,
                CommandOutcome::Ignored => {}
            }
        }
    }
    (valid, had_error)
}

enum CommandOutcome {
    Ignored,
    Invalid,
    Valid,
}

fn validate_command(
    rel: &str,
    pkg: &Package,
    tokens: &[String],
    cmds: &WorkspaceCommands,
    violations: &mut Vec<Violation>,
) -> CommandOutcome {
    let Some((prog, rest)) = tokens.split_first() else {
        return CommandOutcome::Ignored;
    };
    match prog.as_str() {
        "just" => validate_just_cmd(rel, rest, cmds, violations),
        "cargo" => validate_cargo_cmd(rel, pkg, rest, cmds, violations),
        _ => CommandOutcome::Ignored,
    }
}

fn validate_just_cmd(
    rel: &str,
    args: &[String],
    cmds: &WorkspaceCommands,
    violations: &mut Vec<Violation>,
) -> CommandOutcome {
    let Some(first) = args.first().map(String::as_str) else {
        deny(
            violations,
            rel,
            "unknown-just-recipe",
            "missing recipe after `just`",
        );
        return CommandOutcome::Invalid;
    };
    let mut bad = false;
    let tail: &[String];
    if let Some(mod_recipes) = cmds.just_modules.get(first) {
        if let Some(second) = args.get(1).map(String::as_str)
            && !second.starts_with('-')
            && !is_placeholder(second)
        {
            if !mod_recipes.contains(second) {
                deny(
                    violations,
                    rel,
                    "unknown-just-recipe",
                    &format!("unknown just recipe `just {first} {second}`"),
                );
                bad = true;
            }
            tail = &args[2..];
        } else {
            tail = &args[1..];
        }
    } else {
        if !is_placeholder(first) && !cmds.just_top.contains(first) {
            deny(
                violations,
                rel,
                "unknown-just-recipe",
                &format!("unknown just recipe `just {first}`"),
            );
            bad = true;
        }
        tail = &args[1..];
    }

    let mut i = 0;
    while i < tail.len() {
        let arg = tail[i].as_str();
        if let Some(lane) = arg.strip_prefix("--lane=") {
            bad |= check_lane(rel, lane, cmds, violations);
        } else if arg == "--lane"
            && let Some(lane) = tail.get(i + 1)
        {
            bad |= check_lane(rel, lane, cmds, violations);
            i += 1;
        } else if let Some(p) = arg
            .strip_prefix("--package=")
            .or_else(|| arg.strip_prefix("-p="))
        {
            bad |= check_package(rel, p, cmds, violations);
        } else if matches!(arg, "-p" | "--package")
            && let Some(p) = tail.get(i + 1)
        {
            bad |= check_package(rel, p, cmds, violations);
            i += 1;
        }
        for name in extract_package_predicates(arg) {
            bad |= check_package(rel, name, cmds, violations);
        }
        i += 1;
    }

    if bad {
        CommandOutcome::Invalid
    } else {
        CommandOutcome::Valid
    }
}

fn validate_cargo_cmd(
    rel: &str,
    pkg: &Package,
    args: &[String],
    cmds: &WorkspaceCommands,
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
        if rest.first().is_some_and(|a| a == "run")
            && let Some(target) = rest
                .iter()
                .skip(1)
                .find(|a| !a.starts_with('-'))
                .map(String::as_str)
            && !is_placeholder(target)
        {
            let allowed = cmds
                .package_bins
                .get(pkg.name.as_str())
                .filter(|b| !b.is_empty())
                .unwrap_or(&cmds.all_bins);
            if !allowed.contains(target) {
                deny(
                    violations,
                    rel,
                    "unknown-bin-target",
                    &format!("unknown fuzz target `{target}`"),
                );
                return CommandOutcome::Invalid;
            }
        }
        return CommandOutcome::Valid;
    }

    if !matches!(
        subcmd,
        "run" | "test" | "check" | "build" | "doc" | "bench" | "clippy"
    ) {
        let Some(sub) = rest
            .iter()
            .find(|a| !a.starts_with('-'))
            .map(String::as_str)
            .filter(|s| !is_placeholder(s))
        else {
            return CommandOutcome::Ignored;
        };
        let needle = format!("cargo {subcmd} {sub}");
        if !cmds.just_sources.contains(&needle) {
            deny(
                violations,
                rel,
                "unknown-command",
                &format!("unknown cargo command `{needle}`"),
            );
            return CommandOutcome::Invalid;
        }
        return CommandOutcome::Valid;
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
        let arg = cargo_args[i].as_str();
        if let Some(p) = arg
            .strip_prefix("--package=")
            .or_else(|| arg.strip_prefix("-p="))
        {
            bad |= check_package(rel, p, cmds, violations);
            if !is_placeholder(p) {
                selected_pkg = Some(p);
            }
        } else if matches!(arg, "-p" | "--package")
            && let Some(p) = cargo_args.get(i + 1)
        {
            bad |= check_package(rel, p, cmds, violations);
            if !is_placeholder(p) {
                selected_pkg = Some(p);
            }
            i += 1;
        } else if let Some(b) = arg.strip_prefix("--bin=") {
            requested_bins.push(b);
        } else if arg == "--bin"
            && let Some(b) = cargo_args.get(i + 1)
        {
            requested_bins.push(b);
            i += 1;
        }
        i += 1;
    }

    for bin in requested_bins {
        if is_placeholder(bin) {
            continue;
        }
        let allowed = match selected_pkg {
            Some(sel) if cmds.packages.contains(sel) => cmds.package_bins.get(sel),
            Some(_) => None,
            None => cmds
                .package_bins
                .get(pkg.name.as_str())
                .filter(|b| !b.is_empty()),
        }
        .unwrap_or(&cmds.all_bins);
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

    if bad {
        CommandOutcome::Invalid
    } else {
        CommandOutcome::Valid
    }
}

fn check_lane(
    rel: &str,
    lane: &str,
    cmds: &WorkspaceCommands,
    violations: &mut Vec<Violation>,
) -> bool {
    if is_placeholder(lane) || cmds.lanes.contains(lane) {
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

fn check_package(
    rel: &str,
    pkg_name: &str,
    cmds: &WorkspaceCommands,
    violations: &mut Vec<Violation>,
) -> bool {
    if is_placeholder(pkg_name) || cmds.packages.contains(pkg_name) {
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
            logical.push(std::mem::take(&mut current));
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
                out.push(std::mem::take(&mut cur));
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
