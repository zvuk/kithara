use std::{fs, path::Path};

use anyhow::{Context as _, Result, bail};
use cargo_metadata::Metadata;
use kithara_devtools_ratchet::{
    violation::Violation,
    walker::{compile_globs, matches_any_segmented, relative_to},
};

use super::{Check, Context};
use crate::config::ReadmeShapeConfig;

pub(crate) mod consts {
    pub(crate) const ID: &str = "readme_shape";
}

pub(crate) struct ReadmeShape;

/// The manifest facts a crate README must agree with.
struct Package {
    license: Option<String>,
    name: String,
    published: bool,
}

impl Check<crate::config::StyleConfig> for ReadmeShape {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.readme_shape;
        if cfg.include_globs.is_empty() {
            return Ok(Vec::new());
        }
        let mut violations = Vec::new();
        for path in ctx.scan.text_files(ctx.scope)?.iter() {
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");
            if !selected(cfg, &rel) {
                continue;
            }
            let Some(src) = ctx.scan.source(path) else {
                continue;
            };
            let package = package(path, ctx.metadata)?;
            violations.extend(scan_content(cfg, &rel, &src, &package));
        }
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }

    fn policy(&self) -> kithara_devtools_ratchet::ScanPolicy {
        kithara_devtools_ratchet::ScanPolicy::Unfiltered
    }
}

/// Whether the shape contract covers this document.
fn selected(cfg: &ReadmeShapeConfig, rel: &str) -> bool {
    let path = Path::new(rel);
    matches_any_segmented(&compile_globs(&cfg.include_globs), path)
        && !matches_any_segmented(&compile_globs(&cfg.exclude_paths), path)
}

fn package(readme: &Path, metadata: &Metadata) -> Result<Package> {
    let readme = fs::canonicalize(readme)
        .with_context(|| format!("resolve selected README: {}", readme.display()))?;
    let mut packages = metadata.workspace_packages().into_iter().filter(|package| {
        package
            .manifest_path
            .parent()
            .zip(package.readme.as_ref())
            .is_some_and(|(directory, declared)| {
                fs::canonicalize(directory.join(declared)).is_ok_and(|declared| declared == readme)
            })
    });
    let package = packages.next().with_context(|| {
        format!(
            "selected README is not declared by a workspace package: {}",
            readme.display()
        )
    })?;
    if let Some(other) = packages.next() {
        bail!(
            "selected README is declared by multiple workspace packages: {} ({}, {})",
            readme.display(),
            package.manifest_path,
            other.manifest_path
        );
    }
    Ok(Package {
        license: package.license.clone(),
        name: package.name.to_string(),
        published: package
            .publish
            .as_ref()
            .is_none_or(|registries| !registries.is_empty()),
    })
}

fn scan_content(
    cfg: &ReadmeShapeConfig,
    rel: &str,
    src: &str,
    package: &Package,
) -> Vec<Violation> {
    let document = Document::parse(src);
    let mut violations = Vec::new();
    violations.extend(header_violations(cfg, rel, &document, package));
    violations.extend(title_violations(rel, &document, package));
    violations.extend(lead_violations(rel, &document));
    violations.extend(section_violations(cfg, rel, &document));
    violations
}

fn header_violations(
    cfg: &ReadmeShapeConfig,
    rel: &str,
    document: &Document<'_>,
    package: &Package,
) -> Vec<Violation> {
    let mut violations = Vec::new();
    if let Some(marker) = &cfg.header_marker
        && !document.preamble.contains(marker)
    {
        violations.push(Violation::deny(
            consts::ID,
            format!("{rel}:header"),
            format!("{rel} header carries no configured marker `{marker}`"),
        ));
    }
    if cfg.registry_badges {
        violations.extend(registry_violations(rel, document, package));
    }
    if cfg.license_badge
        && !package
            .license
            .as_deref()
            .is_some_and(|license| document.preamble.contains(&license_badge(license)))
    {
        let license = package.license.as_deref().unwrap_or("(none declared)");
        violations.push(Violation::deny(
            consts::ID,
            format!("{rel}:badge:license"),
            format!("{rel} header carries no `{license}` license badge matching its manifest"),
        ));
    }
    if cfg.portable_header && document.preamble.contains("../") {
        violations.push(Violation::deny(
            consts::ID,
            format!("{rel}:header:escape"),
            format!("{rel} header reaches outside the package with `../`"),
        ));
    }
    violations
}

