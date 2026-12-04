use std::{collections::BTreeSet, fs, path::Path};

use anyhow::Result;
use kithara_devtools_ratchet::{
    violation::Violation,
    walker::{relative_to, workspace_rs_files_scoped},
};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::{Item, parse_file};

use super::{
    Check, Context,
    cancel_root_sites::{collect_test_ranges, scan_source, strip_line_comment},
};
use crate::config::DspKernelRoutesThreshold;

pub(crate) mod consts {
    pub(crate) const ID: &str = "dsp_kernel_routes";

    pub(super) const SELECTION_EXPLANATION: &str = "\
DSP backend selection (`Level::new()`, `Level::fallback()`, `dispatch!`, \
`platform::`, `as platform`) belongs solely in the central route table and its \
helpers so every routed kernel has one source of truth, parity test, and \
benchmark.";
}

pub(crate) struct DspKernelRoutes;

impl Check for DspKernelRoutes {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.dsp_kernel_routes;
        if !cfg.enabled {
            return Ok(Vec::new());
        }

        let scoped_files = workspace_rs_files_scoped(ctx.workspace_root, ctx.scope)?;
        let mut violations = check_out_of_table_selection(ctx, cfg, &scoped_files)?;

        let table_rel = normalize_rel(&cfg.route_table);
        let in_scope = scoped_files.iter().any(|path| {
            normalize_rel(&relative_to(ctx.workspace_root, path).to_string_lossy()) == table_rel
        });
        if !in_scope {
            return Ok(violations);
        }

        let Some(routes) = parse_table_routes(ctx.workspace_root, &table_rel, &mut violations)
        else {
            return Ok(violations);
        };

        check_parity_coverage(
            ctx.workspace_root,
            cfg,
            &table_rel,
            &routes,
            &mut violations,
        )?;
        check_bench_coverage(
            ctx.workspace_root,
            cfg,
            &table_rel,
            &routes,
            &mut violations,
        )?;
        Ok(violations)
    }
}

fn normalize_rel(raw: &str) -> String {
    raw.replace('\\', "/")
}

fn check_out_of_table_selection(
    ctx: &Context<'_>,
    cfg: &DspKernelRoutesThreshold,
    scoped_files: &[std::path::PathBuf],
) -> Result<Vec<Violation>> {
    let src_dir = normalize_rel(&cfg.crate_src_dir);
    let route_dir = normalize_rel(&cfg.route_dir);
    let mut violations = Vec::new();

    for path in scoped_files {
        let rel = normalize_rel(&relative_to(ctx.workspace_root, path).to_string_lossy());
        if !rel.starts_with(src_dir.as_str())
            || rel.starts_with(route_dir.as_str())
            || rel.ends_with("/tests.rs")
            || rel.contains("/tests/")
            || rel.contains("/benches/")
        {
            continue;
        }
        let content = fs::read_to_string(path)?;
        for (line, pattern) in scan_source(&content, &cfg.selection_patterns) {
            violations.push(
                Violation::deny(
                    consts::ID,
                    format!("{rel}:{line}"),
                    format!(
                        "backend selection `{pattern}` outside `{route_dir}` in production code"
                    ),
                )
                .with_explanation(consts::SELECTION_EXPLANATION.into()),
            );
        }
    }
    Ok(violations)
}

fn parse_table_routes(
    workspace_root: &Path,
    table_rel: &str,
    violations: &mut Vec<Violation>,
) -> Option<BTreeSet<String>> {
    let table_path = workspace_root.join(table_rel);
    let Ok(content) = fs::read_to_string(&table_path) else {
        violations.push(Violation::deny(
            consts::ID,
            table_rel.to_owned(),
            format!("missing DSP route table `{table_rel}`"),
        ));
        return None;
    };

    let Ok(file) = parse_file(&content) else {
        violations.push(Violation::deny(
            consts::ID,
            table_rel.to_owned(),
            format!("failed to parse DSP route table `{table_rel}`"),
        ));
        return None;
    };

    let mut routes = BTreeSet::new();
    collect_routes_from_items(&file.items, &mut routes);
    if routes.is_empty() {
        violations.push(Violation::deny(
            consts::ID,
            table_rel.to_owned(),
            format!("no routed kernels declared in `{table_rel}`"),
        ));
        return None;
    }
    Some(routes)
}

