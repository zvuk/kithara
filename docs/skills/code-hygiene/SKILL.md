---
name: code-hygiene
description: Use when auditing diffs for Kithara code hygiene — strip noise comments, enforce ASCII English, and narrow visibility.
metadata:
  author: kithara-team
  version: "1.0.0"
  tags:
    - kithara
    - hygiene
    - style
    - review
---

# Code Hygiene

Enforce Kithara's diff-scoped hygiene standards: remove narration comments, preserve concise public API contracts, enforce ASCII/English sources, narrow visibility to `pub(crate)`, and preserve crate boundaries.

## Purpose

Use this skill before committing or after generating Rust code when asked to check code hygiene, scrub redundant comments, validate doc comments, or fix style issues in the current diff.

Do not audit unchanged legacy files across the whole workspace or alter lint baselines.

## Prerequisites

- Git checkout with either uncommitted changes or a branch fork point from `main`.
- `just` and workspace linters available (`just lint style`, `just lint typos`, `just lint ast-grep`).

## Instructions

### 1. Select the diff scope

- Uncommitted edits: inspect `git diff` and `git diff --cached`.
- Committed branch: inspect `git diff "$(git merge-base HEAD main)..HEAD"`.
- Inspect **added/modified `+` lines** and immediate context only; ignore generated `Cargo.lock` and `kithara-workspace-hack`.

### 2. Apply hygiene rules

1. **Inline `//` comments**: In production Rust code, `comment_hygiene` reserves inline `//` strictly for machine markup (`SAFETY:`, `ast-grep-ignore:`, `xtask-lint-ignore:`). Delete narration (`// i += 1`), block captions (`// mock fetcher`), and divider banners (`// --- setup ---`), extracting clear helper functions instead; move any non-obvious *why* invariant into the owning item's `///` doc comment, clearer code shape, or a test (tests and fixtures are excluded by `comment_hygiene`).
1. **Process/history markers**: Delete `TODO`/`FIXME`/`HACK`/`XXX`, phase markers (`stage 2`), commit hashes in prose, and `"for now"`/`"later"` notes.
1. **Doc comments (`///` / `//!`)**: Keep concise 1-3 line API contracts on `pub` items (never delete public API docs to zero); remove doc comments on `#[test]` functions and trivial private helpers. Move long architecture invariants to wiki/guides rather than inline prose.
1. **ASCII & English only**: Replace non-ASCII arrows, dashes, curly quotes, box-drawing diagrams, and non-English text in code/comments/doc/string literals with ASCII English.
1. **ASCII-art removal**: Replace box diagrams in `///` / `//!` with crisp prose and signatures.
1. **Minimum visibility (`unreachable_pub`)**: Prefer `pub(crate)` unless exported across crates or required by traits/FFI; add `#[non_exhaustive]` on cross-crate public types.
1. **Platform gates**: Flag platform `#[cfg(...)]` (`target_arch`, `target_os`, `target_vendor`, `target_family`, `unix`, `windows`) repeated on individual `use`, `const`, `fn`, `impl`, sibling `mod` lines, or tests, and stacked `#[cfg(test)]` plus `#[cfg(...)]` attributes. Gate one `mod tests` with a single line (`#[cfg(all(test, ...))]` when platform-only) and put native-only tests in one inner `mod native`. Group small helpers in one crate-level or inline `platform` module; do not add per-target files for one or two small helpers (`docs/guides/rust-shape.md`).
1. **Layer boundaries & naming**: Keep platform/surface specifics and shared media types in their canonical owning crates per `AGENTS.md`; avoid links to wiki/docs inside Rust source comments; avoid cryptic abbreviations.

### 3. Run scoped checks and separate fixes

```bash
just lint style --check comment_hygiene --path <path>
just lint typos <path>
just lint ast-grep <path>
```

- Classify findings into **Mechanical** (ASCII fixes, narration/banner comments, status markers -> ask confirmation or run `--fix` on a clean tree) vs **Judgment** (bloated docs, visibility narrowing, boundary leaks, identifier renames -> report without silent edits).
- Never silence findings with `#[allow(...)]` or `baseline.toml` (`AGENTS.md`).

### 4. Verify after approved edits

```bash
just lint fast
```

`just lint fast` already covers formatting, Clippy, ast-grep, typos, arch, and style. Run targeted or acceptance tests (`just test ...`) only when behavior or visibility changed; run `just lint gate` or `just lint full` before handing off major refactors.

## Examples

- **Should trigger -- diff cleanup before PR**:
  User: *"Check code hygiene on my branch diff."*
  Action: Extract `+` lines vs `merge-base`, run scoped `just lint style --check comment_hygiene --path ...`, report:

```text
Code hygiene: 3 findings in 2 files (base: main)
Mechanical:
  ASCII         crates/kithara-stream/src/info.rs:117  arrow -> '->'
  Block label   crates/kithara-hls/src/loader.rs:91   '// setup mock' -> helper/remove
For decision:
  Visibility    crates/kithara-net/src/port.rs:72     pub -> pub(crate)
```

- **Should NOT trigger -- architectural debt deep report**:
  *"Run a full crate quality assessment"* -> use `quality-assessment`.

## Limitations

- Does not auto-rewrite whole untouched files or guess semantic design intent behind long public docblocks.
- `just lint style --fix` refuses to run on dirty trees unless committed first (avoid `--allow-dirty` to keep diffs reviewable).

## Troubleshooting

- **`--fix` refuses due to dirty working tree**: Commit work-in-progress first (or inspect manually via diff) so `--fix` produces an isolated, reviewable patch.
- **Dangling imports or unused crate errors after deleting commented/dead code**: Run `just lint fast` to catch unused `use` items immediately.
- **Temptation to suppress Clippy/style warnings**: Fix the underlying code rather than adding `baseline.toml` entries or `#[allow(...)]` (`AGENTS.md` and `docs/guides/lint-policy.md`).
