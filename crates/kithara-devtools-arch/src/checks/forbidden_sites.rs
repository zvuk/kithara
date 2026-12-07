use std::collections::BTreeSet;

use anyhow::{Context as _, Result};
use kithara_devtools_context::common::scope::package_for_path;
use kithara_devtools_ratchet::{
    exclude::{attrs_are_test_only, attrs_have_test_marker, cfg_test_byte_ranges},
    violation::Violation,
    walker::relative_to,
};
use syn::Attribute;

use super::{Check, Context};
use crate::config::ArchConfig;

pub(crate) mod consts {
    pub(crate) const ID: &str = "forbidden_sites";
}

pub(crate) struct ForbiddenSites;

impl Check<ArchConfig> for ForbiddenSites {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.forbidden_sites;
        Ok(
            configured_pattern_sites(ctx, &cfg.patterns, &cfg.allowed_files, &cfg.exempt_crates)?
                .into_iter()
                .map(|site| {
                    Violation::deny(
                        self.id(),
                        site.location,
                        format!("forbidden source fragment `{}`", site.pattern),
                    )
                })
                .collect(),
        )
    }
}

pub(super) struct PatternSite {
    pub(super) location: String,
    pub(super) pattern: String,
}

pub(super) struct Source {
    pub(super) path: String,
    pub(super) content: String,
}

pub(super) fn configured_pattern_sites(
    ctx: &Context<'_>,
    patterns: &[String],
    allowed_files: &[String],
    exempt_crates: &[String],
) -> Result<Vec<PatternSite>> {
    if patterns.is_empty() {
        return Ok(Vec::new());
    }
    let mut sites = Vec::new();
    for source in production_sources(ctx, allowed_files, exempt_crates)? {
        sites.extend(
            scan_source(&source.content, patterns)
                .into_iter()
                .map(|(line, pattern)| PatternSite {
                    pattern,
                    location: format!("{}:{line}", source.path),
                }),
        );
    }
    Ok(sites)
}

pub(super) fn production_sources(
    ctx: &Context<'_>,
    allowed_files: &[String],
    exempt_crates: &[String],
) -> Result<Vec<Source>> {
    let exempt: BTreeSet<&str> = exempt_crates.iter().map(String::as_str).collect();
    let allowed: BTreeSet<&str> = allowed_files.iter().map(String::as_str).collect();
    let mut sources = Vec::new();

    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let rel = relative_to(ctx.workspace_root, path);
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if is_test_or_bench_path(&rel_str)
            || rel.file_name().and_then(|file| file.to_str()) == Some("tests.rs")
            || package_for_path(ctx.metadata, path)
                .is_some_and(|package| exempt.contains(package.name.as_str()))
            || allowed.contains(rel_str.as_str())
        {
            continue;
        }
        sources.push(Source {
            content: ctx
                .scan
                .source(path)
                .with_context(|| format!("read {}", path.display()))?
                .as_ref()
                .clone(),
            path: rel_str,
        });
    }
    Ok(sources)
}

pub(super) fn scan_source(content: &str, patterns: &[String]) -> Vec<(usize, String)> {
    if !patterns
        .iter()
        .any(|pattern| content.contains(pattern.as_str()))
    {
        return Vec::new();
    }
    let Some(test_ranges) = cfg_test_byte_ranges(content) else {
        return Vec::new();
    };

    let mut hits = Vec::new();
    let mut offset = 0;
    for (idx, raw_line) in content.split_inclusive('\n').enumerate() {
        let line_start = offset;
        offset += raw_line.len();
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let code = strip_line_comment(line);
        let Some(pattern) = patterns.iter().find(|pattern| {
            code.match_indices(pattern.as_str()).any(|(pos, _)| {
                let start = line_start + pos;
                let end = start + pattern.len();
                !test_ranges
                    .iter()
                    .any(|range| range.start <= start && end <= range.end)
            })
        }) else {
            continue;
        };
        hits.push((idx + 1, pattern.clone()));
    }
    hits
}

pub(super) fn is_test_or_bench_path(rel_str: &str) -> bool {
    rel_str.starts_with("tests/") || rel_str.contains("/tests/") || rel_str.contains("/benches/")
}

pub(super) fn attrs_indicate_test(attrs: &[Attribute]) -> bool {
    attrs_are_test_only(attrs) || attrs_have_test_marker(attrs)
}

pub(super) fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_string = false;
    let mut prev_backslash = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !in_string && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return &line[..i];
        }
        if b == b'"' && !prev_backslash {
            in_string = !in_string;
        }
        prev_backslash = b == b'\\' && !prev_backslash;
        i += 1;
    }
    line
}

#[cfg(test)]
mod tests {
    use kithara_devtools_context::common::scope::Scope;

    use super::ForbiddenSites;
    use crate::{
        config::ArchConfig,
        testing::{run_check, workspace},
    };

    #[test]
    fn empty_sites_are_neutral_and_configured_sites_respect_owner_exemptions() {
        let (_directory, metadata) = workspace();
        let mut config = ArchConfig::default();
        assert!(run_check(&ForbiddenSites, &config, &metadata, Scope::default()).is_empty());
        config.thresholds.forbidden_sites.patterns = vec!["Restricted::new".into()];
        let findings = run_check(&ForbiddenSites, &config, &metadata, Scope::default());
        assert_eq!(findings.len(), 1);
        assert!(findings[0].key.starts_with("client/src/lib.rs:"));
        config.thresholds.forbidden_sites.allowed_files = vec!["client/src/lib.rs".into()];
        assert!(run_check(&ForbiddenSites, &config, &metadata, Scope::default()).is_empty());
        config.thresholds.forbidden_sites.allowed_files.clear();
        config.thresholds.forbidden_sites.exempt_crates = vec!["client".into()];
        assert!(run_check(&ForbiddenSites, &config, &metadata, Scope::default()).is_empty());
    }
}
