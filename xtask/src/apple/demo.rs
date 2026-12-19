use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs,
    io::{ErrorKind, Write},
    path::{Path as FsPath, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use kithara_devtools::{
    Ctx,
    common::tools::ToolsConfig,
    lease::{self, Lease},
};
use regex::Regex;
use serde::Deserialize;
use tracing::warn;

use super::{AppleCommand, require_local_framework};
use crate::{
    ci::{apple_derived_data_beside, process::Process},
    consts,
};

pub(super) fn run(command: AppleCommand, ctx: &Ctx) -> Result<()> {
    execute(
        command,
        &Process::new(&ctx.root, BTreeMap::new()),
        &ctx.config.tools,
    )
}

fn execute(command: AppleCommand, process: &Process, tools: &ToolsConfig) -> Result<()> {
    match command {
        AppleCommand::Xcode => {
            prepare(false, process, tools)?;
            process.run(
                tools.program("open"),
                &["apple/Examples/KitharaDemo/KitharaDemo.xcodeproj"],
                "open demo project",
            )
        }
        AppleCommand::Ios {
            scheme,
            destination,
            skip_build,
        } => {
            prepare(skip_build, process, tools)?;
            let derived = prepare_derived_data(process)?;
            process.run_command(
                derived
                    .xcodebuild(process, tools, &scheme, &destination)
                    .args(["ARCHS=arm64", "build"]),
                "build iOS demo",
            )
        }
        AppleCommand::Test { skip_build } => {
            let action = xcode_action(process)?;
            let building = action == "build-for-testing";
            let destination = if building
                && process
                    .environment_var("KITHARA_IOS_DESTINATION")
                    .is_none_or(|value| value.is_empty())
            {
                "generic/platform=iOS Simulator".to_owned()
            } else {
                ios_destination(process, tools)?
            };
            let server = if building {
                None
            } else {
                Some(test_server(process)?)
            };
            prepare(skip_build, process, tools)?;
            let derived = prepare_derived_data(process)?;
            if action == "test-without-building" && !xctestrun_present(derived.path())? {
                bail!(
                    "test-without-building found no xctestrun under {}; refusing to compile",
                    derived.path().display()
                );
            }
            let formatter = process
                .environment_path("KITHARA_IOS_XCBEAUTIFY")
                .filter(|path| !path.as_os_str().is_empty());
            let owned_results = process
                .environment_path("KITHARA_IOS_RESULT_DIR")
                .filter(|path| !path.as_os_str().is_empty());
            let results = owned_results
                .as_deref()
                .unwrap_or_else(|| FsPath::new("target/xcresult"));
            let bundle = results.join(consts::IOS_RESULT_BUNDLE);
            let absolute_bundle = process.root().join(&bundle);
            if !building && absolute_bundle.exists() {
                fs::remove_dir_all(&absolute_bundle)
                    .context("remove previous iOS result bundle")?;
            }
            if !building {
                fs::create_dir_all(process.root().join(results))?;
            }
            let mut command =
                derived.xcodebuild(process, tools, "KitharaDemoUnitTests_iOS", &destination);
            if building {
                command.args([
                    "build-for-testing",
                    "ARCHS=arm64",
                    "SWIFT_ENABLE_EXPLICIT_MODULES=NO",
                ]);
            } else {
                command
                    .args([action, "-resultBundlePath"])
                    .arg(&bundle)
                    .args(["ARCHS=arm64", "SWIFT_ENABLE_EXPLICIT_MODULES=NO"]);
                if let Some(server) = server {
                    command.env("TEST_RUNNER_KITHARA_TEST_SERVER_URL", server);
                }
                if owned_results.is_some() {
                    command.args(["-parallel-testing-enabled", "NO"]);
                }
            }
            if let Some(formatter) = formatter {
                let raw = absolute_bundle.with_extension("log");
                if let Some(parent) = raw.parent() {
                    fs::create_dir_all(parent).with_context(|| {
                        format!("creating iOS log directory {}", parent.display())
                    })?;
                }
                command = formatted_xcodebuild(process, &command, &formatter, &raw);
            }
            let label = if building {
                "build iOS unit suite"
            } else {
                "test iOS unit suite"
            };
            process.run_command(&mut command, label)
        }
        AppleCommand::IntegrationRegressions {
            name,
            skip_framework,
        } => integration_regressions(name.as_deref(), skip_framework, process, tools),
        AppleCommand::Doc { hosting_base } => {
            process.run(
                tools.program("just"),
                &["_xtask", "apple", "docgen"],
                "generate Apple documentation extensions",
            )?;
            fs::create_dir_all(process.root().join("docs-build"))?;
            let mut command = process.command(tools.program("swift"));
            command
                .args([
                    "package",
                    "--allow-writing-to-directory",
                    "./docs-build",
                    "generate-documentation",
                    "--target",
                    "Kithara",
                    "--target",
                    "KitharaRx",
                    "--enable-experimental-combined-documentation",
                    "--output-path",
                    "./docs-build/Kithara.doccarchive",
                ])
                .env("KITHARA_LOCAL_DEV", "1");
            if let Some(base) = hosting_base {
                command.args([
                    "--transform-for-static-hosting",
                    "--hosting-base-path",
                    &base,
                ]);
            }
            process.run_command(&mut command, "build Swift documentation")
        }
        _ => bail!("Apple build commands must use their build owner"),
    }
}

fn formatted_xcodebuild(
    process: &Process,
    xcodebuild: &Command,
    formatter: &FsPath,
    raw: &FsPath,
) -> Command {
    let mut command = process.command("/bin/bash");
    command
        .arg("-c")
        .arg(
            r#"
raw=$1
formatter=$2
shift 2
"$@" 2>&1 | /usr/bin/tee "$raw" | {
    "$formatter" --is-ci
    status=$?
    /bin/cat >/dev/null
    exit "$status"
}
statuses=("${PIPESTATUS[@]}")
for status in "${statuses[@]}"; do
    if (( status != 0 )); then
        exit "$status"
    fi
done
"#,
        )
        .arg("xcodebuild-log")
        .arg(raw)
        .arg(formatter)
        .arg(xcodebuild.get_program())
        .args(xcodebuild.get_args())
        .envs(
            xcodebuild
                .get_envs()
                .filter_map(|(key, value)| value.map(|value| (key, value))),
        )
        .env("NSUnbufferedIO", "YES");
    command
}

fn prepare(skip_build: bool, process: &Process, tools: &ToolsConfig) -> Result<()> {
    if skip_build {
        require_local_framework(process.root())?;
    } else {
        process.run(
            tools.program("just"),
            &["_xtask", "apple", "build", "--profile", "debug"],
            "build debug Apple framework",
        )?;
    }
    generate_project(process, tools)
}

fn generate_project(process: &Process, tools: &ToolsConfig) -> Result<()> {
    let project = process
        .root()
        .join("apple/Examples/KitharaDemo/project.yml");
    let original = fs::read_to_string(&project).context("read demo project specification")?;
    let local = original
        .lines()
        .filter(|line| !line.contains("from:"))
        .map(|line| line.replace("url: https://github.com/zvuk/kithara", "path: ../../.."))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(&project, local).context("select local Swift package")?;
    let result = (|| {
        process.run_command(
            process
                .command_in(tools.program("xcrun"), "apple/Examples/KitharaDemo")
                .args(["--sdk", "macosx", "swift", "scripts/bake-secrets.swift"])
                .env_remove("SDKROOT"),
            "bake demo secrets",
        )?;
        process.run_command(
            process
                .command_in(tools.program("xcodegen"), "apple/Examples/KitharaDemo")
                .arg("generate")
                .env_remove("SDKROOT")
                .env("KITHARA_LOCAL_DEV", "1"),
            "generate local demo project",
        )
    })();
    fs::write(&project, original).context("restore demo project specification")?;
    result
}

/// Resolves symlinks on the deepest existing ancestor so Xcode receives the
/// physical lane directory instead of CI's `build -> <slot>` alias, keeping
/// `-fmodules-cache-path` and `ClangImporter` `realpath()` identical.
fn canonicalize_existing(path: &FsPath) -> PathBuf {
    let mut suffix = Vec::new();
    let mut current = path;
    loop {
        if let Ok(canonical) = fs::canonicalize(current) {
            return suffix
                .into_iter()
                .rev()
                .fold(canonical, |acc, part| acc.join(part));
        }
        let Some(name) = current.file_name() else {
            return path.to_path_buf();
        };
        suffix.push(name.to_os_string());
        let Some(parent) = current.parent() else {
            return path.to_path_buf();
        };
        current = parent;
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(super) struct PreparedDerivedData {
    #[field(get, vis = "pub(super)")]
    path: PathBuf,
    _lease: Option<Lease>,
}

impl PreparedDerivedData {
    pub(super) fn apply_xcodebuild_args(
        &self,
        command: &mut Command,
        project: &FsPath,
        scheme: &str,
        destination: &str,
    ) {
        apply_xcodebuild_args(command, project, scheme, destination, &self.path);
    }

    fn xcodebuild(
        &self,
        process: &Process,
        tools: &ToolsConfig,
        scheme: &str,
        destination: &str,
    ) -> Command {
        xcodebuild(process, tools, scheme, destination, &self.path)
    }
}

struct DerivedDataLayout {
    path: PathBuf,
    legacy_nested: Option<PathBuf>,
    lease_sibling: bool,
}

fn derived_data_layout(process: &Process) -> DerivedDataLayout {
    let Some(target_dir) = process
        .environment_path("CARGO_TARGET_DIR")
        .filter(|path| !path.as_os_str().is_empty())
    else {
        let parent = process.root().join("apple/Examples/KitharaDemo/build");
        return DerivedDataLayout {
            path: canonicalize_existing(&parent).join("DerivedData"),
            legacy_nested: None,
            lease_sibling: false,
        };
    };

    let resolved = if target_dir.is_relative() {
        process.root().join(target_dir)
    } else {
        target_dir
    };
    let canonical_target = canonicalize_existing(&resolved);
    let canonical_root = canonicalize_existing(process.root());
    let nested = canonical_target.join(consts::APPLE_DERIVED_DATA_DIR);
    let inside_checkout = canonical_target.starts_with(&canonical_root);
    let via_symlink = resolved != canonical_target
        && fs::symlink_metadata(&resolved).is_ok_and(|meta| meta.file_type().is_symlink());
    // External or symlink-aliased Cargo targets are exposed at `<checkout>/target`.
    // Keeping DerivedData inside them lets Xcode walk `target/apple-derived-data`
    // and open SwiftPM checkouts as Folder containers before resolving packages.
    if (!inside_checkout || via_symlink)
        && let Some(sibling) = apple_derived_data_beside(&canonical_target)
    {
        return DerivedDataLayout {
            path: sibling,
            legacy_nested: Some(nested),
            lease_sibling: true,
        };
    }

    DerivedDataLayout {
        path: nested,
        legacy_nested: None,
        lease_sibling: false,
    }
}

/// Canonical Xcode build root for this job, without creating or resetting it.
pub(crate) fn derived_data_path(process: &Process) -> PathBuf {
    derived_data_layout(process).path
}

fn inspect_if_present(path: &FsPath, label: &str) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect {label} at {}", path.display())),
    }
}

fn remove_entry(path: &FsPath, metadata: &fs::Metadata, label: &str) -> Result<()> {
    if metadata.file_type().is_dir() {
        fs::remove_dir_all(path).with_context(|| format!("remove {label} at {}", path.display()))
    } else {
        fs::remove_file(path).with_context(|| format!("remove {label} at {}", path.display()))
    }
}

fn clear_derived_data_contents(derived: &FsPath) -> Result<()> {
    let mut stale = Vec::new();
    for entry in fs::read_dir(derived)
        .with_context(|| format!("read DerivedData at {}", derived.display()))?
    {
        let entry =
            entry.with_context(|| format!("read DerivedData entry in {}", derived.display()))?;
        let name = entry.file_name();
        if name == OsStr::new(lease::FILE) || name == OsStr::new(lease::HEARTBEAT) {
            continue;
        }
        stale.push(entry.path());
    }
    if stale.is_empty() {
        return Ok(());
    }
    warn!(
        path = %derived.display(),
        "resetting Xcode DerivedData whose canonical root marker is missing or stale"
    );
    for path in stale {
        if let Some(metadata) = inspect_if_present(&path, "stale DerivedData entry")? {
            remove_entry(&path, &metadata, "stale DerivedData entry")?;
        }
    }
    Ok(())
}

/// Clears any unmarked or stale `DerivedData` root (for example one seeded before
/// canonicalizing `-derivedDataPath`) once, then records the canonical root.
pub(super) fn prepare_derived_data(process: &Process) -> Result<PreparedDerivedData> {
    let layout = derived_data_layout(process);
    if process.is_recording() {
        return Ok(PreparedDerivedData {
            path: layout.path,
            _lease: None,
        });
    }
    if let Some(legacy) = &layout.legacy_nested
        && let Some(metadata) = inspect_if_present(legacy, "legacy nested DerivedData")?
    {
        warn!(
            path = %legacy.display(),
            "removing legacy nested DerivedData inside target slot"
        );
        remove_entry(legacy, &metadata, "legacy nested DerivedData")?;
    }
    if let Some(metadata) = inspect_if_present(&layout.path, "DerivedData root")?
        && !metadata.file_type().is_dir()
    {
        warn!(
            path = %layout.path.display(),
            "removing non-directory DerivedData root"
        );
        remove_entry(&layout.path, &metadata, "non-directory DerivedData")?;
    }
    let lease = if layout.lease_sibling {
        Some(
            lease::hold(&layout.path)
                .with_context(|| format!("lease DerivedData at {}", layout.path.display()))?,
        )
    } else {
        fs::create_dir_all(&layout.path)
            .with_context(|| format!("create DerivedData at {}", layout.path.display()))?;
        None
    };
    let marker = layout.path.join(consts::APPLE_DERIVED_DATA_ROOT_MARKER);
    let expected = format!("{}\n", layout.path.display());
    if fs::read_to_string(&marker).ok().as_deref() != Some(expected.as_str()) {
        clear_derived_data_contents(&layout.path)?;
        write_marker_atomically(&layout.path, &marker, &expected)?;
    }
    Ok(PreparedDerivedData {
        path: layout.path,
        _lease: lease,
    })
}

fn write_marker_atomically(derived: &FsPath, marker: &FsPath, expected: &str) -> Result<()> {
    let mut staged = tempfile::Builder::new()
        .prefix(&format!("{}.", consts::APPLE_DERIVED_DATA_ROOT_MARKER))
        .tempfile_in(derived)
        .with_context(|| format!("stage DerivedData marker in {}", derived.display()))?;
    staged
        .write_all(expected.as_bytes())
        .with_context(|| format!("write staged DerivedData marker in {}", derived.display()))?;
    staged
        .as_file()
        .sync_all()
        .with_context(|| format!("sync staged DerivedData marker in {}", derived.display()))?;
    let staged_path = staged.into_temp_path();
    fs::rename(&staged_path, marker).with_context(|| {
        format!(
            "publish DerivedData marker {} as {}",
            staged_path.display(),
            marker.display()
        )
    })?;
    Ok(())
}

fn xcode_action(process: &Process) -> Result<&'static str> {
    match process
        .environment_var("KITHARA_IOS_XCODE_ACTION")
        .and_then(|value| value.into_string().ok())
        .as_deref()
    {
        None | Some("") | Some("test") => Ok("test"),
        Some("build-for-testing") => Ok("build-for-testing"),
        Some("test-without-building") => Ok("test-without-building"),
        Some(other) => {
            bail!("KITHARA_IOS_XCODE_ACTION `{other}` is not a build or test action")
        }
    }
}

