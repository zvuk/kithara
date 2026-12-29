use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsStr,
    fs,
    io::BufReader,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use cargo_metadata::{Message, camino::Utf8PathBuf};
use kithara_devtools::{
    common::project::{ProjectConfig, TestRunner},
    lock::FileLock,
    test::{NextestAction, ResolvedLane},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{
    Prepared,
    exports::Binding,
    link, logged,
    prepare::Batch,
    runner::{Image, Session},
    selection, sha256,
};
use crate::{
    android::{android_sdk_root, device::Selected, ndk_prebuilt, ndk_root},
    child,
    config::KitharaExt,
    consts,
};

pub(super) fn prepare(
    root: &Path,
    config: &ProjectConfig,
    device: &Selected,
    evidence_dir: &Path,
    filter: Option<&str>,
    cancel: &child::Cancel,
) -> Result<Prepared> {
    let evidence = evidence_dir.join("native");
    fs::create_dir_all(&evidence)?;
    let abi = child::output(
        device
            .adb()
            .args(["shell", "getprop", "ro.product.cpu.abi"]),
        Some(cancel),
        Duration::from_secs(10),
    )?;
    if !abi.status.success() {
        bail!("reading device ABI failed");
    }
    let abi = String::from_utf8(abi.stdout)?.trim().to_owned();
    let target = match abi.as_str() {
        "arm64-v8a" => "aarch64-linux-android",
        "x86_64" => "x86_64-linux-android",
        _ => bail!("Android native test ABI {abi} is not supported"),
    };
    let android = KitharaExt::load(root)?.android;
    let product = super::android_product_features(root, target, &android.ffi_crate)?;
    let (selections, extra) = selection::resolve(root, config, target, &product, filter)?;
    fs::write(
        evidence.join("package-selection.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "scope": "android-declarations",
            "lane": android.test_lane,
            "arguments": extra,
            "selections": selections.iter().map(|lane| serde_json::json!({"cargo": lane.cargo, "features": lane.features, "runner": lane.runner})).collect::<Vec<_>>(),
        }))?,
    )?;
    let cargo_profile = selections
        .first()
        .context("Android selection is empty")?
        .cargo
        .profile
        .as_deref()
        .unwrap_or("test");
    let context_features = BTreeSet::new();
    let build = configure(
        root,
        &evidence,
        &abi,
        target,
        OsStr::new(cargo_profile),
        &context_features,
        cancel,
    )?;
    fs::create_dir_all(&build.libraries)?;
    let mut binaries = BTreeMap::new();
    let mut batches = Vec::new();
    for selection in selections {
        let batch = build.batch(selection, &extra, cancel)?;
        for (image, name) in batch.1 {
            if binaries.insert(image, name).is_some() {
                bail!("Android build batches repeat an image");
            }
        }
        batches.push(batch.0);
    }
    fs::copy(
        build
            .toolchain
            .join("sysroot/usr/lib")
            .join(target)
            .join("libc++_shared.so"),
        build.libraries.join("libc++_shared.so"),
    )?;
    refuse_oversized_jni_libs(&build.libraries)?;
    let binaries = loaded_images(
        binaries,
        &build.toolchain.join("bin"),
        &build.libraries,
        cancel,
    )?;
    let home = install(root, &evidence, &build.ndk, device, cancel)?;
    let directory = format!(
        "{}/files/{}",
        home,
        evidence_dir
            .file_name()
            .context("evidence run directory")?
            .to_string_lossy()
    );
    let session = Session {
        adb: android_sdk_root()?.join("platform-tools/adb"),
        serial: device.serial.clone(),
        package: consts::PACKAGE.into(),
        directory,
        evidence: evidence.join("invocations"),
        environment: BTreeMap::new(),
        binaries,
        filters: BTreeMap::new(),
    };
    fs::create_dir_all(&session.evidence)?;
    if let Err(error) = session.control(
        &["run-as", consts::PACKAGE, "mkdir", "-p", &session.directory],
        Some(cancel),
    ) {
        return match session.control(
            &["run-as", consts::PACKAGE, "rm", "-rf", &session.directory],
            None,
        ) {
            Ok(_) => Err(error),
            Err(cleanup) => Err(error.context(cleanup)),
        };
    }
    Ok(Prepared {
        root: root.to_owned(),
        evidence,
        target: target.into(),
        cargo_target: build.cargo_target,
        environment: build.environment,
        session,
        batches,
        _cache_lease: build.lease,
    })
}

