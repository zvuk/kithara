use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use cargo_metadata::{Metadata, Package, TargetKind};
use kithara_devtools_context::common::scope::Scope;
use kithara_devtools_ratchet::{
    violation::Violation,
    walker::{compile_globs, matches_any, relative_to, walk_rs_files},
};
use syn::{Attribute, Expr, ExprLit, ExprMacro, Item, Lit, Meta, visit::Visit};

use super::{
    Check, Context,
    doc_examples_rust::{attr_selects_doctest, rust_fence_issue},
    doc_staleness::{
        CodeFence, fenced_blocks, is_ignored_rust_fence, is_rust_fence, is_shell_fence,
    },
};
use crate::config::DocExamplesConfig;

pub(crate) mod consts {
    pub(crate) const ID: &str = "doc_examples";
}

pub(crate) struct DocExamples;

impl Check for DocExamples {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.doc_examples;
        let rs_files = workspace_rust_sources(ctx.metadata)?;
        let md_files: Vec<PathBuf> = ctx
            .scan
            .text_files(ctx.scope)?
            .iter()
            .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
            .cloned()
            .collect();
        let mut violations = evaluate(
            ctx.workspace_root,
            ctx.metadata,
            cfg,
            &rs_files,
            &md_files,
            ctx.scope,
        )?;
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }

    fn uses_global_lint_excludes(&self) -> bool {
        false
    }
}

#[derive(Clone, Debug)]
enum BindingKind {
    DoctestCarrier,
    TestFn,
    TestModule { module_file: PathBuf },
}

#[derive(Clone, Debug)]
struct Binding {
    kind: BindingKind,
    package: Option<String>,
}

struct CarrierIndex {
    bindings: BTreeMap<PathBuf, Vec<Binding>>,
    missing: Vec<Violation>,
}

fn evaluate(
    workspace_root: &Path,
    metadata: &Metadata,
    cfg: &DocExamplesConfig,
    rs_files: &[PathBuf],
    md_files: &[PathBuf],
    scope: &Scope,
) -> Result<Vec<Violation>> {
    let index = collect_carriers(workspace_root, metadata, rs_files);
    let mut violations = Vec::new();
    for missing in &index.missing {
        if scope.is_empty() || scope.key_in_scope(&missing.key) {
            violations.push(missing.clone());
        }
    }

    let mut checked_readmes = BTreeSet::new();
    for pkg in metadata.workspace_packages() {
        check_package_readme(
            workspace_root,
            pkg,
            &index,
            scope,
            &mut checked_readmes,
            &mut violations,
        )?;
    }

    let includes = compile_globs(&cfg.include_globs);
    let excludes = compile_globs(&cfg.exclude_paths);
    for path in md_files {
        let Ok(canon) = fs::canonicalize(path) else {
            continue;
        };
        if checked_readmes.contains(&canon) {
            continue;
        }
        let rel = normalized_rel(workspace_root, path);
        let rel_path = Path::new(&rel);
        if !matches_any(&includes, rel_path) || matches_any(&excludes, rel_path) {
            continue;
        }
        if !scope.is_empty() && !scope.key_in_scope(&rel) {
            continue;
        }
        let Ok(src) = fs::read_to_string(path) else {
            continue;
        };
        let fences = fenced_blocks(&src);
        let rust_fences: Vec<&CodeFence<'_>> = fences
            .iter()
            .filter(|fence| is_rust_fence(fence.info))
            .collect();
        if rust_fences.is_empty() {
            continue;
        }
        check_rust_fences_quality(&rel, &rust_fences, &mut violations);
        let has_carrier = index.bindings.get(&canon).is_some_and(|list| {
            list.iter()
                .any(|b| matches!(b.kind, BindingKind::DoctestCarrier))
        });
        if !has_carrier {
            violations.push(Violation::deny(
                consts::ID,
                format!("{rel}:unbound-rust-example"),
                format!(
                    "{rel} contains a Rust code fence with no #[cfg(doctest)] #[doc = include_str!(...)] carrier"
                ),
            ));
        }
    }

    Ok(violations)
}

