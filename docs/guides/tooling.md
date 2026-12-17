# Tooling Policy

Use this when touching repo tooling, formatter/lint config, or dependency audit
policy. Keep `AGENTS.md` short; put command details here.

## Fast Gate

`.config/just/lint.just` owns what each chain runs. The fact the recipe cannot
tell you: `style` carries no baseline, so one deny is a new violation and
the lint lane goes red. `just lint fast` runs it, so the commit gate refuses
what CI would; a warm run costs under a minute. A merge takes no hook, so a
document near its budget still crosses it when two branches each add a line.

## Autofix

`just lint fix <path>` is the one local command for humans and agents. The
path is workspace-relative and may be repeated. Without one, the command
refuses instead of rewriting the workspace. It runs the fixers that already
exist on those paths, then formats those same paths, and leaves the diff to
inspect. A neighbor that was not named stays untouched. `just fmt` is still
the whole-tree formatter and is not the last step of this command. A step
that still reports diagnostics does not skip the later fixers or formatting.
The command exits non-zero after that full sequence when any step did:

```
just lint fix crates/kithara-devtools-style
```

`just fmt` stays whole-tree formatting only. The commit hook and CI run
`just lint fast` and `just fmt check`. They do not rewrite the tree and they
do not push. `just lint fast` and `just lint gate` run `derivable_getter` and
`derivable_delegation` only. `pure_collect_loop` runs in `just lint idioms`,
which `just lint static` and `just lint full` include, and which the CI lint
lane runs. Its Deny boundary is the explicit absolute function call
`::std::vec::Vec::push(&mut destination, value)` or
`::std::string::String::{push,push_str}(&mut destination, value)` (also `::alloc`).
Only these spellings, without path type arguments, match. The single-call body
may have one pure filter condition. Method syntax such as
`out.push(x)`, imported short names, aliases, custom types, trait calls and
`extend` are outside this AST proof. Receiver types and method bodies are never
used as call-target evidence. The restored accumulator checks keep reporting
those imperative method-call shapes at Warn; all 11 restored AST checks and
18 restored ast-grep rules retain their original warning severity.
A scoped format pass rewrites Rust, TOML, and JSON under the
named path. `just _xtask format --check -- <path>` checks that path and does
not write it. The pass does not rewrite Markdown or Cargo manifests; those
stay on `just fmt`.

Every ratchet that can rewrite code does so under `--fix`. Prefer it to editing by
hand: it applies the check's own rule mechanically, and the diff is the review. It
rewrites the whole scope you give it, including the test code the report leaves out
of the production baseline, so the diff is wider than the report - hence the file
count printed ahead of it.

- `just lint style --fix`, `just lint idioms --fix`, and `just lint all --fix`
  rewrite in place, then re-run the checks so the printed report is what remains.
  The style fixers run as a chain repeated until none of them writes, so a
  reorder never leaves touching items for `declaration_spacing` to report.
- `just lint arch --fix` only prints the plan; add `--apply` to write.
- `just lint ast-grep --fix` applies the rules declaring a `fix:` block; the rest
  stay reporting-only. `just lint typos --fix` and `just lint audit-clippy --fix`
  apply their own tools' machine-applicable suggestions.
- `just ci audit --autofix` runs the whole chain before the read-only audit.

Warnings and errors include an autofix footnote when a check exposes an
automatic rewrite. Use that command as the source of fix availability; a
recommendation to use a derive does not itself mean a fixer exists. Ratchet
Markdown reports retain the footnote, and JSON findings carry the optional
`autofix` command. Read-only checks have no repair footnote.

A fixer can conservatively skip an unsupported occurrence and report its reason.
Apply the supported fixes first, review the diff, then inspect the remaining
findings and skips before assigning manual work. Native tool footnotes follow
their replacement or machine-applicability information.