fn registry_violations(rel: &str, document: &Document<'_>, package: &Package) -> Vec<Violation> {
    let mut violations = Vec::new();
    for (marker, badge) in registry_badges(&package.name) {
        let present = document.preamble.contains(&marker);
        if package.published && !present {
            violations.push(Violation::deny(
                consts::ID,
                format!("{rel}:badge:{badge}"),
                format!("{rel} is published and its header carries no {badge} badge"),
            ));
        } else if !package.published && present {
            violations.push(Violation::deny(
                consts::ID,
                format!("{rel}:badge:{badge}"),
                format!("{rel} is `publish = false` and its header advertises a {badge} page"),
            ));
        }
    }
    violations
}

/// The shields.io spelling of an SPDX expression: a dual license reads as a
/// slash, and every literal hyphen is doubled.
fn license_badge(license: &str) -> String {
    let escaped = license.replace('-', "--").replace(" OR ", "%2F");
    format!("badge/license-{escaped}-")
}

fn registry_badges(name: &str) -> [(String, &'static str); 2] {
    [
        (format!("crates.io/crates/{name}"), "crates.io"),
        (format!("docs.rs/{name}/badge.svg"), "docs.rs"),
    ]
}

fn title_violations(rel: &str, document: &Document<'_>, package: &Package) -> Vec<Violation> {
    let mut violations = Vec::new();
    match document.title {
        None => violations.push(Violation::deny(
            consts::ID,
            format!("{rel}:title"),
            format!("{rel} has no `# ` title"),
        )),
        Some(title) if title != package.name => violations.push(Violation::deny(
            consts::ID,
            format!("{rel}:title"),
            format!(
                "{rel} is titled `{title}`, not the package name `{}`",
                package.name
            ),
        )),
        Some(_) => {}
    }
    violations
}

fn lead_violations(rel: &str, document: &Document<'_>) -> Vec<Violation> {
    if document.has_lead {
        return Vec::new();
    }
    vec![Violation::deny(
        consts::ID,
        format!("{rel}:lead"),
        format!("{rel} states no role between its title and its first section"),
    )]
}

fn section_violations(
    cfg: &ReadmeShapeConfig,
    rel: &str,
    document: &Document<'_>,
) -> Vec<Violation> {
    let mut violations = Vec::new();
    if cfg.sections.is_empty() {
        return violations;
    }
    let mut previous = None;
    for section in &document.sections {
        let Some(rank) = cfg.sections.iter().position(|known| known == section) else {
            violations.push(Violation::deny(
                consts::ID,
                format!("{rel}:section:{section}"),
                format!(
                    "{rel} carries the top-level section `{section}`; the template allows {}, and anything else nests under one of them as `###`",
                    cfg.sections.join(", ")
                ),
            ));
            continue;
        };
        if previous.is_some_and(|previous| rank <= previous) {
            violations.push(Violation::deny(
                consts::ID,
                format!("{rel}:order:{section}"),
                format!(
                    "{rel} places `{section}` out of template order ({})",
                    cfg.sections.join(" -> ")
                ),
            ));
        }
        previous = Some(rank);
    }
    violations
}

/// The three parts of a crate README the template constrains: what stands
/// above the title, the title itself, and the top-level sections under it.
struct Document<'a> {
    title: Option<&'a str>,
    preamble: String,
    sections: Vec<&'a str>,
    has_lead: bool,
}

