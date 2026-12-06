#[cfg(unix)]
#[path = "support/native_decode.rs"]
mod workload;

#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
use anyhow::{Context, Result, ensure};
#[cfg(unix)]
use workload::Workload;

#[cfg(unix)]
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
    ensure!(
        args.len() == if admit { 4 } else { 3 },
        "wrong native argument count"
    );
    let work = Workload::ALL
        .into_iter()
        .find(|work| work.id() == args[1])
        .context("unknown native workload ID")?;
    let record = workload::execute(
        work,
        Path::new(&args[2]),
        if admit {
            Some(Path::new(&args[3]))
        } else {
            None
        },
    )?;
    println!("{record}");
    Ok(())
}

#[cfg(not(unix))]
fn main() {
    eprintln!("native decode observation unavailable on this platform");
    std::process::exit(2);
}