A bare `--fix` refuses to run on a dirty tree. `just lint fix <path>` passes
`--allow-dirty` only with that path, so a dirty tree can still fix the files
you named. It does not take an empty path and rewrite every warn-level fixer
in the workspace. Review the diff before staging. The three lint
namespaces scope with `--crate <name>` or `--path <path>`, which takes a directory
or a single file; `typos`, `ast-grep`, and `similarity` take their paths
positionally.

A rewrite answers to the clippy gate as well as to its own rule.
`struct_init_order` reads an all-shorthand literal in the order its type
declares, which is what `clippy::inconsistent_struct_constructor` demands;
`qualified_path_depth` shortens every path its import names and drops the `use`
that import leaves naming nothing. Compile after a `--fix` all the same: a
second lint pass calls its own output a fixpoint.

`comment_hygiene --fix` enforces that a comment survives only as documentation.
A standalone `//` block directly above an item becomes that item's `///`: it
already documents the item and only the marker was missing. Every other prose
comment the report names is deleted whole; comments the report excludes, such as
`#[cfg(test)]` code, keep theirs. A prose `//` is a deny. Doc prose may run
a dozen lines; a balanced fenced example does not count, and a longer prose
block is a deny. A whitelisted inline block, including `SAFETY:`, may run 4
lines.

A comment inside a function body has no mechanical destination: being the only
comment there does not make it the function's documentation - far more often it
annotates the first statement of a long body, and a hoist would publish a wrong
contract. Carrying a reason worth keeping into the owning item's doc is therefore
a judgment made before the fix runs, not by it. Oversized `//!` file and module
headers do have an autofix: delete the whole block. Keeping a truncated prefix
would still leave prose junk, and inventing a shorter contract is a judgment
pass. Oversized outer `///` and whitelisted inline markup stay report-only —
wiping an item doc would drop `# Errors` sections that clippy still requires.
`struct_field_order` stays on. Field order is drop order, and the fixer
refuses a reorder when the safety owner cannot prove the relative drop order
is unchanged. The diagnostic is the report; it is not a forced Drop change.

## Architecture Analysis

`just arch viz` collects the workspace source graph, runs the configured runtime
scenarios, resolves selected calls through rust-analyzer, and writes the Mermaid
diagram, linked crate and hotspot pages, and a complexity report below
`target/architecture/<revision>/`.

Scope and detail are independent: `--crate` and `--module` choose what, `--lod`
chooses how deep. `--help` owns the flags but not what the levels hold - 0 crates,
1 subsystems, 2 abstractions, 3 constructors, boundary methods, resources,
messages, and tasks, 4 the complete focused call graph. A crate scope hides Cargo
dependencies and incoming callers, keeping concrete outgoing public interactions as
compact external ports. `--view` changes the projection alone; `--semantic`,
`--runtime`, `--scenario`, and `--trace` control evidence collection.
`[architecture.filters]` holds the project-default exclusions and the
`--exclude-crate` / `--exclude-module` globs add to them; an excluded package may
still emit evidence, but it enters neither semantic selection, the diagram,
`projection.json`, findings, nor the counters.

Read `manifest.json` before citing a result as evidence. It records the effective
filters and excluded counts, and every schema-v5 status preserves a reusable static
projection: `truncated` names an evidence-collection limit and never node removal,
`static-only` has no semantic overlay, `runtime-degraded` a degraded observation.
Runtime evidence is an overlay on the profiles in `metrics.json` and cannot move
the stable score; the ACI is diagnostic, not a CI budget. There is no diagram node
budget - a hidden method is lifted to its visible abstraction with its evidence
retained in `projection.json`, and LOD 4 writes an index plus linked contour pages
rather than dropping nodes. Trace absence never proves a path dead, and an
unresolved call is never assigned a guessed target.

## Full Audit

