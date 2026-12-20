# Tooling Policy

Use when changing repo tooling, formatter/lint config, or dependency audit policy. Keep `AGENTS.md` short; command details live here.

## Fast Gate

`.config/just/lint.just` owns each chain. `style` (`doc_ste`, `doc_size`, `non_english_text`, `comment_hygiene`) has no baseline: one deny fails the lint lane. `just lint fast` runs it (warm < 1 min). Merges skip hooks, so two branches can push a doc past its budget.

## Autofix

`just lint fix <path>` (workspace-relative, repeatable; rejects empty path) runs existing fixers on those paths, then formats them, leaving neighbors untouched. Later steps still run after diagnostics; exit is non-zero if any step fails:

```sh
just lint fix crates/kithara-devtools-style
```

- `just fmt` is whole-tree only. Hook and CI run `just lint fast` and `just fmt check` (no rewrite, no push).
- Scoped format: Rust/TOML/JSON (`just _xtask format --check -- <path>` read-only). Markdown and Cargo manifests use `just fmt`.
- `just lint fast`/`gate` run `derivable_getter` and `derivable_delegation` only.
- `pure_collect_loop` (`just lint idioms`, `lint static`, `lint full`, CI): denies only explicit `::std::vec::Vec::push(&mut destination, value)` or `::std::string::String::{push,push_str}(&mut destination, value)` (also `::alloc`), no path type args, <= 1 pure filter. `out.push(x)`, short imports, aliases, custom types, trait calls, `extend` stay outside. Restored accumulators, 11 AST checks, 18 ast-grep rules stay Warn.

### Fixer flags and behavior

| Command | Action |
| --- | --- |
| `just lint style --fix`, `just lint idioms --fix`, `just lint all --fix` | Rewrite in place and re-run (style loops for `declaration_spacing`) |
| `just lint arch --fix` | Print plan (`--apply` writes) |
| `just lint ast-grep --fix` | Apply rules declaring `fix:` |
| `just lint typos --fix`, `just lint audit-clippy --fix` | Apply tool suggestions |
| `just ci audit --autofix` | Run full chain before read-only audit |

- All rewriting ratchets support `--fix` across scope (including tests outside baselines); inspect file count and diff.
- Bare `--fix` refuses dirty trees; `just lint fix <path>` sets `--allow-dirty` only for named paths.
- Lint namespaces accept `--crate <name>` or `--path <path>`. `typos`, `ast-grep`, `similarity` take positional paths.
- Fixable checks emit an autofix footnote (Markdown) or `autofix` command (JSON); derive hints do not imply fixers. Skips state reasons.
- `struct_init_order` sorts all-shorthand literals (`clippy::inconsistent_struct_constructor`). `qualified_path_depth` shortens imported paths and drops unused `use`. Compile after `--fix`; re-run to confirm fixpoint.

### Comment hygiene and field order

- `comment_hygiene --fix` turns standalone `//` above items into `///` and deletes other reported prose comments (keeps excluded scopes like `#[cfg(test)]`).
- Prose `//` is deny. Doc prose: <= 12 lines (balanced fences excluded). Whitelisted inline (`SAFETY:`): <= 4 lines.
- Move useful body comments to item docs before `--fix`. Oversized `//!` delete whole; oversized `///` and inline markup stay report-only (keeps `# Errors`).
- `struct_field_order`: field order = drop order; skips unproven reorders (not a forced Drop change).

## Architecture Analysis

`just arch viz` collects the source graph, runs runtime scenarios, and resolves calls with rust-analyzer. Outputs land in `target/architecture/<revision>/` (Mermaid diagram, crate/hotspot pages, complexity report).

- `--crate`/`--module`: scope. `--lod` (`--help` owns flags): 0 crates, 1 subsystems, 2 abstractions, 3 constructors/boundary methods/resources/messages/tasks, 4 full call graph. Crate scope hides Cargo deps and incoming callers; outgoing public calls become external ports.
- `--view` changes projection only; `--semantic`, `--runtime`, `--scenario`, `--trace` control evidence. `[architecture.filters]` plus `--exclude-crate` / `--exclude-module` globs drop packages from selection, diagram, `projection.json`, findings, and counters.
- Read `manifest.json` first (filters, excluded counts, schema-v5 statuses: `truncated`, `static-only`, `runtime-degraded` keep reusable static projections). Runtime overlay in `metrics.json` never moves stable score; ACI is diagnostic only.
- No node budget: hidden methods lift to visible abstractions (`projection.json` keeps evidence); LOD 4 writes index + contour pages. Missing trace never proves dead code; unresolved calls never get guessed targets.