fn check_package_readme(
    workspace_root: &Path,
    pkg: &Package,
    index: &CarrierIndex,
    scope: &Scope,
    checked_readmes: &mut BTreeSet<PathBuf>,
    violations: &mut Vec<Violation>,
) -> Result<()> {
    let manifest_dir = pkg.manifest_path.parent().map_or_else(
        || workspace_root.to_path_buf(),
        |p| p.as_std_path().to_path_buf(),
    );
    let manifest_rel = normalized_rel(workspace_root, pkg.manifest_path.as_std_path());
    let readme_path = resolve_package_readme(pkg, &manifest_dir);
    let Some(readme_path) = readme_path else {
        if scope.is_empty() || scope.key_in_scope(&manifest_rel) {
            violations.push(Violation::deny(
                consts::ID,
                format!("{manifest_rel}:missing-readme"),
                format!(
                    "workspace package `{}` has no declared or default README",
                    pkg.name
                ),
            ));
        }
        return Ok(());
    };

    let readme_rel = normalized_rel(workspace_root, &readme_path);
    let canon = fs::canonicalize(&readme_path)?;
    checked_readmes.insert(canon.clone());
    if !scope.is_empty() && !scope.key_in_scope(&readme_rel) && !scope.key_in_scope(&manifest_rel) {
        return Ok(());
    }

    let src = fs::read_to_string(&readme_path)?;
    let fences = fenced_blocks(&src);
    let rust_fences: Vec<&CodeFence<'_>> = fences
        .iter()
        .filter(|fence| is_rust_fence(fence.info))
        .collect();
    let shell_fences: Vec<&CodeFence<'_>> = fences
        .iter()
        .filter(|fence| is_shell_fence(fence.info))
        .collect();
    let bindings = index.bindings.get(&canon).map_or(&[][..], Vec::as_slice);
    let has_lib = package_has_lib(pkg);

    if !rust_fences.is_empty() {
        check_rust_package_readme(
            pkg,
            &readme_rel,
            has_lib,
            &rust_fences,
            bindings,
            violations,
        );
        return Ok(());
    }

    let has_shell_command = shell_fences
        .iter()
        .any(|fence| has_meaningful_shell(&fence.body));
    if has_shell_command {
        let bound_by_test = bindings.iter().any(|binding| {
            matches!(binding.kind, BindingKind::TestFn)
                && binding.package.as_deref() == Some(pkg.name.as_str())
        });
        if !bound_by_test {
            violations.push(Violation::deny(
                consts::ID,
                format!("{readme_rel}:unbound-example"),
                format!(
                    "{readme_rel} documents CLI usage for `{}` with no #[doc = include_str!(...)] test binding in `{}`",
                    pkg.name, pkg.name
                ),
            ));
        }
        return Ok(());
    }

    violations.push(Violation::deny(
        consts::ID,
        format!("{readme_rel}:no-usage-example"),
        format!(
            "{readme_rel} for package `{}` has no checked usage example",
            pkg.name
        ),
    ));
    Ok(())
}

