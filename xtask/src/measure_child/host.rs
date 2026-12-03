use std::{fs, path::Path, process::Command, time::Duration};

use anyhow::{Context, Result, ensure};
use kithara_devtools::perf::host::snapshot_values;
use objc2_foundation::NSProcessInfo;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(super) fn observe(directory: &Path, index: usize, child: Option<u32>) -> Result<Value> {
    let power = crate::child::output(
        Command::new("/usr/bin/pmset").args(["-g", "batt"]),
        None,
        Duration::from_secs(2),
    )
    .context("observe host power source")?;
    ensure!(power.status.success(), "power observation failed");
    let power_text = std::str::from_utf8(&power.stdout).context("power observation UTF-8")?;
    let state = NSProcessInfo::processInfo().thermalState();
    let processes = crate::child::output(
        Command::new("/bin/ps")
            .args(["-axo", "pid=,ppid=,pcpu=,comm="])
            .env("LC_ALL", "C"),
        None,
        Duration::from_secs(2),
    )
    .context("observe competing host processes")?;
    ensure!(processes.status.success(), "process observation failed");
    let processes_text =
        std::str::from_utf8(&processes.stdout).context("process observation UTF-8")?;
    let mut observation = snapshot_values(
        power_text,
        i64::try_from(state.0).context("native thermal state width")?,
        processes_text,
        std::process::id(),
        child,
    )?;
    let thermal = serde_json::to_vec(&json!({
        "source": "NSProcessInfo.thermalState", "value": state.0,
        "state": observation["thermal_state"],
    }))?;
    let artifacts = [
        ("power", "power.txt", power.stdout.as_slice()),
        ("thermal", "thermal.json", thermal.as_slice()),
        ("processes", "processes.txt", processes.stdout.as_slice()),
    ]
    .into_iter()
    .map(|(role, name, bytes)| {
        let path = directory.join(format!("{index:06}-{name}"));
        let mut file = fs::File::create_new(&path).context("create raw host evidence")?;
        std::io::Write::write_all(&mut file, bytes).context("retain raw host evidence")?;
        Ok(json!({"role": role, "path": super::command::os_value(path.as_os_str()), "sha256": hex::encode(Sha256::digest(bytes))}))
    })
    .collect::<Result<Vec<_>>>()?;
    observation["artifacts"] = json!(artifacts);
    Ok(observation)
}