`just ci audit` runs scoped fmt, Clippy, ast-grep, xtask lint, typos, similarity,
and orphan-module checks; unscoped, its orphan stage is latency-capped and the full
workspace sweep belongs to `just ci health`, whose heavy or environment-sensitive
stages may report SKIP. `just lint gate`, which a review runs, is the fast chain
plus the xtask self-tests; those read the live package graph and lane
configuration, so they answer a diff. They stay out of `fast`, which a git hook
runs: the hook hands its own repository down the environment, and a test driving
a temporary one inherits it. `just lint full` adds the quality scans, `style`,
and every idiom check, then the xtask tooling tests. CI runs the scan half as
`just lint static` in `linux-lint` and the tests once in `linux-tooling`, so a
test failure cannot hide a scan result and the suite is not built twice. Audit
and health consume one canonical argv source for their shared stages, and each
xtask command shape is validated in the `kithara-devtools` unit tests.

## Decision-Oriented Assessment

`just quality assess` rebuilds the standard product evidence and writes
`manifest.json`, `assessment.json`, and `assessment.md` below
`target/quality-assessment/<revision>/product-standard/`.

- Standard runs its stages independently; full health and the dependency, API, and
  security sweeps belong to `--depth deep`. `--profile complete` adds what
  `product` excludes by project default: integration tests, test and tooling
  crates, xtask, and devtools. `--reuse-existing` skips every refresh and federates
  only compatible existing artifacts.
- A global unversioned report is not reusable evidence merely because the file
  exists: a fresh stage must create or update its declared artifacts, or the
  assessment is `partial` - a required stage is broken, and the preserved logs are
  evidence of the gap, not a result. A `refactor` verdict is advisory and still
  exits successfully.
- Baseline entries are debt. The target is zero, the workspace refactor threshold
  is 100, and smaller scopes use the LOC-proportional threshold recorded in the
  report.
- `docs/skills/quality-assessment/SKILL.md` owns source-aware synthesis and
  deep-report behavior.
- `just lint skills` runs deterministic offline Tier 1 `skillevaluator validate <dir> --tiers 1 --no-llm`
  per Kithara-owned skill directory (excluding vendor `generatedBy` skills) using
  the compatible scanner versions pinned in `.config/ci-pins.toml`.

## Similarity Analysis

`just lint similarity` combines native abstraction analysis with the
`similarity-rs` function-copy scan in one run; append crate `src/` paths to focus
it. Native artifacts live under `target/similarity/<revision>/`.

- Start with `report.md`, whose graph aggregates candidates by crate pair;
  `report.json` and `graph.json` retain the unaggregated evidence, and
  `manifest.json` records the profile, scan size, candidate count, and cache use.
- `.config/similarity.toml` owns the project exclusions and the optional type
  dictionaries that give a pair its similarity, substitution safety, direction, and
  caveats.
- `just lint similarity --gate` is the one blocking slice, run by `lint static`
  (and therefore `lint full`):
  struct pairs the analysis would merge with behavior at or above
  `[gate].min_behavior`. It has no baseline, so a twin is fixed by folding it into
  one generic type. Pairs never compiled together (exclusive `cfg`), test code, and
  all-scalar structs in crates with no dependency edge between them are not twins.
- Audit and advisory analyze production source; strict also includes test paths and
  `#[cfg(test)]` items. Outside the gate the analysis is diagnostic: it alters no CI threshold or
  latency budget, and a high score is a refactoring candidate, never proof of
  behavioral equivalence.

The same run writes parallel execution chains to `chains.json` and the
`## Parallel chains` section of `report.md`, skipping test code in every profile.

- A chain is a fork whose two sides walk alike chains of the workspace's own
  functions; a side is what its root alone calls into, plus an arm's own code.
  `Split` names the fork: a decision kind such as `if` or `match`,
  `fallback:<kind>` when one side runs on the other's failure, `dyn` for the
  impls of one trait method, `seq` or `via-callee` under a common caller, and
  `entry` when there is none.
