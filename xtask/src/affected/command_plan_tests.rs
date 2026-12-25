use std::{fmt::Write as _, path::PathBuf};

use super::*;

struct Fixture {
    _directory: TempDir,
    root: PathBuf,
    pins: toml::Value,
    base: String,
    catalog: BTreeMap<String, Entry>,
    named: BTreeMap<String, NamedInput>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let packages = [
            ("leaf", &[][..], &[][..]),
            ("middle", &["leaf"][..], &[][..]),
            ("top", &["middle"][..], &["dev-helper"][..]),
            ("dev-helper", &[][..], &[][..]),
            ("independent", &[][..], &[][..]),
            ("runner-dep", &[][..], &[][..]),
            ("xtask", &["runner-dep"][..], &[][..]),
        ];
        let mut members = packages.map(|(name, _, _)| name);
        members.sort_unstable();
        fs::write(
            root.join("Cargo.toml"),
            format!("[workspace]\nresolver = \"3\"\nmembers = {members:?}\n"),
        )?;
        let mut lock = String::from("version = 4\n");
        for name in members {
            let (_, dependencies, dev_dependencies) = packages
                .iter()
                .find(|(package, _, _)| *package == name)
                .context("fixture package missing")?;
            let package = root.join(name);
            fs::create_dir_all(package.join("src"))?;
            let mut manifest =
                format!("[package]\nname = {name:?}\nversion = \"0.1.0\"\nedition = \"2024\"\n");
            for (section, dependencies) in [
                ("dependencies", *dependencies),
                ("dev-dependencies", *dev_dependencies),
            ] {
                writeln!(manifest, "[{section}]")?;
                for dependency in dependencies {
                    writeln!(manifest, "{dependency} = {{ path = \"../{dependency}\" }}")?;
                }
            }
            fs::write(package.join("Cargo.toml"), manifest)?;
            writeln!(lock, "\n[[package]]\nname = {name:?}\nversion = \"0.1.0\"")?;
            let mut dependencies = dependencies
                .iter()
                .chain(*dev_dependencies)
                .collect::<Vec<_>>();
            dependencies.sort_unstable();
            if !dependencies.is_empty() {
                writeln!(lock, "dependencies = {dependencies:?}")?;
            }
            if name == "xtask" {
                fs::write(
                    package.join("src/main.rs"),
                    "mod affected;\nmod ci;\n\nfn main() {}\n",
                )?;
                for (module, child) in [("affected", "attribution"), ("ci", "build_cache")] {
                    let directory = package.join("src").join(module);
                    fs::create_dir_all(&directory)?;
                    fs::write(directory.join("mod.rs"), format!("mod {child};\n"))?;
                    fs::write(directory.join(format!("{child}.rs")), "")?;
                }
            } else {
                fs::write(package.join("src/lib.rs"), "pub fn example() {}\n")?;
            }
        }
        fs::write(root.join("Cargo.lock"), lock)?;
        fs::write(root.join("top/build.rs"), "fn main() {}\n")?;
        for name in ["top", "independent"] {
            let tests = root.join(name).join("tests");
            fs::create_dir(&tests)?;
            fs::write(tests.join("case.rs"), "#[test]\nfn it_runs() {}\n")?;
        }
        fs::write(root.join("runner-dep/src/lib.rs"), "mod input;\n")?;
        fs::write(root.join("runner-dep/src/input.rs"), "")?;
        fs::create_dir(root.join(".config"))?;
        fs::write(root.join(".config/xtask.toml"), CONFIG)?;
        let base = commit_fixture(&root)?;
        let repo = crate::testing::workspace::root();
        let pins = planned_pins(&repo.join(".config/ci-pins.toml"))?;
        let project = ProjectConfig::load(&root)?;
        let ext = KitharaExt::load(&root)?;
        let catalog = configurations(
            &root,
            &project,
            &ext.ci,
            &pins,
            Some(PipelineKind::Main),
            true,
        )?;
        let named = toml::Value::Table(project.affected).try_into()?;
        Ok(Self {
            _directory: directory,
            root,
            pins,
            base,
            catalog,
            named,
        })
    }

    fn plan(&self, path: &str, named: &BTreeMap<String, NamedInput>) -> Result<Vec<Planned>> {
        self.plan_all(&[path], named)
    }

    fn plan_all(
        &self,
        paths: &[&str],
        named: &BTreeMap<String, NamedInput>,
    ) -> Result<Vec<Planned>> {
        plan_changes(
            &PlanContext {
                root: &self.root,
                pins: &self.pins,
                base: &self.base,
                requested: "local",
                kind: PipelineKind::Main,
                base_renderer: None,
            },
            &paths.iter().map(|path| (*path).to_owned()).collect(),
            self.catalog.clone(),
            named,
        )
    }
}