fn collect_routes_from_items(items: &[Item], out: &mut BTreeSet<String>) {
    for item in items {
        match item {
            Item::Mod(item_mod) => {
                if let Some((_, inner)) = &item_mod.content {
                    collect_routes_from_items(inner, out);
                }
            }
            Item::Macro(item_macro) => {
                let name = item_macro
                    .mac
                    .path
                    .segments
                    .last()
                    .map(|segment| segment.ident.to_string());
                if matches!(
                    name.as_deref(),
                    Some("routes" | "dispatch_routes" | "type_routes")
                ) {
                    extract_table_entries(item_macro.mac.tokens.clone(), out);
                } else {
                    collect_routes_from_stream(item_macro.mac.tokens.clone(), out);
                }
            }
            _ => {}
        }
    }
}

fn collect_routes_from_stream(stream: TokenStream, out: &mut BTreeSet<String>) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut index = 0;
    while let Some(tree) = trees.get(index) {
        if let TokenTree::Ident(ident) = tree
            && matches!(
                ident.to_string().as_str(),
                "routes" | "dispatch_routes" | "type_routes"
            )
            && matches!(trees.get(index + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!')
            && let Some(TokenTree::Group(group)) = trees.get(index + 2)
        {
            extract_table_entries(group.stream(), out);
            index += 3;
            continue;
        }
        if let TokenTree::Group(group) = tree {
            collect_routes_from_stream(group.stream(), out);
        }
        index += 1;
    }
}

fn extract_table_entries(stream: TokenStream, out: &mut BTreeSet<String>) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut index = 0;
    while let Some(tree) = trees.get(index) {
        match tree {
            TokenTree::Punct(punct) if punct.as_char() == '@' => {
                index += 2;
            }
            TokenTree::Punct(punct) if punct.as_char() == '$' => {
                index = skip_macro_var(&trees, index);
            }
            TokenTree::Ident(ident) if is_entry_header(trees.get(index + 1)) => {
                out.insert(ident.to_string());
                index = skip_to_body_end(&trees, index + 1);
            }
            _ => {
                index += 1;
            }
        }
    }
}

fn skip_macro_var(trees: &[TokenTree], start: usize) -> usize {
    let mut next = start + 1;
    if let Some(TokenTree::Group(_)) = trees.get(next) {
        next += 1;
        if matches!(trees.get(next), Some(TokenTree::Punct(p)) if matches!(p.as_char(), '*' | '+' | '?'))
        {
            next += 1;
        }
    } else if matches!(trees.get(next), Some(TokenTree::Ident(_))) {
        next += 1;
    }
    next
}

fn is_entry_header(next: Option<&TokenTree>) -> bool {
    matches!(next, Some(TokenTree::Group(_)))
}

fn skip_to_body_end(trees: &[TokenTree], start: usize) -> usize {
    let mut index = start;
    while let Some(tree) = trees.get(index) {
        if let TokenTree::Group(group) = tree
            && group.delimiter() == Delimiter::Brace
        {
            return index + 1;
        }
        index += 1;
    }
    index
}

fn collect_rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn check_parity_coverage(
    workspace_root: &Path,
    cfg: &DspKernelRoutesThreshold,
    table_rel: &str,
    routes: &BTreeSet<String>,
    violations: &mut Vec<Violation>,
) -> Result<()> {
    let route_dir = normalize_rel(&cfg.route_dir);
    let src_dir = workspace_root.join(&cfg.crate_src_dir);
    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files)?;
    if let Some(crate_root) = src_dir.parent() {
        collect_rs_files(&crate_root.join("tests"), &mut files)?;
    }

    let mut tested = BTreeSet::new();
    for path in files {
        let rel = normalize_rel(&relative_to(workspace_root, &path).to_string_lossy());
        if rel.starts_with(route_dir.as_str()) {
            continue;
        }
        let content = fs::read_to_string(&path)?;
        if is_test_file(&rel) {
            for line in content.lines() {
                collect_routes_calls(strip_line_comment(line), &mut tested);
            }
            continue;
        }
        let Ok(file) = parse_file(&content) else {
            continue;
        };
        let mut ranges = Vec::new();
        collect_test_ranges(&file.items, &mut ranges);
        if ranges.is_empty() {
            continue;
        }
        for (idx, line) in content.lines().enumerate() {
            let line_num = idx + 1;
            if ranges.iter().any(|&(s, e)| line_num >= s && line_num <= e) {
                collect_routes_calls(strip_line_comment(line), &mut tested);
            }
        }
    }

    for route in routes {
        if !tested.contains(route) {
            violations.push(Violation::deny(
                consts::ID,
                format!("{table_rel}:{route}"),
                format!("routed kernel `{route}` has no parity test calling `{route}::routes()`"),
            ));
        }
    }
    Ok(())
}