- Only sides of at least `min_side_lines` lines are listed. A call resolves
  from source types and imports, never by name alone, so a call the resolver
  cannot place links nowhere. Coverage names the private functions no resolved
  call reaches, such as those called through `macro_rules!`; no chain passes
  through them.
- The thresholds are code defaults; a `[chains]` table in
  `.config/similarity.toml` overrides them by field name.

## Native Decode Comparisons

`just perf bench build --bench-mode native-decode --bench-target kithara-integration-tests:native_decode` compiles the Cargo-owned companion and
retains build identities, resolved dependencies, compiled units and workload
inventory below the printed `bench-results/native-decode-*` directory. This is
compile-only: `--list` inventories capabilities without decoding media.

`just perf bench run --bench-mode native-decode --bench-target kithara-integration-tests:native_decode --native-preflight declaration.json`
performs separate untimed admission. It never runs the measured campaign.
`--native-declaration declaration.json` selects the measured protocol instead.
Native CI/dispatch, ordinary `BENCH_PREFLIGHT`, allocator selection and filters
are rejected for this mode; ordinary Metabench timing/allocation stays unchanged.

The strict declaration schema is owned by
`crates/kithara-devtools-perf/src/bench/native/declaration.rs`. Copy each build
identity from the retained `head-build.json` (and `base-build.json` when selected).
Pin source, executable, compiler, profile, manifest features, lockfile and
inventory hashes. WIP builds have a null source identity and cannot be admitted;
source commits must stay clean and unchanged through compilation. Each case declares its
role (`optimization`, `regression`, `shipping`, `control`), requiredness, encoded
input hash, independent per-arm raw PCM truth/hash/origin, rate/channels/full useful
frames, native precisions, normalization error bounds and equal-output intent.
Truth is interleaved little-endian f32 or signed s16 normalized by 32768. AAC
truth must come from an independent decoder with its presentation/trim policy
recorded; a capture of the arm under test is not independent truth. Same-f32
controls additionally require byte identity when `equal_output` is declared.
`tests/benches/support/prepare_native_truth.py` prepares legal authored WAV/AAC
and FFmpeg PCM. Its explicit FDK reference argument comes from compiling
`native_fdk_truth.cpp` against the pinned published SDK. The native FDK truth
retains its own output-delay trim and s16-to-f32 normalization; it is not the
published Symphonia/FFmpeg float truth and implies no equal-fidelity claim.

Preload and pool setup precede Open-to-EOF snapshots; open/drain are inside;
PCM capture runs only in untimed admission, hash and decoder drop follow the
phase; measured invocations never capture/hash. Every child still finishes and is
reaped by the existing `measure-child`, which retains distinct full-process
CPU/wall and available macOS memory observations. Missing frames, EOF, output,
teardown or observations cannot become a zero-cost result. Apple and external
Yuby availability is explicit in the inventory; unavailable SDKs are never
downloaded or replaced. Direct published codec companions are diagnostic.

Version 1 freezes seed 20261203, one warmup per arm, 15 ABBA plus 15 BAAB blocks,
60 measured processes per arm, 10000 circular block-bootstrap draws and all
L1/L3/L5 bounds. All started attempts are retained. Classification uses unrounded
zero-margin bounds: improvement requires CPU upper <1, wall upper <=1 and
full-process CPU/wall upper <=1 under every setting. Shipping/regression requires
no-worse bounds <=1; controls require attribution/correctness, not a speed win.
Frozen owner guard receipts bind their source/input hashes and preserve existing
first-ready, held-input, seek/cancel, resource and completion bounds. Missing
guards, work, shipping rows or observations remain nonpassing. This provider
does not itself establish competitive shipping or whole-product acceptance.

`just perf bench native-seal <run-directory> --output <new-directory>` snapshots
the retained run, declared input/PCM/guard materials and original build evidence.
It prints the SHA-256 of `receipt.json`. Preserve that digest outside the bundle;
sealing refuses an existing destination, symlinks and changed declared material.
External SDK identities remain explicit references; their binaries are not copied
or licensed by this operation.

