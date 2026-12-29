use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use cargo_metadata::{Metadata, Package, TargetKind};
use kithara_devtools_context::common::scope::Scope;
use kithara_devtools_ratchet::{
    ScanPolicy,
    violation::Violation,
    walker::{compile_globs, matches_any, relative_to, walk_rs_files},
};
use syn::{
    Attribute, Expr, ExprLit, ExprMacro, Item, Lit, Meta, Token,
    parse::Parser as _,
    punctuated::Punctuated,
    visit::{self, Visit},
};

use super::{
    Check, Context,
    doc_examples_cmd::WorkspaceCommands,
    doc_staleness::{
        CodeFence, fenced_blocks, is_ignored_rust_fence, is_rust_fence, is_shell_fence,
    },
};
use crate::config::DocExamplesConfig;

pub(crate) mod consts {
    pub(crate) const ID: &str = "doc_examples";
}

pub(crate) struct DocExamples;

impl Check<crate::config::StyleConfig> for DocExamples {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn policy(&self) -> ScanPolicy {
        ScanPolicy::Unfiltered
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
        let cmds = WorkspaceCommands::load(ctx.workspace_root, ctx.metadata)?;
        let mut violations = evaluate(
            ctx.workspace_root,
            ctx.metadata,
            cfg,
            &cmds,
            &rs_files,
            &md_files,
            ctx.scope,
        )?;
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }
}

#[derive(Clone, Debug)]
struct Carrier {
    package: Option<String>,
}

struct CarrierIndex {
    bindings: BTreeMap<PathBuf, Vec<Carrier>>,
    missing: Vec<Violation>,
}

pub(crate) fn deny(out: &mut Vec<Violation>, path: &str, tag: &str, detail: &str) {
    let key = format!("{path}:{tag}");
    out.push(Violation::deny(
        consts::ID,
        key,
        format!("{path}: {detail}"),
    ));
}

fn evaluate(
    workspace_root: &Path,
    metadata: &Metadata,
    cfg: &DocExamplesConfig,
    cmds: &WorkspaceCommands,
    rs_files: &[PathBuf],
    md_files: &[PathBuf],
    scope: &Scope,
) -> Result<Vec<Violation>> {
    let index = collect_carriers(workspace_root, metadata, rs_files);
    let mut violations: Vec<Violation> = index
        .missing
        .iter()
        .filter(|m| scope.is_empty() || scope.key_in_scope(&m.key))
        .cloned()
        .collect();

    let mut checked = BTreeSet::new();
    for pkg in metadata.workspace_packages() {
        check_pkg(
            workspace_root,
            pkg,
            cmds,
            &index,
            scope,
            &mut checked,
            &mut violations,
        )?;
    }

    let (includes, excludes) = (
        compile_globs(&cfg.include_globs),
        compile_globs(&cfg.exclude_paths),
    );
    for path in md_files {
        let Ok(canon) = fs::canonicalize(path) else {
            continue;
        };
        let rel = normalized_rel(workspace_root, path);
        let rp = Path::new(&rel);
        if checked.contains(&canon)
            || !matches_any(&includes, rp)
            || matches_any(&excludes, rp)
            || (!scope.is_empty() && !scope.key_in_scope(&rel))
        {
            continue;
        }
        let Ok(src) = fs::read_to_string(path) else {
            continue;
        };
        let fences = fenced_blocks(&src);
        let rust: Vec<&CodeFence<'_>> = fences.iter().filter(|f| is_rust_fence(f.info)).collect();
        if rust.is_empty() {
            continue;
        }
        let _ = check_rust_fences(&rel, &rust, &mut violations);
        if !index.bindings.contains_key(&canon) {
            deny(
                &mut violations,
                &rel,
                "unbound-rust-example",
                "missing doctest carrier",
            );
        }
    }
    Ok(violations)
}