impl<'a> Document<'a> {
    fn parse(src: &'a str) -> Self {
        let mut document = Self {
            title: None,
            preamble: String::new(),
            sections: Vec::new(),
            has_lead: false,
        };
        let mut fenced = false;
        for line in src.lines() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
                continue;
            }
            if fenced {
                continue;
            }
            if let Some(title) = line.strip_prefix("# ") {
                if document.title.is_none() {
                    document.title = Some(title.trim());
                }
                continue;
            }
            if let Some(section) = line.strip_prefix("## ") {
                document.sections.push(section.trim());
                continue;
            }
            if document.title.is_none() {
                document.preamble.push_str(line);
                document.preamble.push('\n');
            } else if document.sections.is_empty() && !line.trim().is_empty() {
                document.has_lead = true;
            }
        }
        document
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use cargo_metadata::MetadataCommand;
    use tempfile::{TempDir, tempdir};

    use super::*;

    fn readme_workspace(member_readme: &str) -> (TempDir, Metadata) {
        let workspace = tempdir().expect("workspace");
        for (directory, name, license, publish, readme) in [
            ("", "root-package", "MIT", false, "docs/README.md"),
            ("packages/member", "member", "MPL-2.0", true, member_readme),
        ] {
            let directory = workspace.path().join(directory);
            fs::create_dir_all(directory.join("src")).expect("source directory");
            fs::write(directory.join("src/lib.rs"), "").expect("package source");
            let readme_path = directory.join(readme);
            fs::create_dir_all(readme_path.parent().expect("README directory"))
                .expect("README directory");
            fs::write(readme_path, "Fixture").expect("package README");
            let mut manifest = format!(
                "[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\nlicense='{license}'\npublish={publish}\nreadme='{readme}'\n"
            );
            if name == "root-package" {
                manifest.push_str("[workspace]\nmembers=['packages/member']\n");
            }
            fs::write(directory.join("Cargo.toml"), manifest).expect("package manifest");
        }
        let metadata = MetadataCommand::new()
            .current_dir(workspace.path())
            .manifest_path(workspace.path().join("Cargo.toml"))
            .no_deps()
            .exec()
            .expect("workspace metadata");
        (workspace, metadata)
    }

    #[test]
    fn custom_readmes_use_their_declaring_packages_metadata() {
        let (_workspace, metadata) = readme_workspace("docs/README.md");
        let root = metadata.workspace_root.as_std_path();
        for (path, name, license, published) in [
            ("docs/README.md", "root-package", "MIT", false),
            ("packages/member/docs/README.md", "member", "MPL-2.0", true),
        ] {
            let found = package(&root.join(path), &metadata).expect("declared README owner");
            assert_eq!(found.name, name);
            assert_eq!(found.license, Some(license.to_owned()));
            assert_eq!(found.published, published);
        }
    }

    #[test]
    fn unrelated_nested_readme_does_not_borrow_package_metadata() {
        let (_workspace, metadata) = readme_workspace("docs/README.md");
        let readme = metadata.workspace_root.join("docs/guide/README.md");
        fs::create_dir_all(readme.parent().expect("guide directory")).expect("guide directory");
        fs::write(&readme, "Guide").expect("unrelated README");
        let error = package(readme.as_std_path(), &metadata)
            .err()
            .expect("unrelated README is not the package README");
        assert!(error.to_string().contains("not declared"));
        assert!(error.to_string().contains(readme.as_str()));
    }

    #[test]
    fn readme_declared_outside_package_uses_its_declaring_owner() {
        let (_workspace, metadata) = readme_workspace("../../shared/docs/../README.md");
        let readme = metadata.workspace_root.join("shared/README.md");
        let found = package(readme.as_std_path(), &metadata).expect("declared outside README");
        assert_eq!(found.name, "member");
        assert_eq!(found.license, Some("MPL-2.0".to_owned()));
        assert!(found.published);
    }

    #[test]
    fn readme_declared_by_multiple_packages_is_an_error() {
        let (_workspace, metadata) = readme_workspace("../../docs/README.md");
        let readme = metadata.workspace_root.join("docs/README.md");
        let error = package(readme.as_std_path(), &metadata)
            .err()
            .expect("shared README has no single metadata owner");
        let error = error.to_string();
        assert!(error.contains("multiple workspace packages"));
        assert!(error.contains(readme.as_str()));
        assert!(error.contains(metadata.workspace_root.join("Cargo.toml").as_str()));
        assert!(
            error.contains(
                metadata
                    .workspace_root
                    .join("packages/member/Cargo.toml")
                    .as_str()
            )
        );
    }

    fn config() -> ReadmeShapeConfig {
        toml::from_str(
            "include_globs=['crates/*/README.md']\nsections=['Usage','Key Types','Features','Integration']\nheader_marker='logo.svg'\nregistry_badges=true\nlicense_badge=true\nportable_header=true\n"
        ).expect("configured README contract")
    }

    fn published() -> Package {
        Package {
            license: Some("MIT OR Apache-2.0".to_string()),
            name: "kithara-demo".to_string(),
            published: true,
        }
    }

    fn private() -> Package {
        Package {
            published: false,
            ..published()
        }
    }

    fn forked() -> Package {
        Package {
            license: Some("MPL-2.0".to_string()),
            ..published()
        }
    }

    fn header(package: &Package) -> String {
        let mut header = String::from(
            "<img src=\"https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg\" alt=\"kithara\" width=\"300\">\n\n",
        );
        if package.published {
            header.push_str("[![crates.io](https://img.shields.io/crates/v/kithara-demo.svg)](https://crates.io/crates/kithara-demo)\n");
            header.push_str("[![docs.rs](https://docs.rs/kithara-demo/badge.svg)](https://docs.rs/kithara-demo)\n");
        }
        header.push_str("[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)\n\n");
        header
    }

    fn readme(package: &Package, body: &str) -> String {
        format!(
            "{}# kithara-demo\n\nWhat the crate is.\n\n{body}",
            header(package)
        )
    }

    fn scan(package: &Package, src: &str) -> Vec<Violation> {
        scan_content(&config(), "crates/kithara-demo/README.md", src, package)
    }

    fn keys(package: &Package, src: &str) -> Vec<String> {
        scan(package, src)
            .into_iter()
            .map(|violation| violation.key)
            .collect()
    }

    #[test]
    fn a_readme_on_the_template_is_silent() {
        let src = readme(
            &published(),
            "## Usage\n\nHow.\n\n## Key Types\n\n- `Demo`\n\n## Integration\n\nWho.\n",
        );

        assert!(scan(&published(), &src).is_empty());
    }

    #[test]
    fn a_published_crate_without_registry_badges_is_denied() {
        let src = readme(&private(), "## Usage\n\nHow.\n");

        let keys = keys(&published(), &src);

        assert!(keys.iter().any(|key| key.ends_with(":badge:crates.io")));
        assert!(keys.iter().any(|key| key.ends_with(":badge:docs.rs")));
    }

    #[test]
    fn a_private_crate_advertising_a_registry_page_is_denied() {
        let src = readme(&published(), "## Usage\n\nHow.\n");

        let violations = scan(&private(), &src);

        assert_eq!(violations.len(), 2);
        assert!(violations[0].message.contains("publish = false"));
    }

    #[test]
    fn a_license_badge_that_is_not_the_manifest_license_is_denied() {
        let src = readme(&published(), "## Usage\n\nHow.\n");

        let violations = scan(&forked(), &src);

        assert_eq!(violations.len(), 1);
        assert_eq!(
            violations[0].key,
            "crates/kithara-demo/README.md:badge:license"
        );
        assert!(violations[0].message.contains("MPL-2.0"));
    }

    #[test]
    fn a_header_that_reaches_outside_the_package_is_denied() {
        let src = readme(&published(), "## Usage\n\nHow.\n").replace(
            "https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg",
            "../../logo.svg",
        );

        let violations = scan(&published(), &src);

        assert_eq!(violations.len(), 1);
        assert_eq!(
            violations[0].key,
            "crates/kithara-demo/README.md:header:escape"
        );
    }

    #[test]
    fn a_relative_link_below_the_header_is_left_alone() {
        let src = readme(
            &published(),
            "## Usage\n\nSee [tooling](../../docs/guides/tooling.md).\n",
        );

        assert!(scan(&published(), &src).is_empty());
    }

    #[test]
    fn a_dual_license_reads_as_a_slash_in_the_badge() {
        assert_eq!(
            license_badge("MIT OR Apache-2.0"),
            "badge/license-MIT%2FApache--2.0-"
        );
        assert_eq!(license_badge("MPL-2.0"), "badge/license-MPL--2.0-");
    }

    #[test]
    fn a_readme_without_the_shared_header_is_denied() {
        let src = "# kithara-demo\n\nWhat the crate is.\n\n## Usage\n\nHow.\n";

        let keys = keys(&published(), src);

        assert!(keys.iter().any(|key| key.ends_with(":header")));
    }

    #[test]
    fn a_title_that_is_not_the_package_name_is_denied() {
        let src = readme(&published(), "## Usage\n\nHow.\n").replace("# kithara-demo", "# Demo");

        let violations = scan(&published(), &src);

        assert_eq!(violations.len(), 1);
        assert!(violations[0].message.contains("not the package name"));
    }

    #[test]
    fn a_readme_that_states_no_role_is_denied() {
        let src = format!(
            "{}# kithara-demo\n\n## Usage\n\nHow.\n",
            header(&published())
        );

        let violations = scan(&published(), &src);

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].key, "crates/kithara-demo/README.md:lead");
    }

    #[test]
    fn a_section_outside_the_template_is_denied() {
        let src = readme(&published(), "## Usage\n\nHow.\n\n## Backends\n\nWhich.\n");

        let violations = scan(&published(), &src);

        assert_eq!(violations.len(), 1);
        assert_eq!(
            violations[0].key,
            "crates/kithara-demo/README.md:section:Backends"
        );
    }

    #[test]
    fn template_sections_out_of_order_are_denied() {
        let src = readme(&published(), "## Integration\n\nWho.\n\n## Usage\n\nHow.\n");

        let violations = scan(&published(), &src);

        assert_eq!(violations.len(), 1);
        assert_eq!(
            violations[0].key,
            "crates/kithara-demo/README.md:order:Usage"
        );
    }

    #[test]
    fn a_repeated_template_section_is_denied() {
        let src = readme(&published(), "## Usage\n\nHow.\n\n## Usage\n\nAgain.\n");

        let violations = scan(&published(), &src);

        assert_eq!(violations.len(), 1);
        assert_eq!(
            violations[0].key,
            "crates/kithara-demo/README.md:order:Usage"
        );
    }

    #[test]
    fn a_heading_inside_a_fence_is_not_a_section() {
        let src = readme(
            &published(),
            "## Usage\n\n```toml\n## Backends\n```\n\n## Integration\n\nWho.\n",
        );

        assert!(scan(&published(), &src).is_empty());
    }

    #[test]
    fn a_subsection_carries_content_outside_the_template() {
        let src = readme(
            &published(),
            "## Usage\n\nHow.\n\n### Backends\n\nWhich.\n\n## Integration\n\nWho.\n",
        );

        assert!(scan(&published(), &src).is_empty());
    }

    #[test]
    fn the_contract_covers_crate_readmes_only() {
        assert!(selected(&config(), "crates/kithara-demo/README.md"));
        assert!(!selected(&config(), "crates/kithara-demo/ARCHITECTURE.md"));
        assert!(!selected(&config(), "docs/README.md"));
        assert!(!selected(
            &config(),
            "crates/kithara-demo/src/sub/README.md"
        ));
    }

    fn workspace_findings(settings: ReadmeShapeConfig) -> Vec<Violation> {
        let (directory, metadata) = readme_workspace("docs/README.md");
        for package in &metadata.packages {
            let manifest = fs::read_to_string(&package.manifest_path).expect("package manifest");
            let manifest = manifest
                .lines()
                .filter(|line| !line.starts_with("license="))
                .collect::<Vec<_>>()
                .join("\n");
            fs::write(&package.manifest_path, manifest).expect("unlicensed manifest");
            let readme = package
                .manifest_path
                .parent()
                .expect("package directory")
                .join(package.readme.as_ref().expect("declared README"));
            fs::write(
                readme,
                format!(
                    "custom-logo.svg\n\n# {}\n\nA library.\n\n## Backends\n\nDetails.\n",
                    package.name
                ),
            )
            .expect("unbranded README");
        }
        let metadata = MetadataCommand::new()
            .current_dir(directory.path())
            .manifest_path(directory.path().join("Cargo.toml"))
            .no_deps()
            .exec()
            .expect("unlicensed workspace metadata");
        let root = metadata.workspace_root.as_std_path();
        if !settings.include_globs.is_empty() {
            for arguments in [
                &["init", "--quiet"][..],
                &["add", "docs/README.md", "packages/member/docs/README.md"][..],
            ] {
                assert!(
                    std::process::Command::new("git")
                        .current_dir(root)
                        .args(arguments)
                        .status()
                        .expect("tracked README fixture")
                        .success()
                );
            }
        }
        let mut config = crate::config::StyleConfig::default();
        config.thresholds.readme_shape = settings;
        let scope =
            kithara_devtools_context::common::scope::Scope::default().with_metadata(&metadata);
        let scan = kithara_devtools_ratchet::scan::Scan::new(root);
        let indexes = kithara_devtools_ratchet::SharedIndexes::default();
        ReadmeShape
            .run(&Context::new(
                &config, &metadata, root, &scope, &scan, &indexes,
            ))
            .expect("README check")
    }

    #[test]
    fn empty_readme_configuration_is_a_no_op() {
        assert!(workspace_findings(ReadmeShapeConfig::default()).is_empty());
    }

    #[test]
    fn configured_external_readmes_need_no_license_or_registry_badges_by_default() {
        let mut config = ReadmeShapeConfig {
            include_globs: vec!["packages/member/docs/README.md".into()],
            header_marker: Some("custom-logo.svg".into()),
            ..ReadmeShapeConfig::default()
        };
        assert!(workspace_findings(config.clone()).is_empty());
        config.header_marker = Some("other.svg".into());
        let findings = workspace_findings(config);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].key, "packages/member/docs/README.md:header");
    }
}
