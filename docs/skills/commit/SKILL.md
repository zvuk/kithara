---
name: commit
description: Use when linting, staging, and committing changes with Conventional Commits using just fmt and lint fast.
metadata:
  author: kithara-team
  version: "1.0.0"
  tags:
    - kithara
    - git
    - commit
    - lint
---

# Commit

Check formatting and gates, group related edits, and write Conventional Commits
without bypassing hooks.

## Purpose

Use when committing edits, splitting uncommitted work, or running commit
workflows. Do not use to draft PR descriptions (`pr`) or push unasked.

## Prerequisites

- Working tree with edits inside Kithara.
- `just`, `cargo`, and `git` on `PATH` (pre-commit runs `just lint fast`).

## Instructions

### 1. Inspect and group changes

1. Run `git status`, `git diff`, and `git diff --cached` to list edits.
1. Split unrelated intents (bugfix and docs) into separate commits; confirm
  ambiguous splits first.

### 2. Run lint and format gates

```bash
just lint fix <path>
just lint fast
```

- Run `just lint fix <path>` on edited paths first to strip excess comments
  and apply mechanical fixes.
- Inspect `git diff`, then run `just lint fast` (`fmt check`, `clippy`,
  `ast-grep`, `typos`, `arch`, `style`, fast `idioms`).
- Format-only failure: run `just fmt`, inspect the diff, and rerun
  `just lint fast`.
- Fix new errors; never suppress lints.

### 3. Stage and commit cleanly

1. Stage explicit paths (`git add path/to/file`); never run `git add -A`.
1. Never stage `.env`, secrets, or unrelated edits.
1. Use Conventional Commits: `type(scope): imperative lowercase summary` (< 72
  chars, no period).
1. Valid types: `feat`, `fix`, `refactor`, `docs`, `test`, `chore`; scopes are
  comma-separated crates or areas.
1. Keep subjects short; put extra context in the body:

```bash
git commit -m "$(cat <<'EOF'
fix(hls): avoid duplicate segment fetch on seek

Cancels superseded range requests before scheduling the post-seek window.
EOF
)"
```

1. Never pass `--no-verify`, `--amend` unasked, or `git push` unless asked.
1. Run `git status --short` after splitting commits.

## Examples

- **Trigger - split edits**: *"Commit my work."* (`loader.rs` and
  `docs/guides/tooling.md`). Run `just lint fix <path>` and `just lint fast`,
  make two commits (`fix(hls): ...`, `docs(tooling): ...`), and check
  `git status --short`.
- **Trigger - format diff**: run `just fmt`, rerun `just lint fast`, stage,
  commit.
- **Do NOT trigger**: *"Write a PR description"* -> use `pr`.

## Limitations

- `just lint fast` skips `xtask` tests (`just lint gate`) because hooks export
  `GIT_DIR`. Run `just lint gate` before merging.

## Troubleshooting

- **Hook fails after staging**: fix, stage, and make a new commit (no
  `--amend` unless asked).
- **`command-guard` rejects raw formatters, `cargo sort --check`, broad tests,
  or destructive git**: use `just fmt`, `just lint fast`, or `just test`. Use
  `KITHARA_AGENT_ALLOW_DESTRUCTIVE_GIT=1` only after user approval.
- **Pre-existing failure outside scope**: report the error; add no
  suppressions, baseline entries, or `--no-verify`.