const CONFIG: &str = r#"
[affected."Cargo.lock"]
packages = ["top"]

[test]
default_backend = "none"
default_lane = "top"
nextest_config = ".config/nextest.toml"

[test.net_backends.none]

[test.lanes.top]
cargo.packages = ["top"]
cargo.tests = ["case"]

[test.lanes.independent]
cargo.packages = ["independent"]
cargo.tests = ["case"]

# The configuration that builds the runner itself.
[test.lanes.tooling]
cargo.packages = ["xtask"]

[ext.ci.lanes.top]
program = "just"
kinds_github = ["main"]
steps = [{ args = ["test", "run", "--lane=top"] }]

[ext.ci.lanes.independent]
program = "just"
kinds_github = ["main"]
steps = [{ args = ["test", "run", "--lane=independent"] }]

[ext.ci.lanes.tooling]
program = "just"
kinds_github = ["main"]
steps = [{ args = ["test", "run", "--lane=tooling"] }]
"#;

fn commit_fixture(root: &Path) -> Result<String> {
    for args in [
        &["init", "--quiet"][..],
        &["config", "user.name", "Affected Test"],
        &["config", "user.email", "affected@example.com"],
        &["add", "."],
        &["commit", "--quiet", "-m", "fixture"],
    ] {
        revisions::required_git(root, args)?;
    }
    let head = revisions::required_git(root, &["rev-parse", "HEAD"])?;
    Ok(head.trim_end().to_owned())
}

fn assert_top_only(entries: &[Planned], expected: &str) {
    let [independent, tooling, top] = entries else {
        panic!("expected three fixture configurations");
    };
    assert_eq!(independent.configuration, "independent/1");
    assert!(matches!(independent.decision, Decision::Skip));
    assert_eq!(tooling.configuration, "tooling/1");
    assert!(
        matches!(tooling.decision, Decision::Skip),
        "{}",
        tooling.reason
    );
    assert_eq!(top.configuration, "top/1");
    assert!(matches!(top.decision, Decision::Selected), "{}", top.reason);
    assert_eq!(top.targets, ["top::test::case"]);
    assert_eq!(top.reason, expected);
}

#[test]
fn plan_changes_reaches_transitive_build_and_dev_inputs() -> Result<()> {
    let fixture = Fixture::new()?;
    for path in ["leaf/src/lib.rs", "top/build.rs", "dev-helper/src/lib.rs"] {
        let mut source = fs::OpenOptions::new()
            .append(true)
            .open(fixture.root.join(path))?;
        writeln!(source, "// changed")?;
        assert_top_only(&fixture.plan(path, &fixture.named)?, path);
    }
    Ok(())
}

#[test]
fn a_test_source_and_a_member_manifest_select_the_owning_tests() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = "top/tests/case.rs";
    fs::write(fixture.root.join(path), "#[test]\nfn changed_case() {}\n")?;
    assert_top_only(&fixture.plan(path, &fixture.named)?, path);
    let path = "top/Cargo.toml";
    let mut manifest = fs::OpenOptions::new()
        .append(true)
        .open(fixture.root.join(path))?;
    writeln!(manifest, "[features]\ndefault = [\"extra\"]\nextra = []")?;
    assert_top_only(&fixture.plan(path, &fixture.named)?, path);
    Ok(())
}