fn check_rust_package_readme(
    pkg: &Package,
    readme_rel: &str,
    has_lib: bool,
    rust_fences: &[&CodeFence<'_>],
    bindings: &[Binding],
    violations: &mut Vec<Violation>,
) {
    let meaningful = check_rust_fences_quality(readme_rel, rust_fences, violations);
    if meaningful == 0 && !rust_fences.iter().any(|f| !is_ignored_rust_fence(f.info)) {
        violations.push(Violation::deny(
            consts::ID,
            format!("{readme_rel}:no-usage-example"),
            format!(
                "{readme_rel} for package `{}` needs at least one non-ignored, non-trivial Rust usage example",
                pkg.name
            ),
        ));
    }

    if has_lib {
        let bound = bindings.iter().any(|binding| {
            matches!(binding.kind, BindingKind::DoctestCarrier)
                && binding.package.as_deref() == Some(pkg.name.as_str())
        });
        if !bound {
            violations.push(Violation::deny(
                consts::ID,
                format!("{readme_rel}:unbound-rust-example"),
                format!(
                    "{readme_rel} has Rust examples with no #[cfg(doctest)] #[doc = include_str!(...)] carrier in `{}`",
                    pkg.name
                ),
            ));
        }
        return;
    }

    let test_module = bindings.iter().find_map(|binding| {
        if binding.package.as_deref() != Some(pkg.name.as_str()) {
            return None;
        }
        match &binding.kind {
            BindingKind::TestModule { module_file } => Some(module_file),
            BindingKind::DoctestCarrier | BindingKind::TestFn => None,
        }
    });
    let Some(module_file) = test_module else {
        violations.push(Violation::deny(
            consts::ID,
            format!("{readme_rel}:unbound-rust-example"),
            format!(
                "{readme_rel} for test-only package `{}` has no #[doc = include_str!(...)] test module binding",
                pkg.name
            ),
        ));
        return;
    };

    let expected = rust_fences
        .iter()
        .filter(|fence| !is_ignored_rust_fence(fence.info))
        .map(|fence| fence.body.trim())
        .collect::<Vec<_>>()
        .join("\n\n");
    let actual = fs::read_to_string(module_file)
        .map(|content| content.replace("\r\n", "\n"))
        .unwrap_or_default();
    if actual.trim() != expected.trim() {
        violations.push(Violation::deny(
            consts::ID,
            format!("{readme_rel}:readme-example-drift"),
            format!(
                "{readme_rel} Rust example does not match bound test module {}",
                module_file.display()
            ),
        ));
    }
}

fn resolve_package_readme(pkg: &Package, manifest_dir: &Path) -> Option<PathBuf> {
    if let Some(declared) = pkg.readme.as_ref() {
        let path = manifest_dir.join(declared.as_std_path());
        if path.is_file() {
            return Some(path);
        }
        return None;
    }
    let default_readme = manifest_dir.join("README.md");
    default_readme.is_file().then_some(default_readme)
}

fn package_has_lib(pkg: &Package) -> bool {
    pkg.targets.iter().any(|target| {
        target.kind.iter().any(|kind| {
            matches!(
                kind,
                TargetKind::Lib
                    | TargetKind::ProcMacro
                    | TargetKind::RLib
                    | TargetKind::CDyLib
                    | TargetKind::DyLib
                    | TargetKind::StaticLib
            )
        })
    })
}

fn check_rust_fences_quality(
    rel: &str,
    rust_fences: &[&CodeFence<'_>],
    violations: &mut Vec<Violation>,
) -> usize {
    let mut reported_ignored = false;
    let mut reported_trivial = false;
    let mut meaningful = 0usize;

    for fence in rust_fences {
        if is_ignored_rust_fence(fence.info) {
            if !reported_ignored {
                reported_ignored = true;
                violations.push(Violation::deny(
                    consts::ID,
                    format!("{rel}:ignored-rust-example"),
                    format!("{rel} contains an ignored Rust example (`rust,ignore`)"),
                ));
            }
            continue;
        }
        if let Some(reason) = rust_fence_issue(&fence.body, fence.info) {
            if !reported_trivial {
                reported_trivial = true;
                violations.push(Violation::deny(
                    consts::ID,
                    format!("{rel}:trivial-rust-example"),
                    format!(
                        "{rel} contains a non-executable or tautological Rust example: {reason}"
                    ),
                ));
            }
        } else {
            meaningful += 1;
        }
    }

    meaningful
}

fn has_meaningful_shell(body: &str) -> bool {
    body.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty() && !trimmed.starts_with('#')
    })
}

fn workspace_rust_sources(metadata: &Metadata) -> Result<Vec<PathBuf>> {
    let mut files = BTreeSet::new();
    for pkg in metadata.workspace_packages() {
        let Some(dir) = pkg.manifest_path.parent() else {
            continue;
        };
        for subdir in ["src", "tests"] {
            let root = dir.as_std_path().join(subdir);
            if root.exists() {
                for file in walk_rs_files(&root)? {
                    files.insert(file);
                }
            }
        }
        for target in &pkg.targets {
            let path = target.src_path.as_std_path();
            if path.is_file() {
                files.insert(path.to_path_buf());
            }
        }
    }
    Ok(files.into_iter().collect())
}

