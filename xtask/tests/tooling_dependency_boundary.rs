use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use guppy::{
    MetadataCommand,
    graph::{
        PackageGraph,
        cargo::{BuildPlatform, CargoOptions, CargoResolverVersion, CargoSet},
        feature::StandardFeatures,
    },
    platform::{Platform, TargetFeatures},
};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Hakari {
    hakari_package: String,
    platforms: Vec<String>,
    resolver: CargoResolverVersion,
}

fn workspace_root() -> Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .context("xtask manifest must be inside the workspace")
}

fn load_graph(root: &Path, locked: bool) -> Result<PackageGraph> {
    let mut command = MetadataCommand::new();
    command
        .current_dir(root)
        .manifest_path(root.join("Cargo.toml"));
    let mut options = vec!["--offline".to_owned()];
    if locked {
        options.push("--locked".to_owned());
    }
    Ok(command.other_options(options).build_graph()?)
}

fn forbidden(name: &str, hack: &str) -> bool {
    name == hack
        || [
            "alsa",
            "audio-codec-algorithms",
            "audioadapter",
            "biquad",
            "bungee",
            "cpal",
            "cudarc",
            "fearless_simd",
            "firewheel",
            "fixed-resample",
            "glide",
            "kithara-audio",
            "kithara-dsp",
            "kithara-effects",
            "kithara-host",
            "kithara-output",
            "kithara-play",
            "kithara-render",
            "kithara-resampler",
            "kithara-stretch",
            "kithara-warp",
            "naga",
            "ort",
            "realfft",
            "rten",
            "rubato",
            "rustfft",
            "signalsmith-stretch",
            "symphonia",
            "wgpu",
        ]
        .iter()
        .any(|prefix| {
            name == *prefix
                || name
                    .strip_prefix(*prefix)
                    .is_some_and(|suffix| suffix.starts_with('-'))
        })
}

fn forbidden_paths(set: &CargoSet<'_>, owner: &str, hack: &str) -> Result<Vec<String>> {
    let root = set.package_graph().workspace().member_by_name(owner)?;
    let mut edges = BTreeMap::<_, Vec<_>>::new();
    for (links, from, to, kind) in [
        (
            set.target_links().collect::<Vec<_>>(),
            BuildPlatform::Target,
            BuildPlatform::Target,
            "normal",
        ),
        (
            set.build_dep_links().collect(),
            BuildPlatform::Target,
            BuildPlatform::Host,
            "build",
        ),
        (
            set.proc_macro_links().collect(),
            BuildPlatform::Target,
            BuildPlatform::Host,
            "proc-macro",
        ),
        (
            set.host_links().collect(),
            BuildPlatform::Host,
            BuildPlatform::Host,
            "normal/build",
        ),
    ] {
        for link in links {
            edges
                .entry((link.from().id(), from))
                .or_default()
                .push((link.to(), to, kind));
        }
    }
    let mut pending = VecDeque::from([(root, BuildPlatform::Target, format!("{owner} [Target]"))]);
    let mut visited = BTreeSet::new();
    let mut paths = Vec::new();
    while let Some((package, platform, path)) = pending.pop_front() {
        if !visited.insert((package.id(), platform)) {
            continue;
        }
        if forbidden(package.name(), hack) {
            paths.push(path.clone());
        }
        for &(dependency, destination, kind) in
            edges.get(&(package.id(), platform)).into_iter().flatten()
        {
            pending.push_back((
                dependency,
                destination,
                format!("{path} --{kind}--> {} [{destination:?}]", dependency.name()),
            ));
        }
    }
    Ok(paths)
}

fn check_graph(
    graph: &PackageGraph,
    owner: &str,
    hakari: &Hakari,
    host: &Platform,
) -> Result<Vec<String>> {
    anyhow::ensure!(
        !hakari.platforms.is_empty(),
        "Hakari must configure target platforms"
    );
    let root = graph.workspace().member_by_name(owner)?;
    let mut failures = Vec::new();
    for target in &hakari.platforms {
        let mut options = CargoOptions::new();
        options
            .set_resolver(hakari.resolver)
            .set_include_dev(false)
            .set_host_platform(host.clone())
            .set_target_platform(Platform::new(target.clone(), TargetFeatures::Unknown)?);
        // Resolve only the tool's defaults, not other workspace members' feature unions.
        let set = root
            .to_feature_set(StandardFeatures::Default)
            .into_cargo_set(&options)?;
        for path in forbidden_paths(&set, owner, &hakari.hakari_package)? {
            failures.push(format!(
                "host={}, target={target}: {path}",
                host.triple_str()
            ));
        }
    }
    Ok(failures)
}

