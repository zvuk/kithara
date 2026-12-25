# Tooling Policy

Use when changing tooling, formatter/lint config, or dep policy.

## Fast Gate & Autofix

`.config/just/lint.just` owns each chain. `style` (`doc_ste`, `doc_size`, `non_english_text`, `comment_hygiene`) has no baseline: one deny fails lint. `just lint fast` runs it (warm < 1 min).

`just lint fix <path>` (repeatable, workspace-relative) fixes named paths and formats them without touching neighbors:

```sh
just lint fix crates/kithara-devtools-style
```

- `just fmt` is whole-tree; hooks/CI run `just lint fast` and `just fmt check`. Scoped format: `just _xtask format --check -- <path>`.
- `just lint fast` / `gate` run `derivable_getter`, `derivable_delegation` only.
- `pure_collect_loop` (idioms/static/full/CI) denies explicit `::std::vec::Vec::push` or `::std::string::String::{push,push_str}` (or `::alloc`), no path type args, <= 1 pure filter.
- Bare `--fix` rejects dirty trees; `just lint fix <path>` sets `--allow-dirty` for named paths. Flags: `--crate`, `--path`; positional for `typos`, `ast-grep`, `similarity`.
- `struct_init_order` sorts all-shorthand literals; `qualified_path_depth` shortens imports/drops unused `use`. Compile after `--fix`.

| Command | Action |
| --- | --- |
| `just lint style\|idioms\|all --fix` | Rewrite and re-run (`declaration_spacing` loops) |
| `just lint arch --fix` | Print plan (`--apply` writes) |
| `just lint ast-grep --fix` | Apply rules with `fix:` |
| `just lint typos\|audit-clippy --fix` | Apply suggestions |
| `just ci audit --autofix` | Full chain before audit |

- `comment_hygiene --fix` converts standalone `//` above items to `///`, deletes other prose `//` (keeps excluded scopes). Prose `//` is deny; docs <= 12 lines; `SAFETY:` <= 4 lines. Oversized `//!` deletes whole; `///` stays report-only.
- `struct_field_order`: field order = drop order; skips unproven reorders.

## Architecture, Audit & Assessment

- `just arch viz`: writes Mermaid, hotspots, complexity to `target/architecture/<revision>/`. Scope: `--crate` / `--module`; `--lod` 0-4 (crates, subsystems, abstractions, boundaries, full graph). `--view`, `--semantic`, `--runtime`, `--scenario`, `--trace`, `--exclude-crate` / `--exclude-module`. Read `manifest.json` first (`truncated`, `static-only`, `runtime-degraded`).
- `just ci audit`: scoped fmt, Clippy, ast-grep, xtask lint, typos, similarity, orphan scan. Broad sweep: `just ci health`.
- `just lint gate`: fast + xtask tests. `just lint full`: scans + `style` + idioms + xtask tests (CI splits `just lint static` and `linux-tooling`).
- `just quality assess`: writes `manifest.json`, `assessment.json`, `assessment.md` in `target/quality-assessment/<revision>/product-standard/` (`--depth deep`, `--profile complete`, `--reuse-existing`). Debt target 0 (threshold 100, LOC-scaled); `refactor` exits 0. See `docs/skills/quality-assessment/SKILL.md`.
- `just lint skills`: offline Tier 1 `skillevaluator validate <dir> --tiers 1 --no-llm` per owned skill (skips vendor `generatedBy`; pinned in `.config/ci-pins.toml`).

## Similarity Analysis

`just lint similarity` runs abstraction analysis + `similarity-rs` -> `target/similarity/<revision>/` (`report.md`, `report.json`, `graph.json`, `manifest.json`, `chains.json`). Config: `.config/similarity.toml`.

- `--gate` (blocking in static/full): flags struct twins with behavior >= `[gate].min_behavior` (no baseline). Excludes exclusive `cfg`, tests, scalar-only structs without dep edges.
- Parallel chains (`chains.json`, skips tests): flags forks with alike chains (`Split`: `if`, `match`, `fallback:<kind>`, `dyn`, `seq`, `via-callee`, `entry`), side >= `min_side_lines`.

## Native Decode Comparisons

- Build: `just perf bench build --bench-mode native-decode --bench-target kithara-integration-tests:native_decode` -> `bench-results/native-decode-*` (`--list` skips decode).
- Run: `--native-preflight declaration.json` or `--native-declaration declaration.json`. Rejects CI, `BENCH_PREFLIGHT`, allocator flags, filters.
- Schema: `crates/kithara-devtools-perf/src/bench/native/declaration.rs`; pin hashes from `head-build.json` (`base-build.json`). WIP builds fail.
- Cases declare role (`optimization`, `regression`, `shipping`, `control`), input hash, PCM truth (LE f32 or s16 / 32768), bounds, `equal_output`. Script: `tests/benches/support/prepare_native_truth.py`; FDK ref: `native_fdk_truth.cpp`.
- v1: seed 20261203, 1 warmup, 15 ABBA + 15 BAAB blocks, 60 procs/arm, 10000 bootstrap draws. Improvement: CPU upper < 1, wall upper <= 1, process <= 1; missing guards fail.
- Seal: `just perf bench native-seal <run-dir> --output <new-dir>` -> SHA-256 of `receipt.json`. Replay: `just perf bench native-report <sealed-dir> --receipt-sha256 <digest>`. Archive before claims; draft CI checks seal/replay only.

## Dependencies, Formatting & CI Projections

- `AGENTS.md` owns workspace-first deps. Tools: `cargo-deny`, `cargo-machete` / `cargo-shear`, `cargo-hack`, `cargo-semver-checks`, `cargo-public-api`, `cargo-geiger` (inventory only).
- Formatting: `just fmt`, `just fmt check`, `just tooling xtask format --only rust|manifest|toml|json|markdown`. Owners: `rustfmt.toml`, `.config/tomlfmt.toml` + `cargo-sort` (`Cargo.toml`), `taplo`, `tidy-json`, `mdfmt` (advisory). `just deps manifest dependency-order` gates manifests.
- `just ci gitlab` derives `.gitlab/ci/catalog.yml` from `.config/xtask.toml` (`--check` flags drift; `KITHARA_ONLY` selects lanes).
- `just ci plan --request <r.json> --policy <p.json> --frontend github|gitlab` (`--write-graph <graph.md>` for admission graph) projects frozen plans without installing workers or publishing bridge results.