#[test]
fn changing_the_renderer_source_requires_full_without_building_another_renderer() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = "xtask/src/main.rs";
    fs::write(
        fixture.root.join(path),
        "compile_error!(\"the planner must not build the renderer\"); fn main() {}\n",
    )?;
    let entries = fixture.plan(path, &fixture.named)?;
    assert_eq!(entries.len(), 3);
    for entry in entries {
        assert!(matches!(entry.decision, Decision::Full));
        assert_eq!(entry.reason, format!("runner source changed: {path}"));
    }
    Ok(())
}

#[test]
fn a_lane_configuration_change_makes_only_its_rendered_entry_full() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let path = ".config/xtask.toml";
    let edited = CONFIG.replace(
        "[test.lanes.top]",
        "[test.lanes.top]\ncargo.profile = \"dev\"",
    );
    fs::write(fixture.root.join(path), edited)?;
    let project = ProjectConfig::load(&fixture.root)?;
    let ext = KitharaExt::load(&fixture.root)?;
    fixture.catalog = configurations(
        &fixture.root,
        &project,
        &ext.ci,
        &fixture.pins,
        Some(PipelineKind::Main),
        true,
    )?;
    let entries = fixture.plan(path, &fixture.named)?;
    let [independent, tooling, top] = entries.as_slice() else {
        panic!("expected three configurations")
    };
    assert!(matches!(independent.decision, Decision::Skip));
    assert!(
        matches!(tooling.decision, Decision::Skip),
        "{}",
        tooling.reason
    );
    assert!(matches!(top.decision, Decision::Full));
    assert_eq!(top.reason, format!("rendered command changed: {path}"));
    Ok(())
}

#[test]
fn a_fragment_change_reaches_named_readers_and_changed_commands() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let path = ".config/xtask/lanes.toml";
    fs::create_dir(fixture.root.join(".config/xtask"))?;
    fs::write(
        fixture.root.join(".config/xtask.toml"),
        "include = ['xtask/lanes.toml']\n[affected.'.config/xtask.toml']\npackages = ['independent']",
    )?;
    let fragment = fixture.root.join(path);
    fs::write(&fragment, CONFIG)?;
    fixture.base = commit_fixture(&fixture.root)?;
    fs::write(
        fragment,
        CONFIG.replace(
            "[test.lanes.top]",
            "[test.lanes.top]\ncargo.profile = 'dev'",
        ),
    )?;
    let project = ProjectConfig::load(&fixture.root)?;
    let ext = KitharaExt::from_project_config(&project)?;
    fixture.catalog = configurations(
        &fixture.root,
        &project,
        &ext.ci,
        &fixture.pins,
        Some(PipelineKind::Main),
        true,
    )?;
    let named = toml::Value::Table(project.affected).try_into()?;
    let entries = fixture.plan(path, &named)?;
    let [independent, tooling, top] = entries.as_slice() else {
        panic!("expected three configurations")
    };
    assert!(matches!(independent.decision, Decision::Selected));
    assert_eq!(independent.reason, path);
    assert!(matches!(tooling.decision, Decision::Skip));
    assert!(matches!(top.decision, Decision::Full));
    assert_eq!(top.reason, format!("rendered command changed: {path}"));
    Ok(())
}

#[test]
fn a_lockfile_edit_without_a_graph_change_still_runs_declared_readers() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut lock = fs::OpenOptions::new()
        .append(true)
        .open(fixture.root.join("Cargo.lock"))?;
    writeln!(lock, "# no package changes")?;
    let undeclared = fixture.plan("Cargo.lock", &BTreeMap::new())?;
    assert_eq!(undeclared.len(), 3);
    assert!(
        undeclared
            .iter()
            .all(|entry| matches!(entry.decision, Decision::Skip))
    );
    assert_top_only(&fixture.plan("Cargo.lock", &fixture.named)?, "Cargo.lock");
    Ok(())
}

