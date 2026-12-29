#[cfg(all(unix, not(target_os = "android")))]
#[path = "support/native_decode.rs"]
mod workload;

#[cfg(all(unix, not(target_os = "android")))]
use std::path::Path;

#[cfg(all(unix, not(target_os = "android")))]
use anyhow::{Context, Result, ensure};
#[cfg(all(unix, not(target_os = "android")))]
use workload::Workload;

#[cfg(all(unix, not(target_os = "android")))]
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--list"] {
        println!(
            "{}",
            serde_json::to_string(&Workload::ALL.map(Workload::inventory))?
        );
        return Ok(());
    }
    ensure!(
        matches!(args.first().map(String::as_str), Some("--admit" | "--run")),
        "expected --list, --admit <id> <input> <capture> or --run <id> <input>"
    );
    let admit = args[0] == "--admit";
    let positional = if admit { 4 } else { 3 };
    ensure!(args.len() >= positional, "missing native arguments");
    let work = Workload::ALL
        .into_iter()
        .find(|work| work.id() == args[1])
        .context("unknown native workload ID")?;
    let capture = admit.then(|| Path::new(&args[3]));
    let input = Path::new(&args[2]);
    let record = if let [flag, path, digest, frames] = &args[positional..] {
        ensure!(
            matches!(work, Workload::Yuby)
                && flag == "--sdk"
                && std::env::var("KITHARA_YUBY_SHA256").ok().as_ref() == Some(digest),
            "Yuby SDK lacks explicit authorization"
        );
        let sdk = workload::Yuby::load(Path::new(path), digest)?;
        workload::execute_admitted(work, input, capture, Some((&sdk, frames.parse()?)))?
    } else {
        ensure!(args.len() == positional, "wrong native argument count");
        workload::execute(work, input, capture)?
    };
    println!("{record}");
    Ok(())
}

#[cfg(not(all(unix, not(target_os = "android"))))]
fn main() {
    eprintln!("native decode observation unavailable on this platform");
    std::process::exit(2);
}