impl Configured {
    fn batch(
        &self,
        selection: ResolvedLane,
        extra: &[String],
        cancel: &child::Cancel,
    ) -> Result<(Batch, BTreeMap<PathBuf, String>)> {
        let [package] = selection.cargo.packages.as_slice() else {
            bail!("Android build batch must select one package");
        };
        let evidence = self.evidence.join("packages").join(package);
        fs::create_dir_all(&evidence)?;
        let mut command = selection.command(NextestAction::List, extra)?;
        crate::android::composition::verify(&self.root, &self.target, &command, &evidence)?;
        configure_build_command(
            &mut command,
            &self.root,
            &self.environment,
            &self.cargo_target,
        );
        let list = evidence.join("binaries.json");
        logged(&mut command, &list, &evidence.join("build.log"), cancel)?;
        let inventory: BinaryList = serde_json::from_slice(&fs::read(&list)?)?;
        let binaries =
            package_libraries(&list, &inventory, &self.libraries, &self.toolchain, cancel)?;
        retain_packaged_binaries(&list, &binaries)?;
        stage_shared(
            &inventory.rust_build_meta,
            &self.target,
            &self.libraries,
            &self.toolchain,
            cancel,
        )?;
        let TestRunner::Nextest(runner) = selection.runner else {
            bail!("Android test batch needs nextest");
        };
        Ok((Batch { evidence, runner }, binaries))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct BinaryList {
    rust_build_meta: BuildMetadata,
    rust_binaries: BTreeMap<String, Binary>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Binary {
    binary_path: PathBuf,
    build_platform: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct BuildMetadata {
    target_directory: PathBuf,
    non_test_binaries: BTreeMap<String, Vec<NonTestBinary>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct NonTestBinary {
    path: PathBuf,
    kind: String,
    build_platform: String,
}

impl BuildMetadata {
    fn shared_graphs(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.non_test_binaries
            .values()
            .flatten()
            .filter(|binary| {
                binary.kind == "dylib"
                    && binary.build_platform == "target"
                    && binary
                        .path
                        .file_name()
                        .and_then(OsStr::to_str)
                        .is_some_and(is_shared_graph_library)
            })
            .map(|binary| self.target_directory.join(&binary.path))
    }
}

pub(crate) fn is_shared_graph_library(name: &str) -> bool {
    name.starts_with("libkithara_test_dylib")
}

pub(crate) fn oversized_test_libraries(entries: &[(String, u64)]) -> Vec<(String, u64)> {
    const MAX_TEST_LIBRARY_BYTES: u64 = 64 * 1024 * 1024;
    entries
        .iter()
        .filter(|(name, size)| {
            name.ends_with(".so")
                && !is_shared_graph_library(name)
                && *size > MAX_TEST_LIBRARY_BYTES
        })
        .cloned()
        .collect()
}

fn refuse_oversized_jni_libs(libraries: &Path) -> Result<()> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(libraries)
        .with_context(|| format!("reading {} before APK packaging", libraries.display()))?
    {
        let entry = entry?;
        entries.push((
            entry.file_name().to_string_lossy().into_owned(),
            entry.metadata()?.len(),
        ));
    }
    refuse_oversized_staging(&entries)
}

/// The per-image limit catches a test image that missed the shared graph. The
/// total limit holds install time under the 120 s it is given, at a measured
/// 7.9 s per gibibyte.
fn refuse_oversized_staging(entries: &[(String, u64)]) -> Result<()> {
    const MAX_JNI_LIBS_BYTES: u64 = 2 * 1024 * 1024 * 1024;
    let fat = oversized_test_libraries(entries);
    if !fat.is_empty() {
        let detail = fat
            .iter()
            .map(|(name, size)| format!("{name}={size}"))
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "Android test libraries still statically link the product graph ({detail}); refuse APK packaging"
        );
    }
    let total: u64 = entries.iter().map(|(_, size)| size).sum();
    if total > MAX_JNI_LIBS_BYTES {
        bail!("jniLibs is {total} bytes; refuse APK packaging above {MAX_JNI_LIBS_BYTES}");
    }
    Ok(())
}

/// `-C prefer-dynamic` leaves every test image with an undefined reference to
/// the standard library and to the crate carrying the shared graph. Android
/// resolves both out of the directory the installer populates.
fn stage_shared(
    metadata: &BuildMetadata,
    target: &str,
    libraries: &Path,
    toolchain: &Path,
    cancel: &child::Cancel,
) -> Result<()> {
    let sysroot = String::from_utf8(
        Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()?
            .stdout,
    )?;
    let stdlib = Path::new(sysroot.trim())
        .join("lib/rustlib")
        .join(target)
        .join("lib");
    for entry in fs::read_dir(&stdlib)
        .with_context(|| format!("reading {} for shared standard libraries", stdlib.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("libstd-") && name.ends_with(".so") {
            fs::copy(entry.path(), libraries.join(name.as_ref()))?;
        }
    }
    for graph in metadata.shared_graphs() {
        let name = graph.file_name().context("shared graph library filename")?;
        let staged = libraries.join(name);
        fs::copy(&graph, &staged).with_context(|| format!("staging {}", graph.display()))?;
        strip_unneeded(toolchain, &staged, cancel)?;
    }
    Ok(())
}

fn strip_unneeded(toolchain: &Path, library: &Path, cancel: &child::Cancel) -> Result<()> {
    let status = child::run(
        Command::new(toolchain.join("bin/llvm-strip"))
            .arg("--strip-unneeded")
            .arg(library),
        Some(cancel),
    )?;
    if !status.success() {
        bail!("stripping {} failed", library.display());
    }
    Ok(())
}

fn retain_packaged_binaries(list: &Path, packaged: &BTreeMap<PathBuf, String>) -> Result<()> {
    let mut inventory: serde_json::Value = serde_json::from_slice(&fs::read(list)?)?;
    retain_packaged_inventory(&mut inventory, packaged)?;
    fs::write(list, serde_json::to_vec(&inventory)?)?;
    Ok(())
}

pub(super) fn retain_packaged_inventory(
    inventory: &mut serde_json::Value,
    packaged: &BTreeMap<PathBuf, String>,
) -> Result<()> {
    let Some(binaries) = inventory
        .get_mut("rust-binaries")
        .and_then(serde_json::Value::as_object_mut)
    else {
        bail!("binaries.json missing rust-binaries");
    };
    binaries.retain(|_, value| {
        value
            .get("binary-path")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| packaged.contains_key(Path::new(path)))
    });
    Ok(())
}

fn device_test_images(inventory: &BinaryList) -> Result<Vec<PathBuf>> {
    let mut images = Vec::new();
    for binary in inventory.rust_binaries.values() {
        match binary.build_platform.as_str() {
            "host" => continue,
            "target" => {}
            platform => bail!("unknown nextest build platform {platform}"),
        }
        images.push(binary.binary_path.clone());
    }
    Ok(images)
}

fn package_libraries(
    list: &Path,
    inventory: &BinaryList,
    libraries: &Path,
    toolchain: &Path,
    cancel: &child::Cancel,
) -> Result<BTreeMap<PathBuf, String>> {
    let mut binaries = BTreeMap::new();
    let mut sizes = Vec::new();
    for image in device_test_images(inventory)? {
        let hash = hex::encode(Sha256::digest(image.as_os_str().as_encoded_bytes()));
        let name = format!("kithara_test_{hash}");
        let staged = staged_library(libraries, &name);
        fs::copy(&image, &staged)?;
        strip_unneeded(toolchain, &staged, cancel)?;
        sizes.push(serde_json::json!({"binary": image, "original_bytes": fs::metadata(&image)?.len(), "staged_bytes": fs::metadata(&staged)?.len(), "staged_sha256": sha256(&staged)?, "original_sha256": sha256(&image)?}));
        binaries.insert(image, name);
    }
    if binaries.is_empty() {
        bail!("nextest produced no Android test binaries");
    }
    fs::write(
        list.with_file_name("packaged-binaries.json"),
        serde_json::to_vec_pretty(&sizes)?,
    )?;
    Ok(binaries)
}

fn staged_library(libraries: &Path, name: &str) -> PathBuf {
    libraries.join(format!("lib{name}.so"))
}

/// The instrumentation installs the host transport only into an image whose
/// staged library graph binds the install entry point.
fn loaded_images(
    binaries: BTreeMap<PathBuf, String>,
    tools: &Path,
    libraries: &Path,
    cancel: &child::Cancel,
) -> Result<BTreeMap<PathBuf, Image>> {
    let mut binding = Binding::new(tools, libraries, Some(cancel));
    binaries
        .into_iter()
        .map(|(binary, library)| {
            let staged = staged_library(libraries, &library);
            let transport = binding.binds(&staged)?;
            let executable = is_executable(tools, &staged, Some(cancel))?;
            if executable && transport {
                bail!(
                    "{} needs host transport without an Android context",
                    staged.display()
                );
            }
            Ok((
                binary,
                Image {
                    library,
                    transport,
                    executable,
                },
            ))
        })
        .collect()
}

fn is_executable(tools: &Path, image: &Path, cancel: Option<&child::Cancel>) -> Result<bool> {
    let output = child::output(
        Command::new(tools.join("llvm-readobj"))
            .arg("--program-headers")
            .arg(image),
        cancel,
        Duration::from_secs(60),
    )?;
    if !output.status.success() {
        bail!(
            "reading {} program headers failed: {}",
            image.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .any(|line| line.trim() == "Type: PT_INTERP (0x3)"))
}

struct Configured {
    root: PathBuf,
    target: String,
    evidence: PathBuf,
    libraries: PathBuf,
    lease: FileLock,
    ndk: PathBuf,
    toolchain: PathBuf,
    cargo_target: PathBuf,
    environment: BTreeMap<String, String>,
}

fn configure_build_command(
    command: &mut Command,
    root: &Path,
    environment: &BTreeMap<String, String>,
    cargo_target: &Path,
) {
    command
        .current_dir(root)
        .envs(environment)
        .env_remove("FFMPEG_DIR")
        .env("RUSTFLAGS", "-C prefer-dynamic")
        .env("CARGO_TARGET_DIR", cargo_target);
}

fn configure(
    root: &Path,
    evidence: &Path,
    abi: &str,
    target: &str,
    cargo_profile: &OsStr,
    context_features: &BTreeSet<String>,
    cancel: &child::Cancel,
) -> Result<Configured> {
    let extension = KitharaExt::load(root)?;
    let api = &extension.android.api_level;
    let ndk = ndk_root()?;
    let toolchain = ndk_prebuilt()?;
    let source = root.join("android/native-test");
    let mut digest = Sha256::new();
    for file in ["native/bootstrap.rs", "native/bridge.c", "native/linker.sh"] {
        digest.update(fs::read(source.join(file))?);
    }
    digest.update(fs::read(root.join("xtask/src/android/native/link.rs"))?);
    digest.update(ndk.as_os_str().as_encoded_bytes());
    digest.update(target.as_bytes());
    digest.update(api.as_bytes());
    let target_dir = root.join(
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| PathBuf::from("target"), PathBuf::from),
    );
    let cache = target_dir
        .join("android-native")
        .join(hex::encode(digest.finalize()));
    fs::create_dir_all(cache.join("objects"))?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(cache.join("run.lock"))?;
    let lease = FileLock::try_exclusive(lock)
        .context("another Android baseline owns this native build cache")?;
    let linker = cache.join("linker.sh");
    fs::copy(source.join("native/linker.sh"), &linker)?;
    let cargo_target = cache.join("cargo");
    let mut metadata_command = Command::new("cargo");
    metadata_command
        .current_dir(root)
        .args(["metadata", "--format-version", "1", "--locked"]);
    logged(
        &mut metadata_command,
        &evidence.join("cargo-metadata.json"),
        &evidence.join("metadata.log"),
        cancel,
    )?;
    let compiler = toolchain.join(format!("bin/{target}{api}-clang"));
    let bridge = cache.join(format!("bridge-{target}.o"));
    let mut cc = Command::new(&compiler);
    cc.args(["-fPIC", "-c"])
        .arg(source.join("native/bridge.c"))
        .arg("-o")
        .arg(&bridge);
    logged(
        &mut cc,
        &evidence.join("bridge.stdout.log"),
        &evidence.join("bridge.log"),
        cancel,
    )?;
    let output = child::output(
        Command::new("cargo")
            .current_dir(root)
            .env("ANDROID_NDK_HOME", &ndk)
            .args(["ndk-env", "--target", abi, "--platform", api, "--json"]),
        Some(cancel),
        Duration::from_secs(30),
    )?;
    if !output.status.success() {
        bail!(
            "cargo ndk-env failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut environment: BTreeMap<String, String> = serde_json::from_slice(&output.stdout)?;
    for name in ["CFLAGS", "CXXFLAGS"] {
        if let Some(flags) = environment.remove(name) {
            environment.insert(format!("{name}_{target}"), flags);
        }
    }
    // Native build scripts read the NDK out of the environment.
    environment.insert("ANDROID_NDK_HOME".into(), ndk.display().to_string());
    let target_key = target.replace('-', "_").to_ascii_uppercase();
    environment.remove(&format!("CARGO_TARGET_{target_key}_RUNNER"));
    environment.insert(
        format!("CARGO_TARGET_{target_key}_LINKER"),
        linker.display().to_string(),
    );
    let link_path = cache.join(format!("link-{target}.json"));
    environment.insert(
        "KITHARA_ANDROID_LINK_CONFIG".into(),
        link_path.display().to_string(),
    );
    environment.insert(
        "KITHARA_ANDROID_XTASK".into(),
        env::current_exe()?.display().to_string(),
    );
    let report = evidence.join("ndk-context.jsonl");
    let mut context = Command::new("cargo");
    context
        .args([
            "build",
            "--locked",
            "--package",
            "ndk-context",
            "--message-format=json",
            "--target",
            target,
            "--profile",
        ])
        .arg(cargo_profile);
    configure_build_command(&mut context, root, &environment, &cargo_target);
    logged(
        &mut context,
        &report,
        &evidence.join("ndk-context.log"),
        cancel,
    )?;
    let link = link::Config {
        compiler,
        target: target.into(),
        source: source.join("native/bootstrap.rs"),
        bridge,
        objects: cache.join("objects"),
        ndk_context: context_archive(&report, context_features)?,
    };
    fs::write(link_path, serde_json::to_vec_pretty(&link)?)?;
    Ok(Configured {
        root: root.to_owned(),
        target: target.to_owned(),
        evidence: evidence.to_owned(),
        libraries: evidence.join("jniLibs").join(abi),
        lease,
        ndk,
        toolchain,
        cargo_target,
        environment,
    })
}

fn context_archive(report: &Path, features: &BTreeSet<String>) -> Result<PathBuf> {
    let mut archives = Vec::new();
    for message in Message::parse_stream(BufReader::new(fs::File::open(report)?)) {
        if let Message::CompilerArtifact(artifact) = message?
            && artifact.target.name == "ndk_context"
        {
            if artifact.features.len() != features.len()
                || artifact
                    .features
                    .iter()
                    .any(|feature| !features.contains(feature))
            {
                bail!("ndk-context archive features differ from the Android component graph");
            }
            archives.extend(
                artifact
                    .filenames
                    .into_iter()
                    .filter(|path| path.extension() == Some("rlib"))
                    .map(Utf8PathBuf::into_std_path_buf),
            );
        }
    }
    match archives.as_slice() {
        [path] if path.is_file() => Ok(path.clone()),
        [path] => bail!("Cargo's ndk-context archive is missing: {}", path.display()),
        [] => bail!("Cargo reported no ndk-context archive"),
        _ => bail!("Cargo reported multiple ndk-context archives"),
    }
}

fn install(
    root: &Path,
    evidence: &Path,
    ndk: &Path,
    device: &Selected,
    cancel: &child::Cancel,
) -> Result<String> {
    let gradle_build = evidence.join("apk");
    let mut gradle = Command::new(root.join("android/gradlew"));
    gradle
        .current_dir(root.join("android/native-test"))
        .env("ANDROID_HOME", android_sdk_root()?)
        .arg("assembleDebug")
        .args(["-x", ":android:lib:generateKitharaFfi"])
        .arg("--no-daemon")
        .arg(format!("-Pkithara.nativeTestNdk={}", ndk.display()))
        .arg(format!(
            "-Pkithara.nativeTestLibraries={}",
            evidence.join("jniLibs").display()
        ))
        .arg(format!(
            "-Pkithara.nativeTestBuild={}",
            gradle_build.display()
        ));
    logged(
        &mut gradle,
        &evidence.join("apk.stdout.log"),
        &evidence.join("apk.log"),
        cancel,
    )?;
    let apk = gradle_build.join("outputs/apk/debug/kithara-native-test-debug.apk");
    let installed = child::output(
        device.adb().arg("install").arg("-r").arg(&apk),
        Some(cancel),
        Duration::from_secs(120),
    )?;
    fs::write(
        evidence.join("install.log"),
        [&installed.stdout[..], &installed.stderr[..]].concat(),
    )?;
    if !installed.status.success() {
        bail!("native test APK install failed; see install.log");
    }
    let home = child::output(
        device
            .adb()
            .args(["shell", "run-as", consts::PACKAGE, "pwd"]),
        Some(cancel),
        Duration::from_secs(10),
    )?;
    if !home.status.success() {
        bail!("resolving native test application directory failed");
    }
    Ok(String::from_utf8(home.stdout)?.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    mod consts {
        pub(super) const ASSETS_LIB: &str = r#""kithara-assets": {
        "binary-id": "kithara-assets",
        "binary-name": "kithara_assets",
        "kind": "lib",
        "binary-path": "/deps/kithara_assets-1",
        "build-platform": "target"
    }"#;

        pub(super) const ASSETS_TEST: &str = r#""kithara-assets::crash_recovery": {
        "binary-id": "kithara-assets::crash_recovery",
        "binary-name": "crash_recovery",
        "kind": "test",
        "binary-path": "/deps/crash_recovery-2",
        "build-platform": "target"
    }"#;

        pub(super) const MACROS_PROC: &str = r#""kithara-test-macros": {
        "binary-id": "kithara-test-macros",
        "binary-name": "kithara_test_macros",
        "kind": "proc-macro",
        "binary-path": "/deps/kithara_test_macros-3",
        "build-platform": "host"
    }"#;

        pub(super) const DEVTOOLS_LIB: &str = r#""kithara-devtools": {
        "binary-id": "kithara-devtools",
        "binary-name": "kithara_devtools",
        "kind": "lib",
        "binary-path": "/deps/kithara_devtools-4",
        "build-platform": "host"
    }"#;

        pub(super) const INTEGRATION_LIB: &str = r#""kithara-integration-tests": {
        "binary-id": "kithara-integration-tests",
        "binary-name": "kithara_integration_tests",
        "kind": "lib",
        "binary-path": "/deps/kithara_integration_tests-5",
        "build-platform": "target"
    }"#;
    }

    #[test]
    fn packaged_images_retain_their_elf_runtime() {
        let tool = crate::sysroot::tool("llvm-readobj").expect("llvm-tools are installed");
        let tools = tool.parent().expect("LLVM tool directory");
        let fixtures =
            crate::testing::workspace::root().join("xtask/tests/fixtures/android-runtime");
        assert!(is_executable(tools, &fixtures.join("executable.so"), None).unwrap());
        assert!(!is_executable(tools, &fixtures.join("context.so"), None).unwrap());
    }

    fn inventory(entries: &str) -> BinaryList {
        serde_json::from_str(&format!(
            r#"{{"rust-build-meta": {{"target-directory":"/target","non-test-binaries":{{}}}},
                "rust-binaries": {{{entries}}}}}"#
        ))
        .expect("nextest inventory is valid JSON")
    }

    #[test]
    fn staging_takes_every_target_platform_test_image() {
        let images = device_test_images(&inventory(&format!(
            "{ASSETS_LIB}, {ASSETS_TEST}, {MACROS_PROC}, {DEVTOOLS_LIB}",
            ASSETS_LIB = consts::ASSETS_LIB,
            ASSETS_TEST = consts::ASSETS_TEST,
            DEVTOOLS_LIB = consts::DEVTOOLS_LIB,
            MACROS_PROC = consts::MACROS_PROC
        )))
        .expect("the inventory names known build platforms");
        assert!(images.contains(&PathBuf::from("/deps/kithara_assets-1")));
        assert!(images.contains(&PathBuf::from("/deps/crash_recovery-2")));
        assert_eq!(images.len(), 2);
    }

    #[test]
    fn staging_follows_the_resolved_inventory_without_package_exclusions() {
        let images = device_test_images(&inventory(&format!(
            "{INTEGRATION_LIB}, {ASSETS_TEST}",
            ASSETS_TEST = consts::ASSETS_TEST,
            INTEGRATION_LIB = consts::INTEGRATION_LIB
        )))
        .expect("the inventory names known build platforms");
        assert_eq!(images.len(), 2);
        assert!(images.contains(&PathBuf::from("/deps/crash_recovery-2")));
    }

    #[test]
    fn staging_uses_nextest_dylib_path_in_both_cargo_layouts() -> Result<()> {
        let graph_path = "aarch64-linux-android/test-release/libkithara_test_dylib.so";
        for binary_path in [
            "/target/aarch64-linux-android/test-release/deps/availability-1234",
            "/target/aarch64-linux-android/test-release/build/kithara-assets/1234/out/availability-1234",
        ] {
            let inventory: BinaryList = serde_json::from_value(serde_json::json!({
                "rust-build-meta": {
                    "target-directory": "/target",
                    "non-test-binaries": {
                        "kithara-test-dylib": [
                            {"path": graph_path, "kind": "dylib", "build-platform": "target"},
                            {"path": "test-release/libkithara_test_dylib.dylib", "kind": "dylib", "build-platform": "host"}
                        ]
                    }
                },
                "rust-binaries": {
                    "availability": { "binary-path": binary_path, "build-platform": "target" }
                }
            }))?;
            assert_eq!(
                inventory
                    .rust_build_meta
                    .shared_graphs()
                    .collect::<Vec<_>>(),
                [Path::new("/target").join(graph_path)]
            );
        }
        Ok(())
    }

    fn staged_entries(count: u64) -> Vec<(String, u64)> {
        (0..count)
            .map(|index| (format!("libkithara_test_{index}.so"), 64 * 1024 * 1024))
            .collect()
    }

    #[test]
    fn staging_accepts_a_total_above_a_gibibyte() {
        let mut entries = staged_entries(16);
        entries.push(("libc++_shared.so".into(), 1));
        refuse_oversized_staging(&entries).expect("a staging directory this size installs");
    }

    #[test]
    fn staging_refuses_a_total_above_the_install_budget() {
        let mut entries = staged_entries(32);
        entries.push(("libc++_shared.so".into(), 1));
        let error = refuse_oversized_staging(&entries)
            .expect_err("a staging directory this size blocks packaging")
            .to_string();
        assert!(error.contains("2147483649"), "{error}");
        assert!(error.contains("2147483648"), "{error}");
    }

    #[test]
    fn staging_refuses_an_image_that_missed_the_shared_graph() {
        let error = refuse_oversized_staging(&[
            ("libkithara_test_abc.so".into(), 64 * 1024 * 1024 + 1),
            ("libkithara_test_dylib.so".into(), 109 * 1024 * 1024),
        ])
        .expect_err("an image carrying the product graph blocks packaging")
        .to_string();
        assert!(error.contains("libkithara_test_abc.so=67108865"), "{error}");
        assert!(!error.contains("libkithara_test_dylib"), "{error}");
    }
}
