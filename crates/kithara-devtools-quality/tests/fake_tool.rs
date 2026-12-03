use std::{env, fs, process::Command};

#[test]
fn fake_tool_prints_version_and_configured_report() {
    let temp = tempfile::tempdir().expect("tempdir for fake tool double");
    let program = temp.path().join(format!(
        "kithara-devtools-fake-tool{}",
        env::consts::EXE_SUFFIX
    ));
    fs::copy(env!("CARGO_BIN_EXE_kithara-devtools-fake-tool"), &program)
        .expect("copy fake tool binary");
    fs::write(
        program.with_extension("behaviour"),
        "1.2.3\n1\n{\"ok\":true}\n",
    )
    .expect("write fake tool behaviour");

    let version = Command::new(&program)
        .arg("--version")
        .output()
        .expect("run fake tool --version");
    assert!(version.status.success(), "version exit should succeed");
    assert_eq!(String::from_utf8_lossy(&version.stdout), "1.2.3\n");

    let invoke = Command::new(&program)
        .arg("analyze")
        .output()
        .expect("run fake tool analyze");
    assert_eq!(invoke.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&invoke.stdout), "{\"ok\":true}\n");
}
