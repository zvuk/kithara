#!/usr/bin/env python3
"""Record unit graphs from one isolated planner run before returning Cargo's output."""

from pathlib import Path
import gzip
import json
import os
import subprocess
import sys

arguments = sys.argv[1:]
directory = Path(os.environ["AFFECTED_GRAPH_RECEIPTS"])
if Path(sys.argv[0]).name == "rustup":
    process = subprocess.run([os.environ["AFFECTED_REAL_RUSTUP"], *arguments], capture_output=True)
    is_graph_cargo = (
        len(arguments) == 4 and arguments[:2] == ["which", "--toolchain"]
        and arguments[2].startswith("nightly-") and arguments[3] == "cargo"
    )
    if is_graph_cargo and process.returncode == 0:
        cargo = process.stdout.decode().strip()
        (directory / "nightly-cargo.txt").write_text(cargo + "\n")
        sys.stdout.write(str(Path(sys.argv[0]).with_name("graph-cargo")) + "\n")
    else:
        sys.stdout.buffer.write(process.stdout)
else:
    cargo = (directory / "nightly-cargo.txt").read_text().strip()
    process = subprocess.run([cargo, *arguments], capture_output=True)
    if "--unit-graph" not in arguments or arguments[:1] != ["test"]:
        sys.stdout.buffer.write(process.stdout)
        sys.stderr.buffer.write(process.stderr)
        raise SystemExit(process.returncode)
    index = len(list(directory.glob("*.json.gz")))
    receipt = {
        "argv": [cargo, *arguments],
        "cwd": os.getcwd(),
        "exit_code": process.returncode,
        "stderr": process.stderr.decode(errors="replace"),
    }
    if process.returncode == 0:
        receipt["graph"] = json.loads(process.stdout)
    with gzip.open(directory / f"{index:03}.json.gz", "wt") as file:
        json.dump(receipt, file, separators=(",", ":"))
    sys.stdout.buffer.write(process.stdout)
sys.stderr.buffer.write(process.stderr)
raise SystemExit(process.returncode)