`just perf bench native-report <sealed-directory> --receipt-sha256 <digest>`
checks the exact file set and hashes, reconstructs the frozen work/order and
reproduces the unrounded decision from the retained process records. It never
compiles or executes a decoder and needs no original input/build paths. The JSON
keeps phase, process, open/TTFA, OS memory and order-specific estimates separate.
Order-specific points do not replace the required L1/L3/L5 bounds. Invalid,
incomplete, unavailable and unsafe results stay nonpassing; an untimed `Control`
is admission evidence, not cost acceptance.

The qualification protocol permits shared-host load and conditional paired
intervals; quiet macOS is not an admission prerequisite. Preserve host observations
and do not stop unrelated work. Existing `deep:bench` and `deep:bench-macos` use
`bench ci`, with `bench-results/` artifacts retained for 30 days. They do not admit
native timing: `native-decode` still rejects CI/dispatch. Draft CI can validate
the sealing/replay controls and replay an already retained bundle without adding
a CI timing gate. Actual native campaigns still require source/input-bound owner
guards, admitted artifacts/SDKs and the full frozen matrix. Artifact expiry is
not permanent custody; preserve the bundle and its digest through the accepted
evidence facility before a competitive acceptance claim.

## Dependency Policy

`AGENTS.md` owns the workspace-first rule. Beyond it: a crate reaches a version
with `{ workspace = true }` and never spells one out itself, a heavy crate taken
for a small utility has its cost checked first, and a new dependency is justified
in the task, plan, or PR description.

Tools: `cargo-deny` (licenses, bans, advisories, sources); `cargo-machete` and
`cargo-shear` (unused, misplaced, unlinked dependencies - new findings are boundary
debt, ignored only with documented metadata); `cargo-hack` (feature powerset);
`cargo-semver-checks` (release-facing API); `cargo-public-api` (manual surface
diff, one package at a time); `cargo-geiger` (unsafe inventory - audit evidence,
not a verdict). Add Dylint or Semgrep only for rule classes ast-grep and xtask
cannot express cleanly; never a second custom-rule stack for existing rules.

## Formatting Ownership

`just fmt` is the harness and `just fmt check` its gate;
`just tooling xtask format --only rust|manifest|toml|json|markdown` is for scoped
formatter work alone. Owners: `rustfmt.toml` for `.rs`, `.config/tomlfmt.toml` plus
`cargo-sort` for the mechanical `Cargo.toml` write pass, `taplo` for other TOML,
`tidy-json` for JSON/JSONC, `mdfmt` for Markdown - advisory until the historical
Markdown tree is cleaned up.

`just deps manifest dependency-order` owns the manifest gate: internal `kithara`
and `kithara-*` dependencies above external crates, each group sorted by key.
`cargo sort --check` must stay out of gates; it conflicts with that policy after
the post-pass. A file class gets a second formatter only when the owner changes
here and in `.config/just/fmt.just`.

## Native CI projections

`just ci gitlab` derives `.gitlab/ci/catalog.yml` from `.config/xtask.toml`;
`just ci gitlab --check` checks drift. Native job bodies retain checkout,
commands, artifacts and reporting. GitLab web/API requests use `KITHARA_ONLY`
with `all` or space-separated validation lane names; unavailable lanes remain
declared in `gitlab.unavailable`. Publication and signing are outside this scope.

`just ci plan --request <request.json> --policy <policy.json> --frontend github|gitlab`
projects the frozen shared plan into native admission, matrices and GitLab
variables. The orchestration owner supplies matching request, policy and generation
snapshots. Hosted gates resolve the request and policy before accepting a supplied
projection; the bootstrap gate reads only that resolver output. These adapters do not install workers, activate hosts or publish bridge
results; native execution and measurement still require qualification.
