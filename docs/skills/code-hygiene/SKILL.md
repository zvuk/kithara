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

Check diff-scoped hygiene in Kithara. Remove noise comments, keep API docs
concise, enforce ASCII English and ASD-STE100 prose, narrow visibility to
`pub(crate)`, and keep crate boundaries.

## Purpose

Use this skill before a commit or after writing Rust code. Run it to check
hygiene, drop redundant comments, check doc comments, or fix diff style.

Do not scan unchanged legacy files across the workspace or edit lint baselines.

## Prerequisites

- Git checkout with uncommitted edits or a branch forked from `main`.
- `just` and workspace linters (`just lint style`, `just lint typos`,
  `just lint ast-grep`).

## Instructions

### 1. Select diff scope

- Uncommitted edits: inspect `git diff` and `git diff --cached`.
- Committed branch: inspect `git diff "$(git merge-base HEAD main)..HEAD"`.
- Review **added and modified `+` lines** and nearby context only. Ignore
  generated `Cargo.lock` and `kithara-workspace-hack`.

### 2. Apply hygiene rules

1. **Inline `//` comments**: Keep inline `//` strictly for machine markup
  (`SAFETY:`, `ast-grep-ignore:`, `xtask-lint-ignore:`). Delete narration
  (`// i += 1`), block labels, and divider banners. Extract clear helpers
  instead. Move non-obvious invariants to `///` docs, clearer code, or tests.
1. **Process markers**: Delete `TODO`, `FIXME`, `HACK`, `XXX`, phase markers
  (`stage 2`), commit hashes, and notes like "for now" or "later".
1. **Doc comments (`///` / `//!`)**: Keep 1-3 line API contracts on `pub`
  items. Delete docs on `#[test]` functions and trivial private helpers. Move
  long contracts to wiki or guides.
1. **ASD-STE100 prose**: Follow `docs/guides/writing-style.md` for changed docs
  and doc comments. Keep sentences short, active, and free of contractions or
  filler.
1. **ASCII and English**: Replace non-ASCII arrows, dashes, curly quotes,
  box-drawing diagrams, and non-English text with ASCII English.
1. **ASCII-art removal**: Replace box diagrams in `///` / `//!` with short
  prose and signatures.
1. **Minimum visibility (`unreachable_pub`)**: Use `pub(crate)` unless exported
  or required by traits or FFI. Add `#[non_exhaustive]` on cross-crate public
  types.
1. **Platform gates**: Do not repeat `#[cfg(...)]` on individual `use`, `const`,
  `fn`, `impl`, sibling `mod`, or test items. Gate one `mod tests` with one
  attribute. Group small helpers in one inline `platform` module
  (`docs/guides/rust-shape.md`).
1. **Layer boundaries**: Keep platform specifics and shared media types in
  canonical owner crates (`AGENTS.md`). Do not link wiki or repo docs from
  Rust comments. Avoid cryptic abbreviations.

### 3. Run scoped checks and sort fixes

```bash
just lint style --check comment_hygiene --check doc_ste --path <path>
just lint typos <path>
just lint ast-grep <path>
```

- Sort findings into **Mechanical** and **Judgment** groups. For mechanical
  items (ASCII, narration, banners, markers), ask or run `--fix` on a clean tree.
  For judgment items (long docs, visibility, boundary leaks, renames), report
  without silent edits.
- Never silence findings with `#[allow(...)]` or `baseline.toml` (`AGENTS.md`).

### 4. Check after approved edits

```bash
just lint fast
```

`just lint fast` covers format, Clippy, ast-grep, typos, arch, and style. Run
`just test ...` only when behavior or visibility changed. Run `just lint gate`
or `just lint full` before handing off large refactors.

## Examples

- **Trigger - diff cleanup before PR**:
  User: *"Check code hygiene on my branch diff."*
  Extract `+` lines from `merge-base`, run scoped style checks, and report:

```text
Code hygiene: 3 findings in 2 files (base: main)
Mechanical:
  ASCII         crates/kithara-stream/src/info.rs:117  arrow -> '->'
  Block label   crates/kithara-hls/src/loader.rs:91   '// setup mock' -> helper/remove
For decision:
  Visibility    crates/kithara-net/src/port.rs:72     pub -> pub(crate)
```

- **Do NOT trigger - deep architectural debt report**:
  *"Run a full crate quality assessment"* -> use `quality-assessment`.

## Limitations

- Does not rewrite untouched files or infer intent behind long public docs.
- `just lint style --fix` refuses dirty trees unless committed first (avoid
  `--allow-dirty` to keep diffs reviewable).

## Troubleshooting

- **`--fix` refuses due to dirty tree**: Commit work in progress first so
  `--fix` produces an isolated patch.
- **Unused imports after deleting dead code**: Run `just lint fast` to catch
  unused `use` items.
- **Temptation to suppress warnings**: Fix the root cause instead of editing
  `baseline.toml` or adding `#[allow(...)]` (`docs/guides/lint-policy.md`).