#[test]
fn xtask_normal_and_build_graph_is_audio_free_on_hakari_targets() -> Result<()> {
    let root = workspace_root()?;
    let hakari: Hakari = toml::from_str(&fs::read_to_string(root.join(".config/hakari.toml"))?)?;
    let graph = load_graph(&root, true)?;
    // Fail on a stale configured package identity rather than silently weakening the guard.
    graph.workspace().member_by_name(&hakari.hakari_package)?;
    let failures = check_graph(
        &graph,
        env!("CARGO_PKG_NAME"),
        &hakari,
        &Platform::build_target()?,
    )?;
    assert!(
        failures.is_empty(),
        "host tooling reached product dependencies:\n{}",
        failures.join("\n")
    );
    Ok(())
}

fn write_package(root: &Path, name: &str, extra: &str) -> Result<()> {
    let directory = root.join(name);
    fs::create_dir_all(directory.join("src"))?;
    fs::write(directory.join("src/lib.rs"), "")?;
    fs::write(
        directory.join("Cargo.toml"),
        format!("[package]\nname = {name:?}\nversion = '0.0.0'\nedition = '2021'\n{extra}"),
    )?;
    Ok(())
}

fn fixture_paths(
    section: &str,
    proc_macro: bool,
    bridge_dependencies: &str,
) -> Result<Vec<String>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\n    'tool',\n    'bridge',\n    'application-union',\n    'alsa-sys',\n    'rubato',\n    'symphonia-core',\n    'audioadapter-buffers',\n]\nresolver = '2'\n",
    )?;
    for package in [
        "application-union",
        "alsa-sys",
        "rubato",
        "symphonia-core",
        "audioadapter-buffers",
    ] {
        write_package(root, package, "")?;
    }
    write_package(
        root,
        "bridge",
        &format!("[lib]\nproc-macro = {proc_macro}\n{bridge_dependencies}"),
    )?;
    write_package(
        root,
        "tool",
        &format!("[{section}]\nbridge = {{ path = '../bridge' }}\n"),
    )?;
    if section == "build-dependencies" {
        fs::write(root.join("tool/build.rs"), "fn main() {}\n")?;
    }
    let hakari = Hakari {
        hakari_package: "application-union".to_owned(),
        platforms: vec!["wasm32-unknown-unknown".to_owned()],
        resolver: CargoResolverVersion::V2,
    };
    check_graph(
        &load_graph(root, false)?,
        "tool",
        &hakari,
        &Platform::new("x86_64-unknown-linux-gnu", TargetFeatures::Unknown)?,
    )
}

#[test]
fn controlled_graph_reports_normal_build_and_proc_macro_paths() -> Result<()> {
    let dependencies = "[dependencies]\napplication-union = { path = '../application-union' }\n";
    for (section, proc_macro, edge) in [
        ("dependencies", false, "--normal--> bridge [Target]"),
        ("build-dependencies", false, "--build--> bridge [Host]"),
        ("dependencies", true, "--proc-macro--> bridge [Host]"),
    ] {
        let paths = fixture_paths(section, proc_macro, dependencies)?;
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(paths[0].contains(edge), "{paths:?}");
        assert!(paths[0].contains("application-union"), "{paths:?}");
    }
    Ok(())
}

#[test]
fn dev_only_and_inactive_target_edges_are_allowed() -> Result<()> {
    assert!(
        fixture_paths(
            "dev-dependencies",
            false,
            "[dependencies]\napplication-union = { path = '../application-union' }\n"
        )?
        .is_empty()
    );
    assert!(
        fixture_paths(
            "dependencies",
            false,
            "[dev-dependencies]\napplication-union = { path = '../application-union' }\n"
        )?
        .is_empty()
    );
    let linux_only = "[target.'cfg(target_os = \"linux\")'.dependencies]\napplication-union = { path = '../application-union' }\n";
    assert!(fixture_paths("dependencies", false, linux_only)?.is_empty());
    // Both build dependencies and proc macros evaluate their own dependencies on the host.
    for (section, proc_macro) in [("dependencies", true), ("build-dependencies", false)] {
        let paths = fixture_paths(section, proc_macro, linux_only)?;
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(paths[0].contains("application-union [Host]"), "{paths:?}");
    }
    Ok(())
}

#[test]
fn audio_dependency_without_workspace_hack_is_also_rejected() -> Result<()> {
    let paths = fixture_paths(
        "dependencies",
        false,
        "[dependencies]\nalsa-sys = { path = '../alsa-sys' }\n",
    )?;
    assert_eq!(paths.len(), 1, "{paths:?}");
    assert!(paths[0].contains("alsa-sys [Target]"), "{paths:?}");
    Ok(())
}

#[test]
fn transitive_audio_crates_without_alsa_or_workspace_hack_are_rejected() -> Result<()> {
    for crate_name in ["rubato", "symphonia-core", "audioadapter-buffers"] {
        let paths = fixture_paths(
            "dependencies",
            false,
            &format!("[dependencies]\n{crate_name} = {{ path = '../{crate_name}' }}\n"),
        )?;
        assert_eq!(paths.len(), 1, "{crate_name}: {paths:?}");
        assert!(
            paths[0].contains(&format!(
                "--normal--> bridge [Target] --normal--> {crate_name} [Target]"
            )),
            "{crate_name}: {paths:?}"
        );
    }
    Ok(())
}