fn check_pkg(
    workspace_root: &Path,
    pkg: &Package,
    cmds: &WorkspaceCommands,
    index: &CarrierIndex,
    scope: &Scope,
    checked: &mut BTreeSet<PathBuf>,
    violations: &mut Vec<Violation>,
) -> Result<()> {
    let dir = pkg.manifest_path.parent().map_or_else(
        || workspace_root.to_path_buf(),
        |p| p.as_std_path().to_path_buf(),
    );
    let m_rel = normalized_rel(workspace_root, pkg.manifest_path.as_std_path());
    let Some(readme) = resolve_readme(pkg, &dir) else {
        if scope.is_empty() || scope.key_in_scope(&m_rel) {
            deny(violations, &m_rel, "missing-readme", &pkg.name);
        }
        return Ok(());
    };

    let rel = normalized_rel(workspace_root, &readme);
    let canon = fs::canonicalize(&readme)?;
    checked.insert(canon.clone());
    if !scope.is_empty() && !scope.key_in_scope(&rel) && !scope.key_in_scope(&m_rel) {
        return Ok(());
    }

    let src = fs::read_to_string(&readme)?;
    let fences = fenced_blocks(&src);
    let rust: Vec<&CodeFence<'_>> = fences.iter().filter(|f| is_rust_fence(f.info)).collect();
    let shell: Vec<&CodeFence<'_>> = fences.iter().filter(|f| is_shell_fence(f.info)).collect();
    let (valid_cmds, cmd_err, native, advertised_binary) =
        cmds.validate_shell_fences(&rel, pkg, &shell, violations);
    let binary_only = pkg
        .targets
        .iter()
        .any(|target| target.kind.contains(&TargetKind::Bin))
        && !pkg.targets.iter().any(|target| {
            target.kind.iter().any(|kind| {
                matches!(
                    kind,
                    TargetKind::Lib
                        | TargetKind::RLib
                        | TargetKind::DyLib
                        | TargetKind::CDyLib
                        | TargetKind::StaticLib
                        | TargetKind::ProcMacro
                )
            })
        });
    if (binary_only || advertised_binary)
        && valid_cmds > 0
        && !cmd_err
        && (!native || !cmds.checks_readme(pkg))
    {
        deny(
            violations,
            &rel,
            "unchecked-binary-example",
            "binary usage requires a shell doctest selected by a documentation lane",
        );
    }

    if !rust.is_empty() {
        let non_empty = check_rust_fences(&rel, &rust, violations);
        if non_empty == 0 && valid_cmds == 0 && !cmd_err {
            deny(violations, &rel, "no-usage-example", &pkg.name);
        }
        let bound = index.bindings.get(&canon).is_some_and(|list| {
            list.iter()
                .any(|c| c.package.as_deref() == Some(pkg.name.as_str()))
        });
        if !bound {
            deny(violations, &rel, "unbound-rust-example", &pkg.name);
        }
        return Ok(());
    }

    if valid_cmds == 0 && !cmd_err {
        deny(violations, &rel, "no-usage-example", &pkg.name);
    }
    Ok(())
}

