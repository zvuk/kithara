use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use kithara_devtools::{
    common::project::ProjectConfig,
    test::{ResolvedLane, resolve_lane_for_workspace},
};
use serde_json::Value;

pub(super) fn resolve(
    root: &Path,
    config: &ProjectConfig,
    target: &str,
    product: &super::super::composition::Features,
    filter: Option<&str>,
) -> Result<(Vec<ResolvedLane>, Vec<String>)> {
    let extension = crate::config::KitharaExt::from_project_config(config)?;
    let lane_name = &extension.android.test_lane;
    let mut candidates = config.clone();
    let lane = candidates
        .test
        .lanes
        .get_mut(lane_name)
        .with_context(|| format!("Android test lane `{lane_name}` is missing"))?;
    let mut packages: BTreeSet<String> = lane.cargo.packages.iter().cloned().collect();
    packages.extend(product.keys().cloned());
    lane.cargo.packages = packages.into_iter().collect();
    lane.default_features.extend(
        crate::android::device_features(crate::BuildProfile::Debug)
            .split(',')
            .map(str::to_owned),
    );
    lane.default_features
        .extend(product.iter().flat_map(|(package, features)| {
            features
                .iter()
                .map(move |feature| format!("{package}/{feature}"))
        }));
    let args = vec![
        format!("--lane={lane_name}"),
        "--platform=android".into(),
        "--no-default-features".into(),
        "--features".into(),
        "kithara-test-utils/android,kithara-test-utils/hang".into(),
        "--target".into(),
        target.into(),
        "--profile".into(),
        "android".into(),
        "--list-type".into(),
        "binaries-only".into(),
        "--message-format".into(),
        "json".into(),
    ];
    let mut query = args.clone();
    if let Some(filter) = filter {
        query.push(format!("--narrow={filter}"));
    }
    let (selected, passthrough) = resolve_lane_for_workspace(
        &candidates,
        root,
        &query,
        kithara_test_args::discovery::test_targets_for_platform,
    )?;
    let mut builds = Vec::<ResolvedLane>::new();
    for package in &selected.cargo.packages {
        let mut query = args.clone();
        // The real-clock matrix ignores itself under Flash, so its package resolves without it.
        if package == "kithara-host-real-media-tests" {
            query.push("--flash=off".into());
        }
        let package_filter = format!("package(={package})");
        let narrow = filter.map_or_else(
            || package_filter.clone(),
            |filter| format!("({package_filter}) & ({filter})"),
        );
        query.push(format!("--narrow={narrow}"));
        let (build, extra) = resolve_lane_for_workspace(
            &candidates,
            root,
            &query,
            kithara_test_args::discovery::test_targets_for_platform,
        )?;
        ensure!(
            extra == passthrough,
            "Android package selections disagree on runner arguments"
        );
        builds.push(build);
    }
    Ok((builds, passthrough))
}

