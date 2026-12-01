use std::{env, error::Error, io, process::Command};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RUSTC");
    if env::var_os("CARGO_FEATURE_CLI").is_none() {
        return Ok(());
    }
    let rustc = env::var_os("RUSTC").ok_or_else(|| io::Error::other("Cargo did not set RUSTC"))?;
    let output = Command::new(rustc).arg("--version").output()?;
    if !output.status.success() {
        return Err(io::Error::other(String::from_utf8_lossy(&output.stderr)).into());
    }
    let version = String::from_utf8(output.stdout)?;
    println!(
        "cargo:rustc-env=KITHARA_XTASK_RUSTC_VERSION={}",
        version.trim()
    );
    Ok(())
}