fn check_rust_fences(
    rel: &str,
    rust_fences: &[&CodeFence<'_>],
    violations: &mut Vec<Violation>,
) -> usize {
    let (mut ignored, mut empty, mut valid) = (false, false, 0usize);
    for fence in rust_fences {
        if is_ignored_rust_fence(fence.info) {
            if !ignored {
                ignored = true;
                deny(
                    violations,
                    rel,
                    "ignored-rust-example",
                    "forbidden rust,ignore",
                );
            }
        } else if !has_executable_rust_code(&fence.body) {
            if !empty {
                empty = true;
                deny(
                    violations,
                    rel,
                    "empty-rust-example",
                    "Rust example has no code",
                );
            }
        } else {
            valid += 1;
        }
    }
    valid
}

fn has_executable_rust_code(body: &str) -> bool {
    body.lines()
        .map(|l| match l.trim_start() {
            "#" => "",
            t => t.strip_prefix("# ").unwrap_or(l),
        })
        .map(str::trim)
        .any(|l| {
            !l.is_empty()
                && !l.starts_with("//")
                && !l.starts_with("use ")
                && !l.starts_with("extern crate ")
        })
}

fn resolve_readme(pkg: &Package, manifest_dir: &Path) -> Option<PathBuf> {
    pkg.readme.as_ref().map_or_else(
        || {
            let p = manifest_dir.join("README.md");
            p.is_file().then_some(p)
        },
        |d| {
            let p = manifest_dir.join(d.as_std_path());
            p.is_file().then_some(p)
        },
    )
}

fn workspace_rust_sources(metadata: &Metadata) -> Result<Vec<PathBuf>> {
    let mut files = BTreeSet::new();
    for pkg in metadata.workspace_packages() {
        let Some(dir) = pkg.manifest_path.parent() else {
            continue;
        };
        let src_dir = dir.as_std_path().join("src");
        if src_dir.exists() {
            files.extend(walk_rs_files(&src_dir)?);
        }
        files.extend(
            pkg.targets
                .iter()
                .map(|t| t.src_path.as_std_path())
                .filter(|p| p.is_file())
                .map(Path::to_path_buf),
        );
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
            findings: Vec::new(),
        };
        visitor.visit_file(&parsed);
        for literal in visitor.findings {
            let Some(parent) = file.parent() else {
                continue;
            };
            let target = parent.join(&literal);
            let rs_rel = normalized_rel(workspace_root, file);
            if !target.is_file() {
                let tag = format!("missing-carrier-target:{literal}");
                deny(&mut index.missing, &rs_rel, &tag, &literal);
                continue;
            }
            if let Ok(canon) = fs::canonicalize(&target) {
                index.bindings.entry(canon).or_default().push(Carrier {
                    package: owner.clone(),
                });
            }
        }
    }
    index
}

fn canon_or(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn package_owners(metadata: &Metadata) -> Vec<(PathBuf, String)> {
    let mut owners: Vec<(PathBuf, String)> = metadata
        .workspace_packages()
        .into_iter()
        .filter_map(|p| {
            Some((
                canon_or(p.manifest_path.parent()?.as_std_path()),
                p.name.to_string(),
            ))
        })
        .collect();
    owners.sort_by_key(|(dir, _)| Reverse(dir.components().count()));
    owners
}

fn owner_for_file(file: &Path, owners: &[(PathBuf, String)]) -> Option<String> {
    let canon = canon_or(file);
    owners
        .iter()
        .find(|(dir, _)| canon.starts_with(dir))
        .map(|(_, n)| n.clone())
}

struct IncludeVisitor {
    findings: Vec<String>,
}

impl<'ast> Visit<'ast> for IncludeVisitor {
    fn visit_item(&mut self, item: &'ast Item) {
        if let Item::Mod(m) = item
            && m.attrs.iter().any(attr_selects_doctest)
        {
            for attr in &m.attrs {
                if let Some(literal) = doc_include_literal(attr) {
                    self.findings.push(literal);
                }
            }
        }
        visit::visit_item(self, item);
    }
}

fn attr_selects_doctest(attr: &Attribute) -> bool {
    matches!(&attr.meta, Meta::List(list) if attr.path().is_ident("cfg")
        && syn::parse2::<Meta>(list.tokens.clone()).is_ok_and(|meta| meta_selects_doctest(&meta)))
}

fn meta_selects_doctest(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("doctest"),
        Meta::List(list) if list.path.is_ident("all") => {
            Punctuated::<Meta, Token![,]>::parse_terminated
                .parse2(list.tokens.clone())
                .is_ok_and(|nested| nested.iter().any(meta_selects_doctest))
        }
        Meta::List(_) | Meta::NameValue(_) => false,
    }
}

fn doc_include_literal(attr: &Attribute) -> Option<String> {
    let Meta::NameValue(nv) = &attr.meta else {
        return None;
    };
    let Expr::Macro(ExprMacro { mac, .. }) = &nv.value else {
        return None;
    };
    if !attr.path().is_ident("doc")
        || !mac
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "include_str")
    {
        return None;
    }
    match syn::parse2(mac.tokens.clone()) {
        Ok(Expr::Lit(ExprLit {
            lit: Lit::Str(lit), ..
        })) => Some(lit.value()),
        _ => None,
    }
}