fn check_bench_coverage(
    workspace_root: &Path,
    cfg: &DspKernelRoutesThreshold,
    table_rel: &str,
    routes: &BTreeSet<String>,
    violations: &mut Vec<Violation>,
) -> Result<()> {
    let bench_root = workspace_root.join(&cfg.bench_dir);
    let mut files = Vec::new();
    collect_rs_files(&bench_root, &mut files)?;

    let mut benched = BTreeSet::new();
    for path in files {
        let rel = normalize_rel(&relative_to(workspace_root, &path).to_string_lossy());
        let content = fs::read_to_string(&path)?;
        for (idx, line) in content.lines().enumerate() {
            let code = strip_line_comment(line);
            collect_routes_calls(code, &mut benched);
            if line_includes_src(code) {
                violations.push(Violation::deny(
                    consts::ID,
                    format!("{rel}:{}", idx + 1),
                    "benchmark includes `src/` directly instead of measuring `kithara_dsp::routes`",
                ));
            }
        }
    }

    for route in routes {
        if !benched.contains(route) {
            violations.push(Violation::deny(
                consts::ID,
                format!("{table_rel}:{route}"),
                format!("routed kernel `{route}` has no benchmark row calling `{route}::routes()`"),
            ));
        }
    }
    Ok(())
}

fn is_test_file(rel: &str) -> bool {
    rel.ends_with("/tests.rs") || rel.contains("/tests/") || rel.starts_with("tests/")
}

fn collect_routes_calls(code: &str, out: &mut BTreeSet<String>) {
    for (pos, _) in code.match_indices("::routes") {
        let Some(rest) = code.get(pos + "::routes".len()..) else {
            continue;
        };
        if !rest.trim_start().starts_with('(') {
            continue;
        }
        let Some(prefix) = code.get(..pos) else {
            continue;
        };
        let prefix = prefix.trim_end();
        let ident_start = prefix
            .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .map_or(0, |idx| idx + 1);
        if let Some(ident) = prefix.get(ident_start..)
            && !ident.is_empty()
        {
            out.insert(ident.to_owned());
        }
    }
}