#[test]
fn a_change_confined_to_ci_orchestration_selects_only_the_configuration_that_builds_it()
-> Result<()> {
    let fixture = Fixture::new()?;
    let path = "xtask/src/ci/build_cache.rs";
    fs::write(fixture.root.join(path), "pub fn changed() {}\n")?;
    let entries = fixture.plan(path, &fixture.named)?;
    let [independent, tooling, top] = entries.as_slice() else {
        panic!("expected three fixture configurations");
    };
    for entry in [independent, tooling, top] {
        assert!(
            !entry.reason.starts_with("runner source changed"),
            "{}: {}",
            entry.configuration,
            entry.reason
        );
    }
    assert!(
        matches!(independent.decision, Decision::Skip),
        "{}",
        independent.reason
    );
    assert!(matches!(top.decision, Decision::Skip), "{}", top.reason);
    assert!(
        !matches!(tooling.decision, Decision::Skip),
        "the configuration that builds the runner must still run: {}",
        tooling.reason
    );
    Ok(())
}

#[test]
fn a_change_that_mixes_orchestration_with_product_source_still_requires_full() -> Result<()> {
    let fixture = Fixture::new()?;
    let orchestration = "xtask/src/ci/build_cache.rs";
    fs::write(fixture.root.join(orchestration), "pub fn changed() {}\n")?;
    fs::write(fixture.root.join("top/src/lib.rs"), "pub fn changed() {}\n")?;
    let entries = fixture.plan_all(&[orchestration, "top/src/lib.rs"], &fixture.named)?;
    assert_eq!(entries.len(), 3);
    for entry in entries {
        assert!(matches!(entry.decision, Decision::Full));
        assert_eq!(
            entry.reason,
            format!("runner source changed: {orchestration}")
        );
    }
    Ok(())
}

#[test]
fn the_planners_own_source_still_requires_full() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = "xtask/src/affected/attribution.rs";
    fs::write(fixture.root.join(path), "pub fn changed() {}\n")?;
    let entries = fixture.plan(path, &fixture.named)?;
    assert_eq!(entries.len(), 3);
    for entry in entries {
        assert!(matches!(entry.decision, Decision::Full));
        assert_eq!(entry.reason, format!("runner source changed: {path}"));
    }
    Ok(())
}

#[test]
fn a_module_reached_only_by_the_runner_makes_every_entry_full() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = "runner-dep/src/input.rs";
    fs::write(fixture.root.join(path), "pub fn changed() {}\n")?;
    let entries = fixture.plan(path, &fixture.named)?;
    assert_eq!(entries.len(), 3);
    for entry in entries {
        assert!(matches!(entry.decision, Decision::Full));
        assert_eq!(entry.reason, format!("runner source changed: {path}"));
    }
    Ok(())
}

#[test]
fn a_changed_runner_feature_makes_every_entry_full() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = "runner-dep/Cargo.toml";
    let mut manifest = fs::OpenOptions::new()
        .append(true)
        .open(fixture.root.join(path))?;
    writeln!(manifest, "[features]\ndefault = [\"extra\"]\nextra = []")?;
    let entries = fixture.plan(path, &fixture.named)?;
    assert_eq!(entries.len(), 3);
    for entry in entries {
        assert!(matches!(entry.decision, Decision::Full));
        assert_eq!(entry.reason, format!("runner build graph changed: {path}"));
    }
    Ok(())
}

#[test]
fn a_path_unit_outside_workspace_metadata_is_rejected() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.root.join("Cargo.toml");
    let manifest = fs::read_to_string(&path)?;
    let manifest = manifest.replace("\"runner-dep\", ", "");
    fs::write(&path, format!("{manifest}exclude = [\"runner-dep\"]\n"))?;
    let error = fixture
        .plan("Cargo.toml", &fixture.named)
        .err()
        .context("an excluded runner dependency must fail planning")?;
    assert!(
        error.to_string().contains("outside workspace metadata"),
        "{error:#}"
    );
    Ok(())
}