## Full Audit

- `just ci audit`: scoped fmt, Clippy, ast-grep, xtask lint, typos, similarity, orphan-module checks (unscoped orphan scan is latency-capped). Full sweep: `just ci health` (heavy/env-sensitive stages can report SKIP).
- `just lint gate`: fast chain + xtask self-tests (excluded from `fast` hook so repo env does not leak into temp-repo tests).
- `just lint full`: quality scans, `style`, all idiom checks, xtask tests. CI splits scans (`just lint static` in `linux-lint`) and tests (`linux-tooling`).
- Audit and health share one canonical argv source; `kithara-devtools` unit tests check xtask command shapes.

## Decision-Oriented Assessment

`just quality assess` writes `manifest.json`, `assessment.json`, `assessment.md` in `target/quality-assessment/<revision>/product-standard/`.

- `--depth deep` (health, dep, API, security), `--profile complete` (adds what `product` excludes: integration tests, test/tooling crates, xtask, devtools), `--reuse-existing` (federate compatible artifacts).
- Unversioned global reports need fresh stage updates, else status is `partial`. `refactor` verdict is advisory (exits 0).
- Baselines are debt (target 0; workspace refactor threshold 100; smaller scopes scale by LOC).
- Synthesis/deep rules: `docs/skills/quality-assessment/SKILL.md`.
- `just lint skills`: offline Tier 1 `skillevaluator validate <dir> --tiers 1 --no-llm` per Kithara skill dir (skips vendor `generatedBy`), pinned in `.config/ci-pins.toml`.

## Similarity Analysis

`just lint similarity` runs native abstraction analysis + `similarity-rs` (append crate `src/` paths to focus). Outputs: `target/similarity/<revision>/`.

- `report.md` (crate-pair graph), `report.json` / `graph.json` (unaggregated evidence), `manifest.json` (profile, scan size, candidate count, cache use).
- `.config/similarity.toml`: exclusions, type dictionaries (similarity, substitution safety, direction, caveats).
- `just lint similarity --gate` (blocking in `lint static`/`lint full`): flags struct twins with behavior >= `[gate].min_behavior` (no baseline; fold into one generic). Excludes exclusive `cfg`, tests, and all-scalar structs without a dep edge.
- Audit/advisory scan production only; strict adds tests and `#[cfg(test)]`. Non-gate scores are diagnostic only (not equivalence proof).
- Parallel chains (`chains.json`, `## Parallel chains` in `report.md`) skip tests in every profile. Forks where two sides walk alike chains (`Split`: `if`, `match`, `fallback:<kind>`, `dyn`, `seq`, `via-callee`, `entry`). Side >= `min_side_lines`; calls resolve by types/imports, never name alone. Coverage lists unreachable private functions (`macro_rules!`). `[chains]` in `.config/similarity.toml` overrides defaults.

## Native Decode Comparisons

