from collections import Counter
from pathlib import Path
from functools import cache
import gzip
import platform
import re
import shutil
import sys
import tomllib
from tempfile import mkdtemp
from time import perf_counter
import argparse
import hashlib
import json
import os
import subprocess

parser = argparse.ArgumentParser()
parser.add_argument("--repository", type=Path, required=True)
parser.add_argument("--output", type=Path, required=True)
args = parser.parse_args()
repository = args.repository.resolve(strict=True)
binary = Path(subprocess.check_output(
    ["just", "_xtask-cached", "strict", "self-cache", "probe"], cwd=repository,
    text=True,
).strip())
binary = binary.resolve(strict=True)
planner_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repository, text=True).strip()
artifact = Path(__file__).resolve().parent
corpus = json.loads((artifact / "affected-replay-corpus.json").read_text())
output = args.output.resolve()
identity = {name: os.environ.get(name) for name in ("GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "CI_JOB_ID")}
assert any(identity.values()), "native qualification receipts require a CI job"
native = json.loads((output.parent / "native.json").read_text())
assert native["head"] == planner_sha and native["identity"] == identity, "native receipt belongs to another source or job"
assert native["configurations"] and not native["failures"], "native matrix did not pass"
assert all(item["error"] is None for item in native["configurations"]), "native matrix contains a failed configuration"
output.mkdir(exist_ok=False)
env = os.environ.copy()
for name in ("GIT_DIR", "GIT_WORK_TREE", "KITHARA_PIPELINE_KIND", "KITHARA_AFFECTED", "KITHARA_AFFECTED_BASE"):
    env.pop(name, None)
with binary.open("rb") as file:
    binary_sha256 = hashlib.file_digest(file, "sha256").hexdigest()


def git(*command, cwd=repository):
    return subprocess.check_output(["git", *command], cwd=cwd, env=env)


def plan(root, directory, label, *arguments, environment=env):
    started = perf_counter()
    candidate = subprocess.run(
        [str(binary), "affected", *arguments],
        cwd=root,
        env=environment,
        capture_output=True,
        check=False,
    )
    wall_seconds = perf_counter() - started
    (directory / f"{label}.stdout").write_bytes(candidate.stdout)
    (directory / f"{label}.stderr").write_bytes(candidate.stderr)
    candidate.check_returncode()
    snapshot = json.loads((root / "target/affected-plan.json").read_bytes())
    (directory / f"{label}.json").write_text(json.dumps(snapshot, indent=2) + "\n")
    return snapshot, wall_seconds


def graph_entries(root, entries):
    config = tomllib.loads((root / ".config/xtask.toml").read_text())
    for entry in entries:
        lane, step_number = entry["configuration"].split("/")
        lane = config["ext"]["ci"]["lanes"][lane]
        step = lane["steps"][int(step_number) - 1]
        args = step.get("args_by_kind", {}).get("main", step["args"])
        role = step.get("program", lane["program"])
        if not (
            role == "just" and args[:2] == ["test", "run"]
            or role == "<xtask>" and args[:1] == ["test"]
        ):
            continue
        if {"--lane=doc", "--lane=loom"}.intersection(args):
            continue
        host = lane.get("os", [])
        supported = [host] if isinstance(host, str) else host
        if supported and sys.platform.replace("darwin", "macos") not in supported:
            continue
        architectures = {
            value.removeprefix("arch:") for value in lane.get("semantics", {}).get("capabilities", [])
            if value.startswith("arch:")
        }
        machine = {"arm64": "aarch64", "AMD64": "x86_64"}.get(platform.machine(), platform.machine())
        if architectures and machine not in architectures:
            continue
        yield entry


def target_identity(unit, metadata):
    package = metadata[unit["pkg_id"]]
    target = unit["target"]
    return f'{package}::{target["kind"][0]}::{target["name"]}'


@cache
def source_text(path):
    return path.read_text() if path.is_file() else ""


def declares_module(source, changed):
    if source == changed:
        return True
    module_dir = (
        source.parent if source.name in {"lib.rs", "main.rs", "mod.rs"}
        else source.with_suffix("")
    )
    if not changed.is_relative_to(module_dir):
        return False
    relative = changed.relative_to(module_dir)
    names = list(relative.parts[:-1])
    if relative.name != "mod.rs":
        names.append(relative.stem)
    if not names:
        return False
    for index, name in enumerate(names):
        pattern = r"(?m)^\s*(?:pub(?:\([^\n]*\))?\s+)?mod\s+(?:r#)?" + re.escape(name) + r"\s*([;{])"
        declaration = re.search(pattern, source_text(source))
        if declaration is None:
            return False
        if index == len(names) - 1:
            return True
        child = module_dir / name
        if declaration[1] == ";":
            source = child.with_suffix(".rs")
            if not source.is_file():
                source = child / "mod.rs"
        module_dir = child
    return False


def reachable_seeds(graph, paths, root, members):
    units = graph["units"]
    package_for = {
        package["id"]: (package["name"], Path(package["manifest_path"]).parent)
        for package in members
    }
    seeds = set()
    source_paths = {Path(unit["target"]["src_path"]) for unit in units}
    for path in paths:
        changed = root / path
        direct = changed in source_paths
        for index, unit in enumerate(units):
            source = Path(unit["target"]["src_path"])
            package = package_for.get(unit["pkg_id"])
            if package is None:
                continue
            _, member = package
            if direct:
                matches = source == changed
            elif changed.suffix != ".rs":
                matches = changed.is_relative_to(member) and path not in {"Cargo.lock", "Cargo.toml"} and changed.name != "Cargo.toml"
            else:
                matches = declares_module(source, changed)
            if matches:
                seeds.add(index)
    expected = set()
    names = {identifier: name for identifier, (name, _) in package_for.items()}
    for target in graph["roots"]:
        pending = [target]
        visited = set()
        while pending:
            index = pending.pop()
            if index in visited:
                continue
            visited.add(index)
            if index in seeds:
                expected.add(target_identity(units[target], names))
                break
            pending.extend(edge["index"] for edge in units[index]["dependencies"])
    return expected


def graph_delta(current, previous, root, base_root, members):
    def shapes(graph, checkout):
        def normal(value):
            if isinstance(value, str):
                return value.replace(checkout.as_uri(), "file://{root}").replace(str(checkout), "{root}")
            if isinstance(value, list):
                return [normal(item) for item in value]
            if isinstance(value, dict):
                return {key: normal(item) for key, item in value.items()}
            return value

        @cache
        def signature(index):
            unit = graph["units"][index]
            props = {key: value for key, value in unit.items() if key != "dependencies"}
            dependencies = []
            for edge in unit["dependencies"]:
                flags = {key: value for key, value in edge.items() if key != "index"}
                dependencies.append((json.dumps(normal(flags), sort_keys=True), signature(edge["index"])))
            payload = json.dumps([normal(props), sorted(dependencies)], sort_keys=True)
            return hashlib.sha256(payload.encode()).hexdigest()

        result = {}
        for index in graph["roots"]:
            unit = graph["units"][index]
            target = unit["target"]
            key = (normal(unit["pkg_id"]), target["name"], target["kind"][0], unit["mode"])
            result.setdefault(key, Counter())[signature(index)] += 1
        return result

    head_shapes = shapes(current, root)
    base_shapes = shapes(previous, base_root)
    names = {package["id"]: package["name"] for package in members}
    normalized_names = {
        identifier.replace(root.as_uri(), "file://{root}").replace(str(root), "{root}"): name
        for identifier, name in names.items()
    }
    return {
        f"{normalized_names[package]}::{kind}::{target}"
        for (package, target, kind, mode), closure in head_shapes.items()
        if closure != base_shapes.get((package, target, kind, mode))
    }


def closure_check(root, directory, selected, paths, base):
    entries = selected["entries"]
    if all(entry["decision"] == "full" for entry in entries):
        return {"checked": "full-plan", "missing": {}}
    capture = directory / "raw-graphs"
    capture.mkdir()
    shim = directory / "graph-bin"
    shim.mkdir()
    for command in ("rustup", "graph-cargo"):
        (shim / command).symlink_to(artifact / "affected-graph-receipt.py")
    replay_env = dict(
        env, AFFECTED_GRAPH_RECEIPTS=str(capture),
        AFFECTED_REAL_RUSTUP=shutil.which("rustup", path=env["PATH"]),
        PATH=str(shim) + os.pathsep + env["PATH"],
    )
    replay, _ = plan(root, directory, "affected-graph-replay", "--pipeline", "local",
                     "--base", base, environment=replay_env)
    assert replay == selected
    config = tomllib.loads((root / ".config/ci-pins.toml").read_text())
    native_env = dict(env, RUSTUP_TOOLCHAIN=config["stable_toolchain"])
    cargo = subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--locked", "--format-version=1"],
        cwd=root, env=native_env,
    )
    members = json.loads(cargo)["packages"]
    graphs = []
    base_graphs = []
    for file in sorted(capture.glob("*.json.gz")):
        with gzip.open(file, "rt") as stream:
            receipt = json.load(stream)
        checkout = Path(receipt["cwd"])
        if checkout.resolve() == root.resolve():
            graphs.append(receipt["graph"])
        else:
            base_graphs.append((receipt["graph"], checkout))
    native = list(graph_entries(root, entries))
    assert len(graphs) >= len(native) and native, (len(graphs), len(native))
    missing = {}
    expected_counts = {}
    changed_layout = any(Path(path).name == "Cargo.toml" or path == "Cargo.lock" for path in paths)
    remaining_bases = iter(base_graphs)
    for entry, graph in zip(native, graphs[:len(native)], strict=True):
        compared_graph = entry["decision"] != "full" or entry["reason"].startswith((
            "affected native build target:", "target flags would change the build:",
        ))
        previous = next(remaining_bases) if changed_layout and compared_graph else None
        if entry["decision"] == "full":
            continue
        name = entry["configuration"]
        expected = reachable_seeds(graph, paths, root, members)
        if previous:
            base_graph, checkout = previous
            expected.update(graph_delta(graph, base_graph, root, checkout, members))
        expected_counts[name] = len(expected)
        absent = expected.difference(entry["targets"] if "targets" in entry else [])
        if absent:
            missing[name] = sorted(absent)
    assert next(remaining_bases, None) is None, "unexpected base graph"
    return {
        "checked": "independent forward closure and graph delta from raw Cargo graphs",
        "expected_target_counts": expected_counts,
        "missing": missing,
    }


cases = corpus["records"]
assert len(cases) == 20, "qualification requires the full 20-PR corpus"
failures = []
for case in cases:
    directory = output / str(case["pr"])
    directory.mkdir()
    root = Path(mkdtemp(prefix="kithara-affected-corpus-", dir=directory))
    git("worktree", "add", "--quiet", "--detach", str(root), case["head"])
    try:
        assert git("rev-parse", "HEAD", cwd=root).decode().strip() == case["head"]
        names = git(
            "diff", "--merge-base", "--no-renames", "--name-only", "-z",
            case["base"], case["head"], "--", cwd=root,
        )
        assert hashlib.sha256(names).hexdigest() == case["changed_path_receipt_sha256"]
        full, full_wall_seconds = plan(root, directory, "full", "--pipeline", "main")
        selected, planner_wall_seconds = plan(
            root, directory, "affected", "--pipeline", "local", "--base", case["base"]
        )
        assert full["head"] == selected["head"] == case["head"]
        assert selected["base"] == case["base"]
        all_entries = full["entries"]
        changed_entries = selected["entries"]
        assert all_entries and all(entry["decision"] == "full" for entry in all_entries)
        assert [entry["configuration"] for entry in all_entries] == [
            entry["configuration"] for entry in changed_entries
        ]
        for entry in changed_entries:
            if entry["decision"] == "selected":
                assert 0 < len(entry["targets"]) <= entry["full_target_count"], entry
        result = {
            **case,
            "planner_sha": planner_sha,
            "planner_binary_sha256": binary_sha256,
            "full_configurations": len(all_entries),
            "affected_decisions": Counter(entry["decision"] for entry in changed_entries),
            "selected_targets": {
                entry["configuration"]: entry["targets"]
                for entry in changed_entries
                if entry["decision"] == "selected"
            },
            "full_target_counts_for_graph_entries": {
                entry["configuration"]: entry["full_target_count"]
                for entry in changed_entries
                if "full_target_count" in entry
            },
            "full_plan_wall_seconds": full_wall_seconds,
            "affected_plan_wall_seconds": planner_wall_seconds,
            "dependent_closure_cross_check": (
                closure_check(
                    root, directory, selected, names.decode().strip("\0").split("\0"), case["base"]
                )
            ),
        }
        (directory / "result.json").write_text(json.dumps(result, indent=2) + "\n")
        assert not result["dependent_closure_cross_check"]["missing"], result
    except (AssertionError, OSError, subprocess.CalledProcessError, ValueError) as error:
        result = {"pr": case["pr"], "error": str(error)}
        (directory / "error.json").write_text(json.dumps(result, indent=2) + "\n")
        failures.append(case["pr"])
    finally:
        git("worktree", "remove", str(root))
    print(json.dumps(result), flush=True)
if failures:
    raise SystemExit(f"measurement failures for PRs {failures}")
