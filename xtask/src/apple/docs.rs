use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use kithara_devtools::common::tools::ToolsConfig;

use crate::ci::process::Process;

/// Build and combine Swift documentation with the toolchain commands.
///
/// The sandboxed plugin stalls in `CoreServices` during a Foundation directory scan on the CI host.
/// Direct symbol emission and DocC conversion avoid that plugin operation.
pub(super) fn build(
    hosting_base: Option<&str>,
    process: &Process,
    tools: &ToolsConfig,
) -> Result<()> {
    process.run(
        tools.program("just"),
        &["_xtask", "apple", "docgen"],
        "generate Apple documentation extensions",
    )?;
    let symbols = process.root().join("docs-build/symbols");
    if !process.is_recording() && symbols.exists() {
        fs::remove_dir_all(&symbols).context("remove previous Swift symbol graphs")?;
    }
    fs::create_dir_all(&symbols)?;
    let mut command = process.command(tools.program("swift"));
    command
        .args([
            "build",
            "--target",
            "KitharaRx",
            "-Xswiftc",
            "-emit-symbol-graph",
            "-Xswiftc",
            "-emit-symbol-graph-dir",
            "-Xswiftc",
        ])
        .arg(&symbols)
        .args(["-Xswiftc", "-emit-extension-block-symbols"])
        .env("KITHARA_LOCAL_DEV", "1");
    process.run_command(&mut command, "build Swift symbol graphs")?;
    for name in ["Kithara", "KitharaRx"] {
        convert(name, hosting_base, process, tools)?;
    }
    let archive = process.root().join("docs-build/Kithara.doccarchive");
    if !process.is_recording() && archive.exists() {
        fs::remove_dir_all(&archive).context("remove previous combined documentation")?;
    }
    process.run(
        tools.program("xcrun"),
        &[
            "docc",
            "merge",
            "docs-build/Kithara-module.doccarchive",
            "docs-build/KitharaRx-module.doccarchive",
            "--output-path",
            "docs-build/Kithara.doccarchive",
            "--synthesized-landing-page-name",
            "Kithara",
            "--synthesized-landing-page-kind",
            "Package",
        ],
        "merge Swift documentation",
    )
}

fn convert(
    name: &str,
    hosting_base: Option<&str>,
    process: &Process,
    tools: &ToolsConfig,
) -> Result<()> {
    let symbols = process.root().join("docs-build/symbols");
    let selected = process.root().join(format!("docs-build/{name}-symbols"));
    if !process.is_recording() {
        stage_symbol_graphs(&symbols, &selected, name)?;
    }
    let archive = format!("docs-build/{name}-module.doccarchive");
    let mut command = process.command(tools.program("xcrun"));
    command.args(["docc", "convert"]);
    if name == "Kithara" {
        command.arg("apple/Sources/Kithara/Kithara.docc");
    }
    command
        .args([
            "--fallback-display-name",
            name,
            "--fallback-bundle-identifier",
            name,
            "--additional-symbol-graph-dir",
        ])
        .arg(selected)
        .args([
            "--output-path",
            &archive,
            "--emit-lmdb-index",
            "--enable-experimental-external-link-support",
        ]);
    if name == "KitharaRx" {
        command.args(["--dependency", "docs-build/Kithara-module.doccarchive"]);
    }
    if let Some(base) = hosting_base {
        command.args([
            "--transform-for-static-hosting",
            "--hosting-base-path",
            base,
        ]);
    }
    process.run_command(&mut command, &format!("convert {name} documentation"))
}