/// Exact libtest name filters; an empty filter runs a fully selected binary.
pub(super) fn filters(bytes: &[u8]) -> Result<BTreeMap<PathBuf, Vec<String>>> {
    let inventory: Value = serde_json::from_slice(bytes)?;
    let suites = inventory["rust-suites"]
        .as_object()
        .context("Android selection has no Rust suites")?;
    let mut plan = BTreeMap::new();
    for (id, suite) in suites {
        ensure!(
            !id.is_empty() && suite["binary-id"].as_str() == Some(id),
            "Android selection has an inconsistent binary identity"
        );
        match suite["status"].as_str() {
            Some("listed") => {}
            Some("skipped" | "skipped-default-filter") => continue,
            status => bail!("Android selection has unknown suite status {status:?}"),
        }
        let path = suite["binary-path"]
            .as_str()
            .filter(|path| !path.is_empty())
            .context("Android selection has no binary path")?;
        let cases = suite["testcases"]
            .as_object()
            .context("Android selection has no test cases")?;
        let mut runnable = 0;
        let mut selected = Vec::new();
        for (name, case) in cases {
            ensure!(!name.is_empty(), "Android selection has an empty test name");
            let ignored = case["ignored"]
                .as_bool()
                .context("Android selection has no ignored flag")?;
            runnable += usize::from(!ignored);
            match case["filter-match"]["status"].as_str() {
                Some("matches") if !ignored => selected.push(name.clone()),
                Some("matches" | "mismatch") => {}
                status => bail!("Android selection has unknown case status {status:?}"),
            }
        }
        if selected.is_empty() {
            continue;
        }
        if selected.len() == runnable {
            selected.clear();
        }
        selected.sort();
        ensure!(
            plan.insert(PathBuf::from(path), selected).is_none(),
            "Android selection repeats binary {path}"
        );
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;

    fn workspace() -> (
        tempfile::TempDir,
        ProjectConfig,
        super::super::super::composition::Features,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"ffi\", \"runtime\", \"portable\", \"suite\", \"support\"]\n").unwrap();
        for (dir, name, extra) in [
            (
                "ffi",
                "kithara-ffi",
                "[features]\nuniffi=[]\nandroid=[\"runtime/android\"]\ndev=[]\ntest=[]\nstandard=[]\n[dependencies]\nruntime={path=\"../runtime\",features=[\"mandatory\"]}\nportable={path=\"../portable\"}\n",
            ),
            (
                "runtime",
                "runtime",
                "[features]\nandroid=[]\nmandatory=[]\n[dependencies]\nkithara-test-utils={path=\"../support\"}\n",
            ),
            (
                "support",
                "kithara-test-utils",
                "[features]\nandroid=[]\nhang=[]\n",
            ),
            ("portable", "portable", ""),
            (
                "suite",
                "suite",
                "[dependencies]\nruntime={path=\"../runtime\"}\nkithara-test-utils={path=\"../support\"}\n",
            ),
        ] {
            fs::create_dir_all(root.join(dir).join("src")).unwrap();
            fs::write(
                root.join(dir).join("Cargo.toml"),
                format!("[package]\nname=\"{name}\"\nversion=\"0.0.0\"\nedition=\"2024\"\n{extra}"),
            )
            .unwrap();
            fs::write(
                root.join(dir).join("src/lib.rs"),
                "#[test] fn portable() {}\n",
            )
            .unwrap();
        }
        fs::write(
            root.join("runtime/src/lib.rs"),
            "#[kithara::test(platform = android)] fn native() {}\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("runtime/tests")).unwrap();
        fs::write(
            root.join("runtime/tests/portable.rs"),
            "#[test] fn portable() {}\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("suite/tests/nested")).unwrap();
        fs::write(
            root.join("suite/tests/mixed.rs"),
            "#[path=\"nested/contracts.rs\"] mod contracts;\n#[test] fn portable_sibling() {}\n",
        )
        .unwrap();
        fs::write(
            root.join("suite/tests/nested/contracts.rs"),
            "#[kithara::test(platform = all)] fn native() {}\n",
        )
        .unwrap();
        fs::write(
            root.join("suite/tests/portable.rs"),
            "#[test] fn portable() {}\n",
        )
        .unwrap();
        let mut config = ProjectConfig::load(&crate::testing::workspace::root()).unwrap();
        let lane = config.test.lanes.get_mut("android").unwrap();
        lane.cargo.packages = vec!["suite".into()];
        lane.default_flash = Some(false);
        lane.default_features.clear();
        (
            directory,
            config,
            BTreeMap::from([
                (
                    "kithara-ffi".into(),
                    BTreeSet::from(["android".into(), "uniffi".into(), "standard".into()]),
                ),
                (
                    "runtime".into(),
                    BTreeSet::from(["android".into(), "mandatory".into()]),
                ),
                ("portable".into(), BTreeSet::new()),
            ]),
        )
    }

    #[test]
    fn declarations_narrow_product_and_detached_targets_before_build() {
        let (directory, config, product) = workspace();
        let (lanes, extra) = resolve(
            directory.path(),
            &config,
            "aarch64-linux-android",
            &product,
            None,
        )
        .unwrap();
        assert_eq!(
            lanes
                .iter()
                .flat_map(|lane| lane.cargo.packages.clone())
                .collect::<Vec<_>>(),
            ["runtime", "suite"]
        );
        assert!(lanes[0].cargo.lib);
        assert!(lanes[0].cargo.tests.is_empty());
        assert!(
            !lanes[1].cargo.lib,
            "the portable suite library must not build"
        );
        assert_eq!(lanes[1].cargo.tests, ["mixed"]);
        assert!(
            lanes[0]
                .features
                .iter()
                .any(|feature| feature == "runtime/android")
        );
        assert!(extra.windows(2).any(|args| args
            == [
                "--features",
                "kithara-test-utils/android,kithara-test-utils/hang"
            ]));
    }

    #[test]
    fn caller_scope_intersects_the_platform_before_build() {
        let (directory, config, product) = workspace();
        let (lanes, _) = resolve(
            directory.path(),
            &config,
            "aarch64-linux-android",
            &product,
            Some("package(=suite)"),
        )
        .unwrap();
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].cargo.packages, ["suite"]);
        assert!(!lanes[0].cargo.lib);
        assert_eq!(lanes[0].cargo.tests, ["mixed"]);
    }

    #[test]
    fn narrowed_packages_retain_the_resolved_product_dependency_features() {
        let (directory, config, product) = workspace();
        let (lanes, _) = resolve(
            directory.path(),
            &config,
            "aarch64-linux-android",
            &product,
            None,
        )
        .unwrap();
        assert!(lanes.iter().all(|lane| {
            lane.features
                .iter()
                .any(|feature| feature == "runtime/mandatory")
        }));
    }

    #[test]
    fn an_empty_declared_selection_never_builds_the_whole_lane() {
        let (directory, config, product) = workspace();
        fs::write(
            directory.path().join("runtime/src/lib.rs"),
            "#[test] fn portable() {}\n",
        )
        .unwrap();
        fs::write(
            directory.path().join("suite/tests/nested/contracts.rs"),
            "#[test] fn portable() {}\n",
        )
        .unwrap();
        assert!(
            resolve(
                directory.path(),
                &config,
                "aarch64-linux-android",
                &product,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn real_clock_package_resolves_without_flash() {
        let (directory, mut config, product) = workspace();
        let root = directory.path();
        fs::write(
            root.join("suite/Cargo.toml"),
            "[package]\nname=\"kithara-host-real-media-tests\"\nversion=\"0.0.0\"\nedition=\"2024\"\n[features]\nflash=[]\n[dependencies]\nruntime={path=\"../runtime\"}\nkithara-test-utils={path=\"../support\"}\n",
        )
        .unwrap();
        fs::write(
            root.join("runtime/Cargo.toml"),
            "[package]\nname=\"runtime\"\nversion=\"0.0.0\"\nedition=\"2024\"\n[features]\nandroid=[]\nmandatory=[]\nflash=[]\n[dependencies]\nkithara-test-utils={path=\"../support\"}\n",
        )
        .unwrap();
        let lane = config.test.lanes.get_mut("android").unwrap();
        lane.default_flash = Some(true);
        lane.cargo.packages = vec!["kithara-host-real-media-tests".into()];
        let (lanes, extra) =
            resolve(root, &config, "aarch64-linux-android", &product, None).unwrap();
        let real = lanes
            .iter()
            .find(|lane| lane.cargo.packages == ["kithara-host-real-media-tests"])
            .unwrap();
        assert!(!real.features.iter().any(|feature| feature == "flash"));
        let other = lanes
            .iter()
            .find(|lane| lane.cargo.packages != ["kithara-host-real-media-tests"])
            .unwrap();
        assert!(other.features.iter().any(|feature| feature == "flash"));
        assert!(!extra.iter().any(|arg| arg.starts_with("--flash")));
        let (lanes, _) = resolve(
            root,
            &config,
            "aarch64-linux-android",
            &product,
            Some("package(=kithara-host-real-media-tests)"),
        )
        .unwrap();
        assert_eq!(lanes.len(), 1);
        assert!(!lanes[0].features.iter().any(|feature| feature == "flash"));
    }

    fn inventory() -> Value {
        json!({"rust-suites": {"demo::tests": {
            "binary-id": "demo::tests", "binary-path": "/cargo/deps/demo",
            "status": "listed", "testcases": {
                "selected": {"ignored": false, "filter-match": {"status": "matches"}},
                "excluded": {"ignored": false, "filter-match": {"status": "mismatch"}},
                "ignored": {"ignored": true, "filter-match": {"status": "matches"}}
            }
        }}})
    }

    #[test]
    fn a_filtered_binary_names_only_its_runnable_selected_cases() {
        let mut listing = inventory();
        listing["rust-suites"]["skipped::tests"] = json!({
            "binary-id": "skipped::tests", "status": "skipped-default-filter"
        });
        assert_eq!(
            filters(&serde_json::to_vec(&listing).unwrap()).unwrap(),
            BTreeMap::from([(PathBuf::from("/cargo/deps/demo"), vec!["selected".into()])])
        );
    }

    #[test]
    fn a_fully_selected_binary_keeps_one_unfiltered_batch() {
        let mut listing = inventory();
        listing["rust-suites"]["demo::tests"]["testcases"]["excluded"]["filter-match"]["status"] =
            json!("matches");
        assert_eq!(
            filters(&serde_json::to_vec(&listing).unwrap()).unwrap(),
            BTreeMap::from([(PathBuf::from("/cargo/deps/demo"), Vec::new())])
        );
    }

    #[test]
    fn a_binary_with_no_selected_case_is_not_invoked() {
        let mut listing = inventory();
        listing["rust-suites"]["demo::tests"]["testcases"]["selected"]["filter-match"]["status"] =
            json!("mismatch");
        assert!(
            filters(&serde_json::to_vec(&listing).unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn unknown_selection_states_and_duplicate_images_are_refused() {
        let mut suite = inventory();
        suite["rust-suites"]["demo::tests"]["status"] = json!("unknown");
        let mut case = inventory();
        case["rust-suites"]["demo::tests"]["testcases"]["selected"]["filter-match"]["status"] =
            json!("unknown");
        let mut duplicate = inventory();
        duplicate["rust-suites"]["other::tests"] = duplicate["rust-suites"]["demo::tests"].clone();
        duplicate["rust-suites"]["other::tests"]["binary-id"] = json!("other::tests");
        for listing in [json!({}), suite, case, duplicate] {
            assert!(filters(&serde_json::to_vec(&listing).unwrap()).is_err());
        }
    }
}
