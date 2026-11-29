<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-test-unify

Internal feature-unification anchor crate for workspace product test lanes. Not published and never depended on by production or FFI targets. It keeps shared third-party dependencies compiled once across sibling test invocations without widening `kithara-workspace-hack` into device or desktop UI graphs.

## Usage

Product test lanes pass `-p kithara-test-unify` alongside their selected test packages via `.config/xtask.toml`. Because the library disables test and doctest targets and Cargo prunes unreachable dependencies from the unit graph, unrelated dependencies are never compiled unless a selected package reaches them.