fn line_includes_src(code: &str) -> bool {
    let normalized = code.replace('\\', "/");
    (normalized.contains("include!") || normalized.contains("path"))
        && (normalized.contains("../src")
            || normalized.contains("/src/")
            || normalized.contains("\"src/"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use anyhow::Result;
    use cargo_metadata::MetadataCommand;
    use kithara_devtools_context::common::scope::Scope;
    use tempfile::tempdir;

    use super::DspKernelRoutes;
    use crate::{
        checks::{Check, Context},
        config::{ArchConfig, DspKernelRoutesThreshold},
    };

    fn fixture_config() -> ArchConfig {
        let mut config = ArchConfig::default();
        config.thresholds.dsp_kernel_routes = DspKernelRoutesThreshold {
            enabled: true,
            crate_src_dir: "crates/dsp/src/".to_owned(),
            route_dir: "crates/dsp/src/route/".to_owned(),
            route_table: "crates/dsp/src/route/table.rs".to_owned(),
            bench_dir: "crates/dsp/benches/".to_owned(),
            selection_patterns: vec![
                "Level::new".to_owned(),
                "Level::fallback".to_owned(),
                "dispatch!".to_owned(),
                "platform::".to_owned(),
                "as platform".to_owned(),
            ],
        };
        config
    }

    fn write_workspace(
        root: &std::path::Path,
        extra_prod: &str,
        test_body: &str,
        bench_body: &str,
    ) -> Result<()> {
        for dir in ["crates/dsp/src/route", "crates/dsp/benches"] {
            fs::create_dir_all(root.join(dir))?;
        }
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=[\"crates/dsp\"]\nresolver=\"2\"\n",
        )?;
        fs::write(
            root.join("crates/dsp/Cargo.toml"),
            "[package]\nname=\"dsp\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
        )?;
        fs::write(
            root.join("crates/dsp/src/route/table.rs"),
            r#"
macro_rules! vector_routes {
    ($($mode:tt)*) => {
        crate::route::routes! { $($mode)*
            ramp(out: &mut [f32]) -> usize {
                simd: crate::ramp_kernel;
                entry: crate::ramp;
                targets: [Simd, Simd, Simd];
            }
        }
    };
}

macro_rules! dispatch_routes {
    ($($mode:tt)*) => {
        crate::route::dispatch_routes! { $($mode)*
            first_quiet[P: AsRef<[f32]>](planes: &[P]) -> usize
            => (planes: &[&[f32]]) -> usize {
                simd: crate::quiet_kernel;
                entry: crate::first_quiet::<&[f32]>;
                targets: [Simd, Simd, Simd];
            }
        }
    };
}

mod spectrum_items {
    macro_rules! spectrum_stateful {
        ($($mode:tt)*) => {
            crate::route::type_routes! { $($mode)*
                fft_dft {
                    runner: crate::FftRunner;
                    kernel: fn(&mut crate::FftRunner) -> ();
                    entry: crate::FftRunner::run_entry;
                    targets: [Platform, Simd, Simd];
                }
            }
        };
    }
}
"#,
        )?;
        fs::write(
            root.join("crates/dsp/src/lib.rs"),
            format!(
                "pub mod route;\n{extra_prod}\n#[cfg(test)]\nmod tests {{\n    fn allow_fallback() {{ let _ = Level::fallback(); }}\n    {test_body}\n}}\n"
            ),
        )?;
        fs::write(
            root.join("crates/dsp/benches/kernels.rs"),
            format!("{bench_body}\n"),
        )?;
        Ok(())
    }

    fn run_check(root: &std::path::Path) -> Result<Vec<String>> {
        let metadata = MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .no_deps()
            .exec()?;
        let config = fixture_config();
        let scope = Scope::default();
        let ctx = Context::new(&config, &metadata, root, &scope);
        Ok(DspKernelRoutes
            .run(&ctx)?
            .into_iter()
            .map(|v| format!("{} :: {}", v.key, v.message))
            .collect())
    }

    #[test]
    fn clean_fixture_passes_all_subchecks() -> Result<()> {
        let dir = tempdir()?;
        write_workspace(
            dir.path(),
            "pub fn ok() {}",
            "fn p() { let _ = (table::ramp::routes(), table::first_quiet::routes(), table::fft_dft::routes()); }",
            "fn b() { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }",
        )?;
        assert!(run_check(dir.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn catches_out_of_table_selection_and_missing_parity_and_bench_and_src_includes() -> Result<()>
    {
        let dir = tempdir()?;
        write_workspace(
            dir.path(),
            "pub fn bad() { let _ = Level::new(); }",
            "fn p() { let _ = table::ramp::routes(); }",
            "include!(\"../src/internal.rs\");\nfn b() { let _ = dsp::routes::ramp::routes(); }",
        )?;
        let report = run_check(dir.path())?.join("\n");
        assert!(report.contains("crates/dsp/src/lib.rs:2"), "{report}");
        assert!(
            report.contains("first_quiet` has no parity test"),
            "{report}"
        );
        assert!(report.contains("fft_dft` has no parity test"), "{report}");
        assert!(
            report.contains("first_quiet` has no benchmark row"),
            "{report}"
        );
        assert!(report.contains("fft_dft` has no benchmark row"), "{report}");
        assert!(
            report.contains("crates/dsp/benches/kernels.rs:1"),
            "{report}"
        );
        Ok(())
    }
}