fn collect_carriers(
    workspace_root: &Path,
    metadata: &Metadata,
    rs_files: &[PathBuf],
) -> CarrierIndex {
    let owners = package_owners(metadata);
    let mut index = CarrierIndex {
        bindings: BTreeMap::new(),
        missing: Vec::new(),
    };
    for file in rs_files {
        let Ok(src) = fs::read_to_string(file) else {
            continue;
        };
        if !src.contains("include_str!") {
            continue;
        }
        let Ok(parsed) = syn::parse_file(&src) else {
            continue;
        };
        let owner = owner_for_file(file, &owners);
        let mut visitor = IncludeVisitor {
            file,
            findings: Vec::new(),
        };
        visitor.visit_file(&parsed);
        for finding in visitor.findings {
            let Some(parent) = file.parent() else {
                continue;
            };
            let target = parent.join(&finding.literal);
            let rs_rel = normalized_rel(workspace_root, file);
            if !target.is_file() {
                index.missing.push(Violation::deny(
                    consts::ID,
                    format!("{rs_rel}:missing-carrier-target:{}", finding.literal),
                    format!(
                        "{rs_rel} includes missing documentation target `{}`",
                        finding.literal
                    ),
                ));
                continue;
            }
            let Ok(canon) = fs::canonicalize(&target) else {
                continue;
            };
            index.bindings.entry(canon).or_default().push(Binding {
                kind: finding.kind,
                package: owner.clone(),
            });
        }
    }
    index
}

fn package_owners(metadata: &Metadata) -> Vec<(PathBuf, String)> {
    let mut owners: Vec<(PathBuf, String)> = metadata
        .workspace_packages()
        .into_iter()
        .filter_map(|pkg| {
            let dir = pkg.manifest_path.parent()?.as_std_path();
            let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
            Some((canon, pkg.name.to_string()))
        })
        .collect();
    owners.sort_by_key(|(dir, _)| std::cmp::Reverse(dir.components().count()));
    owners
}

fn owner_for_file(file: &Path, owners: &[(PathBuf, String)]) -> Option<String> {
    let canon = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    owners
        .iter()
        .find(|(dir, _)| canon.starts_with(dir))
        .map(|(_, name)| name.clone())
}

struct IncludeFinding {
    kind: BindingKind,
    literal: String,
}

struct IncludeVisitor<'a> {
    file: &'a Path,
    findings: Vec<IncludeFinding>,
}

impl<'a> IncludeVisitor<'a> {
    fn inspect_attrs(&mut self, attrs: &[Attribute], item_kind: &ItemBindingHint) {
        let is_doctest = attrs.iter().any(attr_selects_doctest);
        let is_test_fn = attrs.iter().any(is_test_attr);
        for literal in doc_include_literals(attrs) {
            let kind = if is_doctest {
                BindingKind::DoctestCarrier
            } else {
                match item_kind {
                    ItemBindingHint::ExternalMod(module_file) => BindingKind::TestModule {
                        module_file: module_file.clone(),
                    },
                    ItemBindingHint::Fn if is_test_fn => BindingKind::TestFn,
                    ItemBindingHint::Fn | ItemBindingHint::Other => continue,
                }
            };
            self.findings.push(IncludeFinding { kind, literal });
        }
    }
}

enum ItemBindingHint {
    ExternalMod(PathBuf),
    Fn,
    Other,
}

impl<'ast> Visit<'ast> for IncludeVisitor<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        match item {
            Item::Mod(item_mod) => {
                let hint = if item_mod.content.is_none() {
                    resolve_external_mod(self.file, &item_mod.ident.to_string())
                        .map_or(ItemBindingHint::Other, ItemBindingHint::ExternalMod)
                } else {
                    ItemBindingHint::Other
                };
                self.inspect_attrs(&item_mod.attrs, &hint);
            }
            Item::Fn(item_fn) => {
                self.inspect_attrs(&item_fn.attrs, &ItemBindingHint::Fn);
            }
            _ => {}
        }
        syn::visit::visit_item(self, item);
    }
}

fn resolve_external_mod(source_file: &Path, mod_name: &str) -> Option<PathBuf> {
    let dir = source_file.parent()?;
    let sibling = dir.join(format!("{mod_name}.rs"));
    if sibling.is_file() {
        return Some(sibling);
    }
    let nested = dir.join(mod_name).join("mod.rs");
    if nested.is_file() {
        return Some(nested);
    }
    let stem = source_file.file_stem()?.to_str()?;
    let under_stem = dir.join(stem).join(format!("{mod_name}.rs"));
    under_stem.is_file().then_some(under_stem)
}

fn is_test_attr(attr: &Attribute) -> bool {
    attr.path()
        .segments
        .last()
        .is_some_and(|seg| seg.ident == "test")
}