fn stage_symbol_graphs(source: &Path, selected: &Path, name: &str) -> Result<()> {
    if selected.exists() {
        fs::remove_dir_all(selected)?;
    }
    fs::create_dir_all(selected)?;
    let module = format!("{name}.symbols.json");
    let extension = format!("{name}@");
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let filename = entry.file_name();
        let filename = filename.to_string_lossy();
        if filename == module
            || (filename.starts_with(&extension) && filename.ends_with(".symbols.json"))
        {
            fs::copy(entry.path(), selected.join(filename.as_ref()))?;
        }
    }
    ensure!(
        selected.join(module).is_file(),
        "Swift build produced no symbol graph for {name}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::process::Recording;

    #[test]
    fn documentation_builds_both_modules_and_combines_their_archives() {
        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("docs-build/Kithara.doccarchive");
        fs::create_dir_all(&archive).unwrap();
        let previous = archive.join("index.html");
        fs::write(&previous, "previous documentation").unwrap();
        let symbols = root.path().join("docs-build/symbols");
        fs::create_dir_all(&symbols).unwrap();
        let graph = symbols.join("Kithara.symbols.json");
        fs::write(&graph, "previous graph").unwrap();
        for hosting_base in [None, Some("kithara/docs/ios")] {
            let process = Process::recording(root.path(), Recording::default());
            build(hosting_base, &process, &ToolsConfig::default()).unwrap();
            assert_eq!(
                fs::read_to_string(&previous).unwrap(),
                "previous documentation"
            );
            assert_eq!(fs::read_to_string(&graph).unwrap(), "previous graph");
            let recording = process.recorded().unwrap();
            let steps = recording.steps();
            assert_eq!(steps.len(), 5);
            assert_eq!(steps[0].args, ["_xtask", "apple", "docgen"]);
            assert_eq!(steps[1].program, "swift");
            assert_eq!(steps[1].args[..3], ["build", "--target", "KitharaRx"]);
            assert_eq!(steps[1].env["KITHARA_LOCAL_DEV"], "1");
            assert!(steps[1].args.iter().any(|arg| arg == "-emit-symbol-graph"));
            for (step, name) in steps[2..4].iter().zip(["Kithara", "KitharaRx"]) {
                assert_eq!(step.program, "xcrun");
                assert_eq!(step.args[..2], ["docc", "convert"]);
                assert!(
                    step.args
                        .windows(2)
                        .any(|args| args == ["--fallback-bundle-identifier", name])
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
                            .ends_with(&["--hosting-base-path".to_owned(), base.to_owned()])
                    );
                }
            }
            assert!(
                steps[2]
                    .args
                    .iter()
                    .any(|arg| arg == "apple/Sources/Kithara/Kithara.docc")
            );
            assert!(
                steps[3]
                    .args
                    .windows(2)
                    .any(|args| args == ["--dependency", "docs-build/Kithara-module.doccarchive"])
            );
            assert_eq!(
                steps[4].args[..4],
                [
                    "docc",
                    "merge",
                    "docs-build/Kithara-module.doccarchive",
                    "docs-build/KitharaRx-module.doccarchive"
                ]
            );
            assert!(
                steps[4]
                    .args
                    .windows(2)
                    .any(|args| args == ["--output-path", "docs-build/Kithara.doccarchive"])
            );
        }
    }

    #[test]
    fn symbol_graph_selection_keeps_only_the_module_and_its_extensions() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let selected = root.path().join("selected");
        fs::create_dir(&source).unwrap();
        for name in [
            "Kithara.symbols.json",
            "Kithara@KitharaFFI.symbols.json",
            "KitharaRx.symbols.json",
            "KitharaFFI.symbols.json",
            "RxSwift.symbols.json",
        ] {
            fs::write(source.join(name), "{}").unwrap();
        }
        stage_symbol_graphs(&source, &selected, "Kithara").unwrap();
        assert_eq!(fs::read_dir(&selected).unwrap().count(), 2);
        assert!(selected.join("Kithara.symbols.json").is_file());
        assert!(selected.join("Kithara@KitharaFFI.symbols.json").is_file());
        fs::write(selected.join("stale.symbols.json"), "{}").unwrap();
        stage_symbol_graphs(&source, &selected, "Kithara").unwrap();
        assert_eq!(fs::read_dir(&selected).unwrap().count(), 2);
        assert!(stage_symbol_graphs(&source, &selected, "Missing").is_err());
    }
}
