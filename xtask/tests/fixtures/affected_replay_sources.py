from functools import cache
from pathlib import Path
import json
import re


def target_identity(unit, metadata):
    package = metadata[unit["pkg_id"]]
    target = unit["target"]
    return f'{package}::{target["kind"][0]}::{target["name"]}'


@cache
def source_text(path):
    return path.read_text() if path.is_file() else ""


@cache
def declares_module(source, changed):
    changed = changed.resolve()
    pending = [(source.resolve(), source.resolve().parent)]
    visited = set()
    tokens = (
        r'//[^\n]*|/\*[\s\S]*?\*/|r(?P<hashes>#{0,255})"[\s\S]*?"(?P=hashes)'
        r'|"(?:\\.|[^"\\])*"|\'(?:\\(?:u\{[0-9a-fA-F_]+\}|.)|[^\'\\])\''
        r'|(?P<attributes>(?:#\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?'
        r'\bmod\s+(?:r#)?(?P<name>\w+)\s*(?P<kind>[;{])|(?P<brace>[{}])'
    )
    while pending:
        source, module_dir = pending.pop()
        source, module_dir = source.resolve(), module_dir.resolve()
        if source == changed:
            return True
        if (source, module_dir) in visited:
            continue
        visited.add((source, module_dir))
        path_dir = source.parent
        scopes = []
        for token in re.finditer(tokens, source_text(source)):
            if token["name"] is not None:
                path = re.search(r'#\[\s*path\s*=\s*("(?:\\.|[^"\\])*")\s*\]', token["attributes"])
                explicit = path_dir / json.loads(path[1]) if path else None
                conventional = module_dir / token["name"]
                if token["kind"] == "{":
                    scopes.append((module_dir, path_dir))
                    module_dir = explicit if explicit is not None else conventional
                    path_dir = module_dir
                elif explicit is not None:
                    pending.append((explicit, explicit.parent))
                else:
                    pending.extend([
                        (conventional.with_suffix(".rs"), conventional),
                        (conventional / "mod.rs", conventional),
                    ])
            elif token["brace"] == "{":
                scopes.append((module_dir, path_dir))
            elif token["brace"] == "}" and scopes:
                module_dir, path_dir = scopes.pop()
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