- Build (compile-only): `just perf bench build --bench-mode native-decode --bench-target kithara-integration-tests:native_decode` -> `bench-results/native-decode-*` (identities, deps, units, inventory). `--list` skips decoding.
- Run: `--native-preflight declaration.json` (untimed admission) or `--native-declaration declaration.json` (measured). Rejects CI/dispatch, `BENCH_PREFLIGHT`, allocator selection, filters. Metabench stays unchanged.
- Schema: `crates/kithara-devtools-perf/src/bench/native/declaration.rs`. Copy identity from `head-build.json` (`base-build.json`); pin source, exe, compiler, profile, features, lockfile, inventory hashes. WIP builds (null source) fail; commits stay clean.
- Case fields: role (`optimization`, `regression`, `shipping`, `control`), requiredness, input hash, independent per-arm PCM truth/hash/origin, rate/channels/frames, native precisions, error bounds, `equal_output`. Truth: LE f32 or s16 / 32768. AAC needs independent decoder + trim policy. Same-f32 controls need byte identity when `equal_output` is set.
- `tests/benches/support/prepare_native_truth.py` builds WAV/AAC and FFmpeg PCM. FDK ref compiles `native_fdk_truth.cpp` against pinned SDK (own delay trim, s16-to-f32; not Symphonia/FFmpeg float truth).
- Preload/pool precede Open-to-EOF; open/drain inside. PCM capture only in untimed admission; hash/drop follow phase. `measure-child` reaps all children (CPU/wall, macOS memory); missing outputs/observations cannot become zero-cost. Apple/Yuby availability explicit (no downloads/replacements). Direct codec companions are diagnostic.
- v1: seed 20261203, 1 warmup/arm, 15 ABBA + 15 BAAB blocks, 60 processes/arm, 10000 circular block-bootstrap draws, all L1/L3/L5 bounds. Keep all started runs. Unrounded zero-margin: improvement = CPU upper <1, wall upper <=1, full-process CPU/wall <=1; shipping/regression = <=1; controls = attribution/correctness. Owner guard receipts bind source/input hashes (first-ready, held-input, seek/cancel, resource, completion). Missing guards, work, shipping rows, or observations fail.
- Seal: `just perf bench native-seal <run-directory> --output <new-directory>` -> SHA-256 of `receipt.json` (save outside bundle). Refuses existing dest, symlinks, changed material; SDKs stay references.
- Replay: `just perf bench native-report <sealed-directory> --receipt-sha256 <digest>` checks file set/hashes and reproduces unrounded decision from records (no compile/run/orig paths). Separates phase, process, open/TTFA, memory, order estimates. Untimed `Control` is not cost acceptance.
- Shared-host load allowed (quiet macOS not required). `deep:bench`/`deep:bench-macos` (`bench ci`, 30-day `bench-results/`) reject native timing; draft CI checks seal/replay only. Archive bundle + digest permanently before claims.

## Dependency Policy

`AGENTS.md` owns workspace-first: use `{ workspace = true }`, check heavy-crate cost, justify new deps in task/plan/PR.

- `cargo-deny`: licenses, bans, advisories, sources.
- `cargo-machete` / `cargo-shear`: unused, misplaced, unlinked (new findings = boundary debt; ignore with documented metadata only).
- `cargo-hack` (powerset), `cargo-semver-checks` (release API), `cargo-public-api` (manual single-package diff), `cargo-geiger` (unsafe inventory, not verdict).
- Add Dylint/Semgrep only when ast-grep and xtask cannot express a rule cleanly.

## Formatting Ownership

`just fmt` (harness), `just fmt check` (gate), `just tooling xtask format --only rust|manifest|toml|json|markdown` (scoped). Owners: `rustfmt.toml` (`.rs`), `.config/tomlfmt.toml` + `cargo-sort` (`Cargo.toml` write), `taplo` (other TOML), `tidy-json` (JSON/JSONC), `mdfmt` (Markdown, advisory). `just deps manifest dependency-order` gates manifests (`kithara`/`kithara-*` above external, sorted); keep `cargo sort --check` out of gates. Update this doc and `.config/just/fmt.just` before adding a second formatter.

## Native CI projections

- `just ci gitlab` derives `.gitlab/ci/catalog.yml` from `.config/xtask.toml` (`just ci gitlab --check` detects drift). Native jobs keep checkout, commands, artifacts, reporting. Web/API uses `KITHARA_ONLY` (`all` or lane names); unavailable lanes stay in `gitlab.unavailable`. No publication/signing.
- `just ci plan --request <request.json> --policy <policy.json> --frontend github|gitlab`: projects frozen plan to admission, matrices, GitLab vars. Orchestrator supplies matching snapshots. Hosted gates resolve first; bootstrap reads resolver output only. Adapters never install workers, activate hosts, or publish bridge results.
- Add `--write-graph <graph.md>` for the readable admission graph. Verified GitHub plans add it to the job summary; GitLab exposes it as an artifact. It shows dependencies, delegation, unused definitions and frozen pools. It does not prove execution. A blocked plan fails before graph publication.