fn normalized_rel(workspace_root: &Path, path: &Path) -> String {
    relative_to(&canon_or(workspace_root), &canon_or(path))
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use cargo_metadata::MetadataCommand;
    use tempfile::{TempDir, tempdir};

    use super::*;

    const R: &str = "crates/demo/README.md";
    const C: &str = "#[cfg(doctest)]\n#[doc = include_str!(\"../README.md\")]\nmod readme {}\n";
    const OK: &str = "# d\n\n```rust\nlet x = 1 + 1;\nassert_eq!(x, 2);\n```\n";

    struct Fx(TempDir);

    impl Fx {
        fn new(members: &[&str]) -> Self {
            let fx = Self(tempdir().expect("tempdir"));
            let ws = format!("[workspace]\nresolver=\"2\"\nmembers={members:?}\n");
            fx.w("Cargo.toml", &ws);
            fx.w("justfile", "mod lint \".config/just/lint.just\"\nmod test \".config/just/test.just\"\ngallery:\n  echo ok\n");
            fx.w(".config/just/lint.just", "style *ARGS:\n  echo style\n");
            fx.w(
                ".config/just/test.just",
                "run *ARGS:\n  echo run\nwasm *ARGS:\n  echo wasm\n",
            );
            fx.w(
                ".config/xtask.toml",
                "[test.lanes.core]\n[test.lanes.doc]\ncargo.workspace=true\nrunner.cargo.doc=true\n[ext.ci.lanes.linux-doc]\n",
            );
            fx
        }

        fn demo(lib: &str, md: Option<&str>) -> Self {
            let fx = Self::new(&["crates/demo"]);
            fx.pkg("crates/demo", "demo", Some(lib), md);
            fx
        }

        fn k(&self, mds: &[&str]) -> Vec<String> {
            let meta = MetadataCommand::new()
                .manifest_path(self.0.path().join("Cargo.toml"))
                .no_deps()
                .exec()
                .expect("meta");
            let cmds = WorkspaceCommands::load(self.0.path(), &meta).expect("cmds");
            let rs = workspace_rust_sources(&meta).expect("rs");
            let md: Vec<_> = mds.iter().map(|r| self.0.path().join(r)).collect();
            let cfg = DocExamplesConfig::default();
            let mut out = evaluate(
                self.0.path(),
                &meta,
                &cfg,
                &cmds,
                &rs,
                &md,
                &Scope::default(),
            )
            .expect("eval");
            out.sort_by(|a, b| a.key.cmp(&b.key));
            out.into_iter().map(|v| v.key).collect()
        }

        fn ok(&self, mds: &[&str]) {
            let keys = self.k(mds);
            assert!(keys.is_empty(), "{keys:?}");
        }

        fn pkg(&self, dir: &str, name: &str, lib: Option<&str>, md: Option<&str>) {
            let toml = format!("[package]\nname=\"{name}\"\nversion=\"0.1.0\"\nedition=\"2024\"\n");
            self.w(&format!("{dir}/Cargo.toml"), &toml);
            if let Some(src) = lib {
                self.w(&format!("{dir}/src/lib.rs"), src);
            }
            if let Some(doc) = md {
                self.w(&format!("{dir}/README.md"), doc);
            }
        }

        fn tag(&self, md: &str, tag: &str) {
            assert_eq!(self.k(&[md]), [format!("{md}:{tag}")]);
        }

        fn w(&self, rel: &str, s: &str) {
            let p = self.0.path().join(rel);
            if let Some(dir) = p.parent() {
                fs::create_dir_all(dir).expect("mkdir");
            }
            fs::write(p, s).expect("write");
        }
    }

    #[test]
    fn command_validator_rejects_unknown_targets_and_missing_examples() {
        const CASES: &[(&str, &str)] = &[
            ("# cli\n\nProse only.\n", "no-usage-example"),
            ("# cli\n\n```sh\necho hello\n```\n", "no-usage-example"),
            (
                "# cli\n\n```sh\njust bogus-recipe\n```\n",
                "unknown-just-recipe",
            ),
            (
                "# cli\n\n```sh\n1BAD=1 just nonexistent\n```\n",
                "unknown-just-recipe",
            ),
            (
                "# cli\n\n```sh\njust lint bogus-sub\n```\n",
                "unknown-just-recipe",
            ),
            (
                "# cli\n\n```sh\njust test run --lane=no-such-lane\n```\n",
                "unknown-lane",
            ),
            (
                "# cli\n\n```sh\njust test run -p no-such-pkg\n```\n",
                "unknown-package",
            ),
            (
                "# cli\n\n```sh\njust test run --lane=core --narrow='package(no-such-pkg)'\n```\n",
                "unknown-package",
            ),
            (
                "# cli\n\n```sh\ncargo run -p no-such-pkg\n```\n",
                "unknown-package",
            ),
            (
                "# cli\n\n```sh\ncargo run -p cli --bin no-such-bin\n```\n",
                "unknown-bin-target",
            ),
            (
                "# cli\n\n```sh\ncargo +nightly fuzz run no_such_fuzz\n```\n",
                "unknown-bin-target",
            ),
        ];

        for &(md, expected_tag) in CASES {
            let fx = Fx::new(&["crates/cli"]);
            fx.w("crates/cli/Cargo.toml", "[package]\nname=\"cli\"\nversion=\"0.1.0\"\nedition=\"2024\"\n[[bin]]\nname=\"cli-bin\"\npath=\"src/main.rs\"\n");
            fx.w("crates/cli/src/main.rs", "fn main() {}\n");
            let p = "crates/cli/README.md";
            fx.w(p, md);
            fx.tag(p, expected_tag);
        }
    }

    #[test]
    fn command_lanes_are_read_from_project_fragments() {
        let readme = format!(
            "{OK}\n```sh\njust test run --lane=core\njust test run --lane=linux-doc\n```\n"
        );
        let fx = Fx::demo(C, Some(&readme));
        fx.w(".config/xtask.toml", "include = ['xtask/lanes.toml']\n");
        fx.w(
            ".config/xtask/lanes.toml",
            "[test.lanes.core]\n[ext.ci.lanes.linux-doc]\n[stress.modes.future]\nfuture_budget = 1\n",
        );
        fx.ok(&[R]);
    }

    #[test]
    fn binary_examples_need_native_execution_and_a_selected_doc_lane() {
        let fx = Fx::new(&["crates/cli"]);
        fx.w(
            "crates/cli/Cargo.toml",
            "[package]\nname='cli'\nversion='0.1.0'\nedition='2024'\n",
        );
        fx.w("crates/cli/src/main.rs", "fn main() {}\n");
        let readme = "crates/cli/README.md";
        fx.w(readme, "```sh\ncargo run -p cli -- --help\n```\n");
        fx.tag(readme, "unchecked-binary-example");
        fx.w(readme, "```sh,doctest\ncargo run -p cli -- --help\n```\n");
        fx.ok(&[readme]);
        fx.w(".config/xtask.toml", "[test.lanes.core]\n");
        fx.tag(readme, "unchecked-binary-example");
    }

    #[test]
    fn advertising_a_library_packages_binary_also_requires_native_coverage() {
        let fx = Fx::demo(C, Some(OK));
        fx.w("crates/demo/src/main.rs", "fn main() {}\n");
        fx.w(
            R,
            &format!("{OK}\n```sh\ncargo run -p demo -- --help\n```\n"),
        );
        fx.tag(R, "unchecked-binary-example");
        fx.w(
            R,
            &format!("{OK}\n```sh,doctest\ncargo run -p demo -- --help\n```\n"),
        );
        fx.ok(&[R]);
    }

    #[test]
    fn accepts_valid_shell_commands_without_doctest_carrier() {
        let fx = Fx::new(&["crates/cli", "tests/fuzz"]);
        fx.w("crates/cli/Cargo.toml", "[package]\nname=\"cli\"\nversion=\"0.1.0\"\nedition=\"2024\"\n[[bin]]\nname=\"cli-bin\"\npath=\"src/main.rs\"\n");
        fx.w("crates/cli/src/main.rs", "fn main() {}\n");
        fx.w("crates/cli/README.md", "# cli\n\n```sh,doctest\njust gallery\njust lint style\njust test run --lane=core --narrow='package(cli)'\ncargo run -p cli --bin cli-bin -- --help\n```\n");
        fx.w("tests/fuzz/Cargo.toml", "[package]\nname=\"fuzz\"\nversion=\"0.1.0\"\nedition=\"2024\"\n[[bin]]\nname=\"hls_parse\"\npath=\"f.rs\"\n");
        fx.w("tests/fuzz/f.rs", "fn main() {}\n");
        fx.w("tests/fuzz/README.md", "# fuzz\n\n```sh,doctest\ncargo +nightly fuzz run --fuzz-dir tests/fuzz hls_parse\ncargo +nightly fuzz run <target>\n```\n");
        fx.ok(&["crates/cli/README.md", "tests/fuzz/README.md"]);
    }

    #[test]
    fn denies_missing_readme_and_unbound_rust_or_carrier_bugs() {
        assert_eq!(
            Fx::demo("", None).k(&[]),
            ["crates/demo/Cargo.toml:missing-readme"]
        );

        let md = "# d\n\n```rust\nassert_eq!(1, 1);\n```\n";
        Fx::demo("", Some(md)).tag(R, "unbound-rust-example");

        let sub = "crates/demo/src/sub/README.md";
        let fx = Fx::demo(C, Some(OK));
        fx.w(sub, OK);
        assert_eq!(fx.k(&[R, sub]), [format!("{sub}:unbound-rust-example")]);

        let miss = "#[cfg(doctest)]\n#[doc = include_str!(\"../MISSING.md\")]\nmod m {}\n";
        let got = Fx::demo(&format!("{C}{miss}"), Some(OK)).k(&[R]);
        assert_eq!(
            got,
            ["crates/demo/src/lib.rs:missing-carrier-target:../MISSING.md"]
        );
    }

    #[test]
    fn covers_packages_outside_crates_and_no_run_fences_but_not_fenceless_documents() {
        let fx = Fx::new(&["crates/demo", "tests/suite"]);
        fx.pkg("crates/demo", "demo", Some(C), Some(OK));
        fx.pkg(
            "tests/suite",
            "suite",
            Some(""),
            Some("# suite\n\nProse only.\n"),
        );
        let notes = "crates/demo/docs/notes.md";
        fx.w(notes, "# Notes\n\n```toml\n[demo]\n```\n");
        assert_eq!(
            fx.k(&[R, notes]),
            ["tests/suite/README.md:no-usage-example"]
        );

        let no_run = "# d\n\n```rust,no_run\nlet x = 1 + 1;\nassert_eq!(x, 2);\n```\n";
        Fx::demo("", Some(no_run)).tag(R, "unbound-rust-example");
        Fx::demo(C, Some(no_run)).ok(&[R]);
    }

    #[test]
    fn denies_rust_ignore_empty_and_invalid_cfg_carriers() {
        let ign = "```rust,ignore\nlet x = 1 + 1;\n```\n";
        let g = "docs/guides/perf.md";
        let gc =
            "#[cfg(doctest)]\n#[doc = include_str!(\"../../../docs/guides/perf.md\")]\nmod g {}\n";
        let fx = Fx::demo(&format!("{C}{gc}"), Some(&format!("# d\n\n{ign}")));
        fx.w(g, &format!("# P\n\n{ign}"));
        let got = fx.k(&[R, g]);
        for p in [R, g] {
            let k = format!("{p}:ignored-rust-example");
            assert!(got.contains(&k), "{got:?}");
        }

        let empty = "# d\n\n```rust\n// comment only\nuse std::fmt;\n```\n";
        assert_eq!(
            Fx::demo(C, Some(empty)).k(&[R]),
            [
                format!("{R}:empty-rust-example"),
                format!("{R}:no-usage-example")
            ]
        );

        for attr in ["#[cfg(not(doctest))]", "#[cfg(any(test, doctest))]"] {
            let lib = format!("{attr}\n#[doc = include_str!(\"../README.md\")]\nmod r {{}}\n");
            Fx::demo(&lib, Some(OK)).tag(R, "unbound-rust-example");
        }
        let lib = "#[cfg(all(not(target_arch = \"wasm32\"), doctest, feature = \"dsp\"))]\n#[doc = include_str!(\"../README.md\")]\nmod r {}\n";
        Fx::demo(lib, Some(OK)).ok(&[R]);
    }
}
