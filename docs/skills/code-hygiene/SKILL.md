---
name: code-hygiene
description: Use when auditing diffs for Kithara code hygiene - strip noise comments, enforce ASCII English, check ASD-STE100 docs, and narrow visibility.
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

Check diff-scoped hygiene in Kithara: remove noise comments, keep API docs
short, enforce ASCII English and ASD-STE100, narrow visibility, and keep layer
boundaries.

## Purpose

Use before commits or after editing Rust code. Never scan untouched legacy
files or edit lint baselines.

## Prerequisites

- Git checkout with uncommitted edits or a branch forked from `main`.
- `just` and linters (`just lint style`, `just lint typos`, `just lint ast-grep`).

## Instructions

### 1. Select diff scope

- Uncommitted edits: `git diff` and `git diff --cached`.
- Branch: `git diff "$(git merge-base HEAD main)..HEAD"`.
- Review **added/modified `+` lines** only; ignore `Cargo.lock` and
  `kithara-workspace-hack`.

### 2. Apply hygiene rules

1. **Inline `//`**: keep only machine markup (`SAFETY:`, `ast-grep-ignore:`,
  `xtask-lint-ignore:`); delete narration, labels, banners.
1. **Markers**: delete `TODO`, `FIXME`, `HACK`, `XXX`, phase notes, commit
  hashes, and "for now" notes.
1. **Doc comments**: keep 1-3 line contracts on `pub` items; drop docs on
  `#[test]` and trivial private helpers.
1. **Writing style**: apply `docs/guides/writing-style.md` across changed text
  and comments (ASD-STE100, IEEE 830 contracts, concise text).
1. **ASCII English**: replace non-ASCII arrows, dashes, quotes, box-art, and
  non-English text with plain ASCII English.
1. **Visibility**: use `pub(crate)` unless exported or required by traits or
  FFI; add `#[non_exhaustive]` on cross-crate public types.
1. **Platform gates**: gate once per module or one `mod tests`; never stack
  `#[cfg(test)]` with platform `#[cfg(...)]` (`docs/guides/rust-shape.md`).
1. **Boundaries**: keep platform and media types in canonical owners
  (`AGENTS.md`); no wiki or repo-doc links in Rust comments.

### 3. Run scoped checks and sort fixes

```bash
just lint fix <path>
just lint style --path <path>
just lint typos <path>
just lint ast-grep <path>
```

- Run `just lint fix <path>` first to strip excess prose comments and apply
  mechanical fixes, then review `git diff`.
- Sort remaining findings into **Mechanical** and **Judgment** (report without
  silent edits).
- Never silence findings with `#[allow(...)]` or `baseline.toml`.

### 4. Check after approved edits

```bash
just lint fast
```

Run `just test ...` only when behavior or visibility changed. Run
`just lint gate` or `just lint full` before large handoffs.

## Examples

- **Trigger - diff cleanup**: *"Check code hygiene on my branch diff."*
  Scan `+` lines from `merge-base`, run scoped checks, and report:

```text
Code hygiene: 3 findings in 2 files (base: main)
Mechanical:
  ASCII         crates/kithara-stream/src/info.rs:117  arrow -> '->'
  Block label   crates/kithara-hls/src/loader.rs:91   '// setup mock' -> remove
For decision:
  Visibility    crates/kithara-net/src/port.rs:72     pub -> pub(crate)
```

- **Do NOT trigger**: *"Run a full crate quality assessment"* -> use
  `quality-assessment`.

## Limitations

- Does not rewrite untouched files or infer intent behind long public docs.
- `just lint style --fix` refuses dirty trees.

## Troubleshooting

- **`--fix` refuses dirty tree**: commit WIP first for an isolated patch.
- **Unused imports after deleting code**: run `just lint fast`.
- **Warning suppression temptation**: fix the root cause
  (`docs/guides/lint-policy.md`).