pub(crate) fn xctestrun_present(root: &FsPath) -> Result<bool> {
    fn walk(dir: &FsPath, depth: usize) -> Result<bool> {
        if depth > 8 || !dir.is_dir() {
            return Ok(false);
        }
        for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("xctestrun") {
                return Ok(true);
            }
            if entry.file_type()?.is_dir() && walk(&path, depth + 1)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    walk(root, 0)
}

fn apply_xcodebuild_args(
    command: &mut Command,
    project: &FsPath,
    scheme: &str,
    destination: &str,
    derived_data: &FsPath,
) {
    command
        .arg("-project")
        .arg(project)
        .args([
            "-scheme",
            scheme,
            "-destination",
            destination,
            "-derivedDataPath",
        ])
        .arg(derived_data);
}

fn xcodebuild(
    process: &Process,
    tools: &ToolsConfig,
    scheme: &str,
    destination: &str,
    derived_data: &FsPath,
) -> Command {
    let mut command = process.command(tools.program("xcodebuild"));
    apply_xcodebuild_args(
        &mut command,
        FsPath::new("apple/Examples/KitharaDemo/KitharaDemo.xcodeproj"),
        scheme,
        destination,
        derived_data,
    );
    command.env("KITHARA_LOCAL_DEV", "1");
    command
}

fn test_server(process: &Process) -> Result<std::ffi::OsString> {
    process
        .environment_var("KITHARA_TEST_SERVER_URL")
        .filter(|url| !url.is_empty())
        .context("KITHARA_TEST_SERVER_URL must name the running hermetic test server")
}

fn integration_regressions(
    name: Option<&str>,
    skip_framework: bool,
    process: &Process,
    tools: &ToolsConfig,
) -> Result<()> {
    let destination = ios_destination(process, tools)?;
    let server = test_server(process)?;
    let mut selection =
        "-only-testing:KitharaDemoUnitTests_iOS/IntegrationRegressionsIOS".to_owned();
    let mut filename = "kithara-integration-regressions.log".to_owned();
    if let Some(name) = name {
        let known = regression_names(process)?;
        if !known.iter().any(|test| test == name) {
            bail!(
                "unknown integration regression test: {name}\nknown tests:\n{}",
                known.join("\n")
            );
        }
        selection.push_str(&format!("/{name}"));
        filename = format!("kithara-integration-regressions-{name}.log");
    }
    prepare(skip_framework, process, tools)?;
    let derived = prepare_derived_data(process)?;
    process.run_command(
        derived
            .xcodebuild(process, tools, "KitharaDemoUnitTests_iOS", &destination)
            .args([
                "build-for-testing",
                "ARCHS=arm64",
                "SWIFT_ENABLE_EXPLICIT_MODULES=NO",
            ]),
        "build iOS integration regressions",
    )?;
    let log = process
        .environment_path("TMPDIR")
        .unwrap_or_else(env::temp_dir)
        .join(filename);
    let file = fs::File::create(&log).context("create integration regression log")?;
    let result = process.run_command(
        derived
            .xcodebuild(process, tools, "KitharaDemoUnitTests_iOS", &destination)
            .args(["test-without-building", &selection])
            .env("TEST_RUNNER_KITHARA_TEST_SERVER_URL", server)
            .stdout(file.try_clone()?)
            .stderr(file),
        "test iOS integration regressions",
    );
    let output = fs::read_to_string(&log).context("read integration regression log")?;
    for line in output.lines().filter(|line| {
        line.contains('\u{2714}') || line.contains('\u{2718}') || line.contains('\u{21b3}')
    }) {
        println!("{line}");
    }
    println!("log: {}", log.display());
    result
}

fn regression_names(process: &Process) -> Result<Vec<String>> {
    let pattern = Regex::new(r"@Test\([^\n]*\n[^\n]*func ([A-Za-z0-9_]+)\(")?;
    let mut names = Vec::new();
    for path in
        super::command::swift_files(&process.root().join("apple/Examples/KitharaDemo/UnitTests"))?
    {
        let source = fs::read_to_string(path)?;
        if source.contains("IntegrationRegressionsIOS") {
            for capture in pattern.captures_iter(&source) {
                let parameters = &source[capture.get(0).context("test declaration")?.end()..];
                names.push(regression_identifier(&capture[1], parameters)?);
            }
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

fn regression_identifier(name: &str, parameters: &str) -> Result<String> {
    let label = Regex::new(r"^\s*([A-Za-z_][A-Za-z0-9_]*)(?:\s+[A-Za-z_][A-Za-z0-9_]*)?\s*:")?;
    let mut groups = Vec::new();
    let mut start = 0;
    let mut labels = String::new();
    for (index, token) in parameters.char_indices() {
        if groups.is_empty() && matches!(token, ',' | ')') {
            let parameter = parameters[start..index].trim();
            if !parameter.is_empty() {
                let capture = label.captures(parameter).with_context(|| {
                    format!("unsupported test parameter in {name}: {parameter}")
                })?;
                labels.push_str(&capture[1]);
                labels.push(':');
            }
            if token == ')' {
                return Ok(format!("{name}({labels})"));
            }
            start = index + 1;
        } else {
            match token {
                '(' => groups.push(')'),
                '[' => groups.push(']'),
                '<' => groups.push('>'),
                ')' | ']' | '>' if groups.last() == Some(&token) => {
                    groups.pop();
                }
                _ => {}
            }
        }
    }
    bail!("test declaration {name} has no closing parenthesis")
}

#[derive(Deserialize)]
struct Simulators {
    devices: BTreeMap<String, Vec<Device>>,
    runtimes: Vec<Runtime>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Runtime {
    identifier: String,
    version: String,
    #[serde(default)]
    is_available: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    device_type_identifier: String,
    name: String,
    state: String,
    #[serde(default)]
    is_available: bool,
}

fn ios_destination(process: &Process, tools: &ToolsConfig) -> Result<String> {
    if let Some(destination) = process
        .environment_var("KITHARA_IOS_DESTINATION")
        .filter(|value| !value.is_empty())
    {
        return destination
            .into_string()
            .map_err(|_| anyhow::anyhow!("KITHARA_IOS_DESTINATION is not UTF-8"));
    }
    let json = process.capture(
        tools.program("xcrun"),
        &["simctl", "list", "--json"],
        "list iOS simulators",
    )?;
    select_destination(&json)
}

fn select_destination(json: &str) -> Result<String> {
    let inventory: Simulators = serde_json::from_str(json).context("parse simctl inventory")?;
    let mut candidates = Vec::new();
    for runtime in inventory
        .runtimes
        .iter()
        .filter(|runtime| runtime.is_available && runtime.identifier.contains(".SimRuntime.iOS-"))
    {
        if let Some(devices) = inventory.devices.get(&runtime.identifier) {
            for device in devices.iter().filter(|device| device.is_available) {
                candidates.push((
                    device.state != "Booted",
                    !device.device_type_identifier.contains("iPhone"),
                    &device.name,
                    &runtime.version,
                ));
            }
        }
    }
    let (_, _, name, version) = candidates.into_iter().min().context(
        "no usable iOS simulator; create an available device on an available iOS runtime in Xcode, or set KITHARA_IOS_DESTINATION",
    )?;
    Ok(format!("platform=iOS Simulator,name={name},OS={version}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::process::Recording;

    #[test]
    fn xctestrun_present_respects_depth_limit() {
        let root = tempfile::tempdir().unwrap();
        assert!(!xctestrun_present(root.path()).unwrap());

        let mut at_limit = root.path().to_path_buf();
        for _ in 0..8 {
            at_limit = at_limit.join("d");
        }
        fs::create_dir_all(&at_limit).unwrap();
        fs::write(at_limit.join("suite.xctestrun"), "").unwrap();
        assert!(xctestrun_present(root.path()).unwrap());

        let deep = tempfile::tempdir().unwrap();
        let mut past_limit = deep.path().to_path_buf();
        for _ in 0..9 {
            past_limit = past_limit.join("d");
        }
        fs::create_dir_all(&past_limit).unwrap();
        fs::write(past_limit.join("suite.xctestrun"), "").unwrap();
        assert!(!xctestrun_present(deep.path()).unwrap());
    }

    #[test]
    fn full_regression_identifiers_preserve_external_parameter_labels() {
        for (parameters, expected) in [
            (") async throws {", "case()"),
            ("backend: DemoBackend) async throws {", "case(backend:)"),
            ("_ backend: DemoBackend) async {", "case(_:)"),
            (
                "source value: [String: (Int, Double)], callback: (Int, Int) -> Void) {",
                "case(source:callback:)",
            ),
        ] {
            assert_eq!(regression_identifier("case", parameters).unwrap(), expected);
        }
        assert!(regression_identifier("case", "backend: DemoBackend").is_err());
    }

    #[test]
    fn regression_discovery_keeps_parameterized_identifiers() {
        let root = tempfile::tempdir().unwrap();
        project(root.path());
        fs::write(
            root.path().join("apple/Examples/KitharaDemo/UnitTests/Parameterized.swift"),
            "extension IntegrationRegressionsIOS {\n@Test(\"queue\", arguments: backends)\nfunc audioPlayerQueueContract(backend: DemoBackend) async {}\n}\n",
        ).unwrap();
        let process = Process::recording(root.path(), Recording::default());
        assert_eq!(
            regression_names(&process).unwrap(),
            ["audioPlayerQueueContract(backend:)", "regression()"]
        );
    }

    #[test]
    fn simulator_selection_keeps_booted_then_phone_then_name_priority() {
        let inventory = serde_json::json!({
            "runtimes": [
                {"identifier": "com.apple.CoreSimulator.SimRuntime.iOS-26-1", "version": "26.1", "isAvailable": true},
                {"identifier": "com.apple.CoreSimulator.SimRuntime.iOS-26-2", "version": "26.2", "isAvailable": false},
                {"identifier": "com.apple.CoreSimulator.SimRuntime.tvOS-26-1", "version": "26.1", "isAvailable": true}
            ],
            "devices": {
                "com.apple.CoreSimulator.SimRuntime.iOS-26-1": [
                    {"name": "A tablet", "state": "Booted", "deviceTypeIdentifier": "iPad", "isAvailable": true},
                    {"name": "Z phone", "state": "Booted", "deviceTypeIdentifier": "iPhone", "isAvailable": true},
                    {"name": "A phone", "state": "Shutdown", "deviceTypeIdentifier": "iPhone", "isAvailable": true},
                    {"name": "Unavailable", "state": "Booted", "deviceTypeIdentifier": "iPhone", "isAvailable": false}
                ],
                "com.apple.CoreSimulator.SimRuntime.iOS-26-2": [
                    {"name": "A newer phone", "state": "Booted", "deviceTypeIdentifier": "iPhone", "isAvailable": true}
                ],
                "com.apple.CoreSimulator.SimRuntime.tvOS-26-1": [
                    {"name": "A TV", "state": "Booted", "deviceTypeIdentifier": "iPhone", "isAvailable": true}
                ]
            }
        });
        assert_eq!(
            select_destination(&inventory.to_string()).unwrap(),
            "platform=iOS Simulator,name=Z phone,OS=26.1"
        );
        let mut inventory = inventory;
        inventory["devices"]["com.apple.CoreSimulator.SimRuntime.iOS-26-1"][2]["state"] =
            "Booted".into();
        assert_eq!(
            select_destination(&inventory.to_string()).unwrap(),
            "platform=iOS Simulator,name=A phone,OS=26.1"
        );
        assert!(
            select_destination("{\"runtimes\":[],\"devices\":{}}")
                .unwrap_err()
                .to_string()
                .contains("no usable iOS simulator")
        );
        assert!(select_destination("{}").is_err());
        assert!(select_destination("not json").is_err());
    }

    #[test]
    fn simulator_override_bypasses_inventory_and_preserves_destination() {
        let process = Process::new(
            FsPath::new("."),
            BTreeMap::from([(
                "KITHARA_IOS_DESTINATION".into(),
                "platform=iOS Simulator,id=owned".into(),
            )]),
        );
        let tools: ToolsConfig = serde_json::from_value(
            serde_json::json!({"xcrun": {"program": "/nonexistent/simctl"}}),
        )
        .unwrap();
        assert_eq!(
            ios_destination(&process, &tools).unwrap(),
            "platform=iOS Simulator,id=owned"
        );
    }

    #[test]
    fn apple_cli_keeps_just_modes_and_argument_validation() {
        use clap::Parser;

        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            command: AppleCommand,
        }

        assert!(matches!(
            Cli::try_parse_from(["apple", "xcframework"])
                .unwrap()
                .command,
            AppleCommand::Build { .. }
        ));
        assert!(matches!(
            Cli::try_parse_from(["apple", "demo"]).unwrap().command,
            AppleCommand::Run { .. }
        ));
        assert!(matches!(
            Cli::try_parse_from(["apple", "test", "--skip-build"])
                .unwrap()
                .command,
            AppleCommand::Test { skip_build: true }
        ));
        assert!(matches!(
            Cli::try_parse_from(["apple", "ios", "--skip-build"])
                .unwrap()
                .command,
            AppleCommand::Ios {
                skip_build: true,
                ..
            }
        ));
        assert!(Cli::try_parse_from(["apple", "test", "--typo"]).is_err());
        assert!(Cli::try_parse_from(["apple", "unknown"]).is_err());
    }

    fn project(root: &FsPath) {
        let demo = root.join("apple/Examples/KitharaDemo");
        fs::create_dir_all(demo.join("UnitTests")).unwrap();
        fs::write(
            demo.join("project.yml"),
            "packages:\n  Kithara:\n    url: https://github.com/zvuk/kithara\n    from: 1.0.0\n",
        )
        .unwrap();
        fs::write(
            demo.join("UnitTests/Regression.swift"),
            "struct IntegrationRegressionsIOS {}\n@Test(\"regression\")\nfunc regression() {}\n",
        )
        .unwrap();
    }

    #[test]
    fn missing_framework_and_unknown_test_fail_before_any_build() {
        let root = tempfile::tempdir().unwrap();
        project(root.path());
        let process = Process::recording(root.path(), Recording::default());
        let tools = ToolsConfig::default();
        assert!(
            prepare(true, &process, &tools)
                .unwrap_err()
                .to_string()
                .contains("is missing")
        );
        assert!(process.recorded().unwrap().steps().is_empty());

        let process = Process::new(
            root.path(),
            BTreeMap::from([
                (
                    "KITHARA_IOS_DESTINATION".into(),
                    "platform=iOS Simulator,id=owned".into(),
                ),
                (
                    "KITHARA_TEST_SERVER_URL".into(),
                    "http://127.0.0.1:1".into(),
                ),
            ]),
        );
        assert!(
            integration_regressions(Some("../../invalid"), false, &process, &tools)
                .unwrap_err()
                .to_string()
                .contains("unknown integration regression test")
        );
    }

    #[test]
    fn documentation_keeps_both_targets_and_optional_static_hosting() {
        let root = tempfile::tempdir().unwrap();
        for hosting_base in [None, Some("kithara/apple".to_owned())] {
            let process = Process::recording(root.path(), Recording::default());
            execute(
                AppleCommand::Doc {
                    hosting_base: hosting_base.clone(),
                },
                &process,
                &ToolsConfig::default(),
            )
            .unwrap();
            let recording = process.recorded().unwrap();
            assert_eq!(recording.steps().len(), 2);
            assert_eq!(recording.steps()[0].args, ["_xtask", "apple", "docgen"]);
            let step = &recording.steps()[1];
            assert_eq!(step.program, "swift");
            assert_eq!(step.env["KITHARA_LOCAL_DEV"], "1");
            assert!(
                step.args
                    .windows(4)
                    .any(|args| args == ["--target", "Kithara", "--target", "KitharaRx"])
            );
            assert_eq!(
                step.args
                    .iter()
                    .any(|arg| arg == "--transform-for-static-hosting"),
                hosting_base.is_some()
            );
            if let Some(base) = hosting_base {
                assert!(
                    step.args
                        .ends_with(&["--hosting-base-path".to_owned(), base])
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn build_for_testing_keeps_a_failed_status_without_an_xctestrun() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let (process, tools) = build_only_fixture(root, false);
        let error = execute(AppleCommand::Test { skip_build: true }, &process, &tools)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("build iOS unit suite failed (exit code 1)"),
            "{error}"
        );
        assert!(!root.join("runtime-junit.xml").exists());
    }

    #[cfg(unix)]
    #[test]
    fn build_for_testing_keeps_a_failed_status_when_an_xctestrun_exists() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let (process, tools) = build_only_fixture(root, true);
        let error = execute(AppleCommand::Test { skip_build: true }, &process, &tools)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("build iOS unit suite failed (exit code 1)"),
            "{error}"
        );
        assert!(
            root.join("apple/Examples/KitharaDemo/build/DerivedData/suite.xctestrun")
                .is_file()
        );
        assert!(!root.join("runtime-junit.xml").exists());
    }

    #[cfg(unix)]
    #[test]
    fn build_for_testing_succeeds_when_the_log_directory_is_absent() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root);
        fs::create_dir_all(root.join("apple/KitharaFFIInternal.xcframework")).unwrap();
        let formatter = root.join("formatter");
        crate::testing::install_script(&formatter, "#!/bin/sh\ncat >/dev/null\nexit 0\n");
        let mut vars = build_only_vars();
        vars.insert("PROBE_XCODE_STATUS".into(), "0".into());
        vars.insert(
            "KITHARA_IOS_XCBEAUTIFY".into(),
            formatter.as_os_str().to_os_string(),
        );
        assert!(!root.join("target/xcresult").exists());
        let process = Process::new(root, vars);
        let tools = build_only_tools(root);
        execute(AppleCommand::Test { skip_build: true }, &process, &tools).unwrap();
        assert!(root.join("target/xcresult/ios-test.log").is_file());
        assert!(!root.join("runtime-junit.xml").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_formatter_failure_stays_a_failure_when_an_xctestrun_exists() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root);
        fs::create_dir_all(root.join("apple/KitharaFFIInternal.xcframework")).unwrap();
        let formatter = root.join("formatter");
        crate::testing::install_script(&formatter, "#!/bin/sh\ncat >/dev/null\nexit 3\n");
        let mut vars = build_only_vars();
        vars.insert("PROBE_XCODE_STATUS".into(), "0".into());
        vars.insert("PROBE_WRITE_XCTESTRUN".into(), "1".into());
        vars.insert(
            "KITHARA_IOS_XCBEAUTIFY".into(),
            formatter.as_os_str().to_os_string(),
        );
        let process = Process::new(root, vars);
        let tools = build_only_tools(root);
        let error = execute(AppleCommand::Test { skip_build: true }, &process, &tools)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("build iOS unit suite failed (exit code 3)"),
            "{error}"
        );
        assert!(
            root.join("apple/Examples/KitharaDemo/build/DerivedData/suite.xctestrun")
                .is_file()
        );
        assert!(!root.join("runtime-junit.xml").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_test_run_still_fails_when_its_process_fails_with_an_xctestrun_present() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root);
        fs::create_dir_all(root.join("apple/KitharaFFIInternal.xcframework")).unwrap();
        let mut vars = build_only_vars();
        vars.insert(
            "KITHARA_IOS_DESTINATION".into(),
            "platform=iOS Simulator,id=owned".into(),
        );
        vars.insert(
            "KITHARA_TEST_SERVER_URL".into(),
            "http://127.0.0.1:1".into(),
        );
        vars.remove(OsStr::new("KITHARA_IOS_XCODE_ACTION"));
        vars.insert("PROBE_WRITE_XCTESTRUN".into(), "1".into());
        let process = Process::new(root, vars);
        let tools = build_only_tools(root);
        let error = execute(AppleCommand::Test { skip_build: true }, &process, &tools)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("test iOS unit suite failed (exit code 1)"),
            "{error}"
        );
    }

    #[cfg(unix)]
    fn build_only_vars() -> BTreeMap<std::ffi::OsString, std::ffi::OsString> {
        BTreeMap::from([
            (
                "KITHARA_IOS_XCODE_ACTION".into(),
                "build-for-testing".into(),
            ),
            ("PROBE_XCODE_STATUS".into(), "1".into()),
            ("CARGO_TARGET_DIR".into(), "".into()),
            ("SDKROOT".into(), "".into()),
        ])
    }

    #[cfg(unix)]
    fn build_only_tools(root: &FsPath) -> ToolsConfig {
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for tool in ["just", "xcrun"] {
            crate::testing::install_script(&bin.join(tool), "#!/bin/sh\nexit 0\n");
        }
        crate::testing::install_script(
            &bin.join("xcodegen"),
            "#!/bin/sh\nset -eu\ngrep -q 'path: ../../..' project.yml\nexit 0\n",
        );
        crate::testing::install_script(
            &bin.join("xcodebuild"),
            r#"#!/bin/sh
set -eu
derived=
while [ "$#" -gt 0 ]; do
    if [ "$1" = -derivedDataPath ]; then
        derived=$2
        shift
    fi
    shift
done
mkdir -p "$derived"
if [ "${PROBE_WRITE_XCTESTRUN:-}" = 1 ]; then
    printf 'build\n' > "$derived/suite.xctestrun"
fi
exit "${PROBE_XCODE_STATUS:-0}"
"#,
        );
        serde_json::from_value(serde_json::json!({
            "just": {"program": bin.join("just")},
            "xcrun": {"program": bin.join("xcrun")},
            "xcodegen": {"program": bin.join("xcodegen")},
            "xcodebuild": {"program": bin.join("xcodebuild")}
        }))
        .unwrap()
    }

    #[cfg(unix)]
    fn build_only_fixture(root: &FsPath, xctestrun: bool) -> (Process, ToolsConfig) {
        project(root);
        fs::create_dir_all(root.join("apple/KitharaFFIInternal.xcframework")).unwrap();
        let mut vars = build_only_vars();
        if xctestrun {
            vars.insert("PROBE_WRITE_XCTESTRUN".into(), "1".into());
        }
        (Process::new(root, vars), build_only_tools(root))
    }

    #[cfg(unix)]
    #[test]
    fn the_swift_log_pipeline_keeps_raw_diagnostics_and_the_xcode_status() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let process = Process::new(root, BTreeMap::new());
        let formatter = root.join("formatter");
        crate::testing::install_script(&formatter, "#!/bin/sh\nexit 3\n");
        let raw = root.join("raw.log");

        let mut xcodebuild = process.command("/bin/sh");
        xcodebuild.args(["-c", "echo stdout; echo stderr >&2; exit 65"]);
        let outcome = formatted_xcodebuild(&process, &xcodebuild, &formatter, &raw)
            .status()
            .unwrap();

        assert_eq!(outcome.code(), Some(65));
        assert_eq!(fs::read_to_string(raw).unwrap(), "stdout\nstderr\n");
    }

    #[cfg(unix)]
    #[test]
    fn the_swift_log_pipeline_rejects_a_tee_write_failure_after_a_successful_build() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let process = Process::new(root, BTreeMap::new());
        let formatter = root.join("formatter");
        crate::testing::install_script(&formatter, "#!/bin/sh\ncat >/dev/null\n");
        let mut xcodebuild = process.command("/bin/sh");
        xcodebuild.args(["-c", "echo build-succeeded; exit 0"]);
        let outcome = formatted_xcodebuild(&process, &xcodebuild, &formatter, root)
            .status()
            .unwrap();
        assert_eq!(outcome.code(), Some(1));
    }

    #[cfg(unix)]
    #[test]
    fn xcode_recipes_keep_derived_data_in_each_job_checkout() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let bin = base.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for tool in ["just", "xcrun"] {
            crate::testing::install_script(&bin.join(tool), "#!/bin/sh\nexit 0\n");
        }
        crate::testing::install_script(
            &bin.join("xcodegen"),
            "#!/bin/sh\nset -eu\ntest -z \"${SDKROOT:-}\"\ngrep -q 'path: ../../..' project.yml\n! grep -q 'from:' project.yml\nexit \"${PROBE_XCODEGEN_STATUS:-0}\"\n",
        );
        crate::testing::install_script(
            &bin.join("xcodebuild"),
            r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> xcode-commands
for arg in "$@"; do
    if [ "$arg" = test ] || [ "$arg" = test-without-building ]; then
        test "$TEST_RUNNER_KITHARA_TEST_SERVER_URL" = http://127.0.0.1:1
    fi
done
while [ "$#" -gt 0 ]; do
    if [ "$1" = -derivedDataPath ]; then
        derived=$2
        shift
    fi
    shift
done
test "$derived" = "$PWD/apple/Examples/KitharaDemo/build/DerivedData"
mkdir -p "$derived"
cp revision "$derived/producer"
printf '%s\n' "$derived" >> xcode-paths
exit "${PROBE_XCODE_STATUS:-0}"
"#,
        );
        let tools: ToolsConfig = serde_json::from_value(serde_json::json!({
            "just": {"program": bin.join("just")},
            "xcrun": {"program": bin.join("xcrun")},
            "xcodegen": {"program": bin.join("xcodegen")},
            "xcodebuild": {"program": bin.join("xcodebuild")}
        }))
        .unwrap();
        for (job, revision) in [("job a", "branch-a"), ("job b", "branch-b")] {
            let root = base.join(job);
            project(&root);
            fs::create_dir_all(root.join("apple/KitharaFFIInternal.xcframework")).unwrap();
            fs::write(root.join("revision"), revision).unwrap();
            let mut vars = BTreeMap::from([
                ("TMPDIR".into(), root.clone().into_os_string()),
                ("SDKROOT".into(), "inherited-ios-sdk".into()),
                (
                    "KITHARA_IOS_DESTINATION".into(),
                    "platform=iOS Simulator,id=owned".into(),
                ),
                (
                    "KITHARA_TEST_SERVER_URL".into(),
                    "http://127.0.0.1:1".into(),
                ),
                ("KITHARA_IOS_XCBEAUTIFY".into(), "".into()),
                ("CARGO_TARGET_DIR".into(), "".into()),
            ]);
            let result_dir = if revision == "branch-b" {
                vars.insert("KITHARA_IOS_RESULT_DIR".into(), "fixture-results".into());
                "fixture-results"
            } else {
                "target/xcresult"
            };
            let process = Process::new(&root, vars.clone());
            let spec = root.join("apple/Examples/KitharaDemo/project.yml");
            let original = fs::read(&spec).unwrap();
            for command in [
                AppleCommand::Ios {
                    scheme: "KitharaDemo_iOS".into(),
                    destination: "generic/platform=iOS Simulator".into(),
                    skip_build: true,
                },
                AppleCommand::Test { skip_build: true },
                AppleCommand::IntegrationRegressions {
                    name: None,
                    skip_framework: false,
                },
                AppleCommand::IntegrationRegressions {
                    name: Some("regression()".into()),
                    skip_framework: false,
                },
            ] {
                execute(command, &process, &tools).unwrap();
                assert_eq!(fs::read(&spec).unwrap(), original);
            }
            let derived = root.join("apple/Examples/KitharaDemo/build/DerivedData");
            assert_eq!(
                fs::read_to_string(derived.join("producer")).unwrap(),
                revision
            );
            assert_eq!(
                fs::read_to_string(root.join("xcode-paths")).unwrap(),
                format!("{}\n", derived.display()).repeat(6)
            );
            let commands = fs::read_to_string(root.join("xcode-commands")).unwrap();
            assert!(commands.contains(&format!(
                "-resultBundlePath {result_dir}/ios-test.xcresult ARCHS=arm64 SWIFT_ENABLE_EXPLICIT_MODULES=NO"
            )));
            assert_eq!(
                commands.contains("-parallel-testing-enabled NO"),
                revision == "branch-b"
            );
            assert!(commands.contains(
                "-only-testing:KitharaDemoUnitTests_iOS/IntegrationRegressionsIOS/regression()"
            ));

            let mut failed = vars.clone();
            failed.insert("PROBE_XCODE_STATUS".into(), "7".into());
            assert!(
                execute(
                    AppleCommand::Test { skip_build: true },
                    &Process::new(&root, failed),
                    &tools
                )
                .is_err()
            );
            let mut failed = vars;
            failed.insert("PROBE_XCODEGEN_STATUS".into(), "9".into());
            assert!(generate_project(&Process::new(&root, failed), &tools).is_err());
            assert_eq!(fs::read(spec).unwrap(), original);
        }
    }

    fn derived_data_arg(process: &Process) -> String {
        let tools = ToolsConfig::default();
        let derived = derived_data_path(process);
        xcodebuild(
            process,
            &tools,
            "KitharaDemoUnitTests_iOS",
            "dest",
            &derived,
        )
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .windows(2)
        .find_map(|pair| (pair[0] == "-derivedDataPath").then(|| pair[1].clone()))
        .expect("xcodebuild command includes -derivedDataPath")
    }

    #[test]
    fn xcodebuild_uses_lane_target_derived_data_when_cargo_target_dir_is_set() {
        let root = FsPath::new("/workspace/repo");

        let absolute = Process::new(
            root,
            BTreeMap::from([(
                "CARGO_TARGET_DIR".into(),
                "/cache/review/apple-ios-test-0".into(),
            )]),
        );
        assert_eq!(
            derived_data_arg(&absolute),
            "/cache/review/apple-ios-test-0.apple-derived-data"
        );

        let relative = Process::new(
            root,
            BTreeMap::from([("CARGO_TARGET_DIR".into(), "target/lane-slot".into())]),
        );
        assert_eq!(
            derived_data_path(&relative),
            root.join("target/lane-slot/apple-derived-data")
        );
    }

    #[test]
    fn xcodebuild_uses_demo_derived_data_without_cargo_target_dir() {
        let root = FsPath::new("/workspace/repo");
        let process = Process::new(
            root,
            BTreeMap::from([("CARGO_TARGET_DIR".into(), "".into())]),
        );
        assert_eq!(
            derived_data_path(&process),
            root.join("apple/Examples/KitharaDemo/build/DerivedData")
        );
    }

    #[cfg(unix)]
    #[test]
    fn xcodebuild_resolves_symlinked_cargo_target_dir_for_derived_data() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let checkout = base.join("checkout");
        let target_root = base.join(".kithara.target");
        let slot = target_root.join("apple-ios-test-0");
        let alias = target_root.join("build");
        fs::create_dir_all(&checkout).unwrap();
        fs::create_dir_all(&slot).unwrap();
        std::os::unix::fs::symlink(&slot, &alias).unwrap();
        std::os::unix::fs::symlink(&slot, checkout.join("target")).unwrap();

        let process = Process::new(
            &checkout,
            BTreeMap::from([("CARGO_TARGET_DIR".into(), alias.clone().into_os_string())]),
        );
        let expected = target_root.join("apple-ios-test-0.apple-derived-data");
        assert_eq!(derived_data_path(&process), expected);
        assert_eq!(
            derived_data_arg(&process),
            expected.to_string_lossy().into_owned()
        );
        assert!(!expected.starts_with(&slot));
        assert!(!expected.starts_with(&checkout));

        fs::create_dir_all(&expected).unwrap();
        assert_eq!(derived_data_path(&process), expected);
        assert_eq!(
            derived_data_arg(&process),
            expected.to_string_lossy().into_owned()
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepare_derived_data_resets_unmarked_or_mismatched_cache_and_reuses_valid_cache() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let checkout = base.join("checkout");
        let target_root = base.join(".kithara.target");
        let slot = target_root.join("apple-ios-test-0");
        let alias = target_root.join("build");
        fs::create_dir_all(&checkout).unwrap();
        fs::create_dir_all(&slot).unwrap();
        std::os::unix::fs::symlink(&slot, &alias).unwrap();

        let process = Process::new(
            &checkout,
            BTreeMap::from([("CARGO_TARGET_DIR".into(), alias.into_os_string())]),
        );
        let derived = target_root.join("apple-ios-test-0.apple-derived-data");
        let module_cache = derived.join("ModuleCache.noindex");
        let stale_pcm = module_cache.join("stale.pcm");
        fs::create_dir_all(&module_cache).unwrap();
        fs::write(&stale_pcm, "poisoned").unwrap();
        let parent_lease = lease::hold(&derived).unwrap();

        let prepared = prepare_derived_data(&process).unwrap();
        let marker = derived.join(consts::APPLE_DERIVED_DATA_ROOT_MARKER);
        let expected_marker = format!("{}\n", derived.display());
        assert!(!stale_pcm.exists());
        assert_eq!(fs::read_to_string(&marker).unwrap(), expected_marker);
        assert!(lease::evict(&derived).unwrap().is_none());
        drop(prepared);

        let fresh_pcm = module_cache.join("fresh.pcm");
        fs::create_dir_all(&module_cache).unwrap();
        fs::write(&fresh_pcm, "warm").unwrap();
        let prepared = prepare_derived_data(&process).unwrap();
        assert!(fresh_pcm.exists());
        drop(prepared);

        fs::write(&marker, "/other/slot/apple-derived-data\n").unwrap();
        let prepared = prepare_derived_data(&process).unwrap();
        assert!(!fresh_pcm.exists());
        assert_eq!(fs::read_to_string(&marker).unwrap(), expected_marker);
        assert!(lease::evict(&derived).unwrap().is_none());
        drop((prepared, parent_lease));
        assert!(lease::evict(&derived).unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn prepare_derived_data_unlinks_symlink_leaf_without_touching_target() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let target_root = base.join(".kithara.target");
        let slot = target_root.join("apple-ios-test-0");
        let sibling = target_root.join("apple-test-0");
        let alias = target_root.join("build");
        fs::create_dir_all(&slot).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        std::os::unix::fs::symlink(&slot, &alias).unwrap();
        let sibling_keep = sibling.join("keep.txt");
        fs::write(&sibling_keep, "preserve").unwrap();
        let sibling_leaf = target_root.join("apple-ios-test-0.apple-derived-data");
        std::os::unix::fs::symlink("apple-test-0", &sibling_leaf).unwrap();

        let checkout = base.join("checkout");
        let fallback_parent = checkout.join("apple/Examples/KitharaDemo/build");
        let external = base.join("external-derived-data");
        fs::create_dir_all(&fallback_parent).unwrap();
        fs::create_dir_all(&external).unwrap();
        let external_keep = external.join("keep.txt");
        fs::write(&external_keep, "preserve").unwrap();
        let fallback_leaf = fallback_parent.join("DerivedData");
        std::os::unix::fs::symlink(&external, &fallback_leaf).unwrap();

        let alias_process = Process::new(
            &checkout,
            BTreeMap::from([("CARGO_TARGET_DIR".into(), alias.into_os_string())]),
        );
        let fallback_process = Process::new(
            &checkout,
            BTreeMap::from([("CARGO_TARGET_DIR".into(), "".into())]),
        );

        for (process, expected_derived, keep, leased) in [
            (&alias_process, &sibling_leaf, &sibling_keep, true),
            (&fallback_process, &fallback_leaf, &external_keep, false),
        ] {
            assert_eq!(derived_data_path(process), *expected_derived);
            let prepared = prepare_derived_data(process).unwrap();
            let prepared_path = prepared.path().to_path_buf();
            assert_eq!(prepared_path, *expected_derived);
            assert_eq!(fs::read_to_string(keep).unwrap(), "preserve");

            let metadata = fs::symlink_metadata(&prepared_path).unwrap();
            assert!(metadata.file_type().is_dir());
            assert!(!metadata.file_type().is_symlink());
            drop(prepared);

            let mut entries: Vec<_> = fs::read_dir(&prepared_path)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            entries.sort();
            let expected_entries: &[&str] = if leased {
                &[consts::APPLE_DERIVED_DATA_ROOT_MARKER, lease::FILE]
            } else {
                &[consts::APPLE_DERIVED_DATA_ROOT_MARKER]
            };
            assert_eq!(entries, expected_entries);
            assert_eq!(
                fs::read_to_string(prepared_path.join(consts::APPLE_DERIVED_DATA_ROOT_MARKER))
                    .unwrap(),
                format!("{}\n", prepared_path.display())
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn prepare_derived_data_keeps_sibling_outside_symlinked_checkout_target_and_removes_legacy_nested_cache()
     {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let checkout = base.join("checkout");
        let target_root = base.join(".kithara.target");
        let slot = target_root.join("apple-ios-0");
        let alias = target_root.join("build");
        fs::create_dir_all(&checkout).unwrap();
        fs::create_dir_all(&slot).unwrap();
        std::os::unix::fs::symlink(&slot, &alias).unwrap();
        std::os::unix::fs::symlink(&slot, checkout.join("target")).unwrap();

        let legacy = slot.join(consts::APPLE_DERIVED_DATA_DIR);
        let legacy_rx = legacy.join("SourcePackages/checkouts/RxSwift");
        fs::create_dir_all(&legacy_rx).unwrap();
        fs::write(legacy_rx.join("Package.swift"), "// legacy checkout").unwrap();

        let process = Process::new(
            &checkout,
            BTreeMap::from([("CARGO_TARGET_DIR".into(), alias.into_os_string())]),
        );
        let prepared = prepare_derived_data(&process).unwrap();
        let expected = target_root.join("apple-ios-0.apple-derived-data");
        assert_eq!(prepared.path(), expected.as_path());
        assert!(!legacy.exists());
        assert!(
            !checkout
                .join("target")
                .join(consts::APPLE_DERIVED_DATA_DIR)
                .exists()
        );
        assert!(lease::evict(prepared.path()).unwrap().is_none());
        drop(prepared);
        assert!(lease::evict(&expected).unwrap().is_some());

        let external = base.join("external-rx");
        fs::create_dir_all(&external).unwrap();
        let external_keep = external.join("keep.txt");
        fs::write(&external_keep, "preserve").unwrap();
        std::os::unix::fs::symlink(&external, &legacy).unwrap();
        let prepared = prepare_derived_data(&process).unwrap();
        assert!(!legacy.exists());
        assert_eq!(fs::read_to_string(&external_keep).unwrap(), "preserve");
        drop(prepared);
    }
}