fn doc_include_literals(attrs: &[Attribute]) -> Vec<String> {
    let mut literals = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        let Meta::NameValue(nv) = &attr.meta else {
            continue;
        };
        let Expr::Macro(ExprMacro { mac, .. }) = &nv.value else {
            continue;
        };
        if !mac
            .path
            .segments
            .last()
            .is_some_and(|seg| seg.ident == "include_str")
        {
            continue;
        }
        if let Ok(Expr::Lit(ExprLit {
            lit: Lit::Str(lit_str),
            ..
        })) = syn::parse2::<Expr>(mac.tokens.clone())
        {
            literals.push(lit_str.value());
        }
    }
    literals
}

fn normalized_rel(workspace_root: &Path, path: &Path) -> String {
    let canon_root =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let canon_path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let rel = relative_to(&canon_root, &canon_path);
    rel.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use cargo_metadata::MetadataCommand;
    use tempfile::{TempDir, tempdir};

    use super::*;

    struct Fixture {
        dir: TempDir,
    }

    impl Fixture {
        fn new(members: &[&str]) -> Self {
            let dir = tempdir().expect("tempdir");
            let members_toml: Vec<String> = members.iter().map(|m| format!("\"{m}\"")).collect();
            fs::write(
                dir.path().join("Cargo.toml"),
                format!(
                    "[workspace]\nresolver = \"2\"\nmembers = [{}]\n",
                    members_toml.join(", ")
                ),
            )
            .expect("write workspace manifest");
            Self { dir }
        }

        fn write(&self, rel: &str, content: &str) -> PathBuf {
            let path = self.dir.path().join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("mkdir");
            }
            fs::write(&path, content).expect("write file");
            path
        }

        fn run(&self, md_files: &[&str]) -> Vec<Violation> {
            let metadata = MetadataCommand::new()
                .manifest_path(self.dir.path().join("Cargo.toml"))
                .no_deps()
                .exec()
                .expect("cargo metadata");
            let rs_files = workspace_rust_sources(&metadata).expect("rs sources");
            let md_paths: Vec<PathBuf> = md_files
                .iter()
                .map(|rel| self.dir.path().join(rel))
                .collect();
            let cfg = DocExamplesConfig::default();
            let scope = Scope::default();
            evaluate(
                self.dir.path(),
                &metadata,
                &cfg,
                &rs_files,
                &md_paths,
                &scope,
            )
            .expect("evaluate")
        }
    }

    fn lib_manifest(name: &str) -> String {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")
    }

    #[test]
    fn denies_workspace_package_with_no_readme() {
        let fx = Fixture::new(&["crates/demo"]);
        fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
        fx.write("crates/demo/src/lib.rs", "pub fn answer() -> u32 { 42 }\n");

        let violations = fx.run(&[]);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].key.ends_with(":missing-readme"));
    }

    #[test]
    fn denies_prose_only_readme() {
        let fx = Fixture::new(&["crates/demo"]);
        fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
        fx.write(
            "crates/demo/src/lib.rs",
            "#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
        );
        fx.write("crates/demo/README.md", "# demo\n\nJust prose.\n");

        let violations = fx.run(&["crates/demo/README.md"]);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].key.ends_with(":no-usage-example"));
    }

    #[test]
    fn covers_package_outside_crates_dir_independently_of_globs() {
        let fx = Fixture::new(&["tools/demo"]);
        fx.write("tools/demo/Cargo.toml", &lib_manifest("demo"));
        fx.write("tools/demo/src/lib.rs", "pub fn answer() -> u32 { 42 }\n");
        fx.write("tools/demo/README.md", "# demo\n\nNo example.\n");

        let violations = fx.run(&[]);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].key, "tools/demo/README.md:no-usage-example");
    }

    #[test]
    fn denies_new_readme_with_rust_fence_and_no_carrier() {
        let fx = Fixture::new(&["crates/demo"]);
        fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
        fx.write("crates/demo/src/lib.rs", "pub fn answer() -> u32 { 42 }\n");
        fx.write(
            "crates/demo/README.md",
            "# demo\n\n```rust\nassert_eq!(demo::answer(), 42);\n```\n",
        );

        let violations = fx.run(&["crates/demo/README.md"]);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].key.ends_with(":unbound-rust-example"));
    }

    #[test]
    fn denies_nested_readme_with_rust_fence_and_no_carrier() {
        let fx = Fixture::new(&["crates/demo"]);
        fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
        fx.write(
            "crates/demo/src/lib.rs",
            "pub fn answer() -> u32 { 42 }\n#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
        );
        fx.write(
            "crates/demo/README.md",
            "# demo\n\n```rust\nassert_eq!(demo::answer(), 42);\n```\n",
        );
        fx.write(
            "crates/demo/src/sub/README.md",
            "# sub\n\n```rust\nassert_eq!(demo::answer(), 42);\n```\n",
        );

        let violations = fx.run(&["crates/demo/README.md", "crates/demo/src/sub/README.md"]);
        assert_eq!(violations.len(), 1);
        assert_eq!(
            violations[0].key,
            "crates/demo/src/sub/README.md:unbound-rust-example"
        );
    }

    #[test]
    fn denies_carrier_whose_included_path_is_missing() {
        let fx = Fixture::new(&["crates/demo"]);
        fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
        fx.write(
            "crates/demo/src/lib.rs",
            "#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n#[cfg(doctest)]\n#[doc = include_str!(\"../MISSING.md\")]\nmod missing {}\n",
        );
        fx.write(
            "crates/demo/README.md",
            "# demo\n\n```rust\nlet x = 1 + 1;\nassert_eq!(x, 2);\n```\n",
        );

        let violations = fx.run(&["crates/demo/README.md"]);
        assert_eq!(violations.len(), 1);
        assert!(
            violations[0]
                .key
                .contains(":missing-carrier-target:../MISSING.md")
        );
    }

    #[test]
    fn allows_non_readme_document_without_rust_fence() {
        let fx = Fixture::new(&["crates/demo"]);
        fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
        fx.write(
            "crates/demo/src/lib.rs",
            "#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
        );
        fx.write(
            "crates/demo/README.md",
            "# demo\n\n```rust\nlet x = 1 + 1;\nassert_eq!(x, 2);\n```\n",
        );
        fx.write(
            "docs/guides/tooling.md",
            "# Tooling\n\n```sh\njust test\n```\n",
        );

        let violations = fx.run(&["crates/demo/README.md", "docs/guides/tooling.md"]);
        assert!(violations.is_empty(), "{violations:?}");
    }

    #[test]
    fn counts_rust_no_run_info_string_as_rust() {
        let fx = Fixture::new(&["crates/demo"]);
        fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
        fx.write(
            "crates/demo/src/lib.rs",
            "#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
        );
        fx.write(
            "crates/demo/README.md",
            "# demo\n\n```rust,no_run\nlet _ = std::env::current_dir();\n```\n",
        );
        fx.write(
            "docs/guides/perf.md",
            "# Perf\n\n```rust,no_run\nlet _ = std::env::current_dir();\n```\n",
        );

        let violations = fx.run(&["crates/demo/README.md", "docs/guides/perf.md"]);
        assert_eq!(violations.len(), 1);
        assert_eq!(
            violations[0].key,
            "docs/guides/perf.md:unbound-rust-example"
        );
    }

    #[test]
    fn denies_rust_ignore_in_readme_and_guide() {
        let fx = Fixture::new(&["crates/demo"]);
        fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
        fx.write(
            "crates/demo/src/lib.rs",
            "#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n#[cfg(doctest)]\n#[doc = include_str!(\"../../docs/guides/perf.md\")]\nmod guide {}\n",
        );
        fx.write(
            "crates/demo/README.md",
            "# demo\n\n```rust,ignore\nlet x = 1 + 1;\nassert_eq!(x, 2);\n```\n",
        );
        fx.write(
            "docs/guides/perf.md",
            "# Perf\n\n```rust,ignore\nlet x = 1 + 1;\nassert_eq!(x, 2);\n```\n",
        );

        let violations = fx.run(&["crates/demo/README.md", "docs/guides/perf.md"]);
        let keys: Vec<&str> = violations.iter().map(|v| v.key.as_str()).collect();
        assert!(
            keys.contains(&"crates/demo/README.md:ignored-rust-example"),
            "{violations:?}"
        );
        assert!(
            keys.contains(&"docs/guides/perf.md:ignored-rust-example"),
            "{violations:?}"
        );
    }

    #[test]
    fn cli_contract_binding_must_live_in_owning_package() {
        let fx = Fixture::new(&["crates/tool", "crates/other"]);
        fx.write("crates/tool/Cargo.toml", &lib_manifest("tool"));
        fx.write("crates/tool/src/lib.rs", "");
        fx.write(
            "crates/tool/README.md",
            "# tool\n\n```sh\ntool --help\n```\n",
        );
        fx.write("crates/other/Cargo.toml", &lib_manifest("other"));
        fx.write(
            "crates/other/src/lib.rs",
            "pub fn ok() -> u32 { 1 }\n#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
        );
        fx.write(
            "crates/other/README.md",
            "# other\n\n```rust\nassert_eq!(other::ok(), 1);\n```\n",
        );
        fx.write(
            "crates/other/tests/contract.rs",
            "#[doc = include_str!(\"../../tool/README.md\")]\n#[test]\nfn binds_other() {}\n",
        );

        let foreign = fx.run(&["crates/tool/README.md"]);
        assert_eq!(foreign.len(), 1);
        assert_eq!(foreign[0].key, "crates/tool/README.md:unbound-example");

        fx.write(
            "crates/tool/tests/contract.rs",
            "#[doc = include_str!(\"../README.md\")]\n#[test]\nfn binds_self() {}\n",
        );
        let owned = fx.run(&["crates/tool/README.md"]);
        assert!(owned.is_empty(), "{owned:?}");
    }

    #[test]
    fn rejects_negated_or_any_cfg_doctest_carriers() {
        for attr in ["#[cfg(not(doctest))]", "#[cfg(any(test, doctest))]"] {
            let fx = Fixture::new(&["crates/demo"]);
            fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
            fx.write(
                "crates/demo/src/lib.rs",
                &format!("{attr}\n#[doc = include_str!(\"../README.md\")]\nmod readme {{}}\n"),
            );
            fx.write(
                "crates/demo/README.md",
                "# demo\n\n```rust\nlet x = 1 + 1;\nassert_eq!(x, 2);\n```\n",
            );
            let violations = fx.run(&["crates/demo/README.md"]);
            assert_eq!(violations.len(), 1, "{attr}: {violations:?}");
            assert_eq!(
                violations[0].key,
                "crates/demo/README.md:unbound-rust-example"
            );
        }

        let fx = Fixture::new(&["crates/demo"]);
        fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
        fx.write(
            "crates/demo/src/lib.rs",
            "#[cfg(all(not(target_arch = \"wasm32\"), doctest, feature = \"dsp\"))]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
        );
        fx.write(
            "crates/demo/README.md",
            "# demo\n\n```rust\nlet x = 1 + 1;\nassert_eq!(x, 2);\n```\n",
        );
        let violations = fx.run(&["crates/demo/README.md"]);
        assert!(violations.is_empty(), "{violations:?}");
    }

    #[test]
    fn rejects_tautologies_empty_fns_and_uncalled_runnable_helpers() {
        for bad in [
            "assert_eq!(1, 1);",
            "assert_ne!(Foo::A, Foo::A);",
            "assert!(true);",
            "assert!(matches!(Mode::Auto(None), Mode::Auto(None)));",
            "fn empty() {}",
            "#[test]\nfn empty_test() {}",
            "fn uncalled_helper() {\n    let x = 1 + 1;\n    assert_eq!(x, 2);\n}",
        ] {
            let fx = Fixture::new(&["crates/demo"]);
            fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
            fx.write(
                "crates/demo/src/lib.rs",
                "#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
            );
            fx.write(
                "crates/demo/README.md",
                &format!("# demo\n\n```rust\n{bad}\n```\n"),
            );
            let violations = fx.run(&["crates/demo/README.md"]);
            assert!(
                violations
                    .iter()
                    .any(|v| v.key == "crates/demo/README.md:trivial-rust-example"),
                "expected trivial violation for:\n{bad}\ngot: {violations:?}"
            );
        }

        for good in [
            "fn helper() -> i32 { 2 }\nassert_eq!(helper(), 2);",
            "#[kithara::test(native)]\nfn demo_test() {\n    let x = compute();\n    assert_eq!(x, 42);\n}",
        ] {
            let fx = Fixture::new(&["crates/demo"]);
            fx.write("crates/demo/Cargo.toml", &lib_manifest("demo"));
            fx.write(
                "crates/demo/src/lib.rs",
                "#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n",
            );
            fx.write(
                "crates/demo/README.md",
                &format!("# demo\n\n```rust\n{good}\n```\n"),
            );
            let violations = fx.run(&["crates/demo/README.md"]);
            assert!(violations.is_empty(), "{good}: {violations:?}");
        }
    }
}
