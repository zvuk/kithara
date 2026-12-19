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

Check formatting and project gates, group related changes, and write
Conventional Commits without bypassing hooks.

## Purpose

Use this skill when the user asks to commit edits, split uncommitted work into
clean commits, or run commit workflows.

Do not use this skill to draft PR descriptions (use `pr`) or push branches
unasked.

## Prerequisites

- Working tree with staged or unstaged edits inside Kithara.
- `just`, `cargo`, and `git` on `PATH` (pre-commit hooks run `just lint fast`).

## Instructions

### 1. Inspect and group changes

1. Inspect `git status`, `git diff`, and `git diff --cached` to list edits.
1. Split unrelated intents (for example, bugfix and docs) into separate
  commits. Confirm ambiguous grouping with the user first.

### 2. Run lint and format gates

Run Kithara's `just` recipe from `AGENTS.md` so all gates run together:

```bash
just lint fast
```

- `just lint fast` runs `just fmt check`, `just check clippy`, `ast-grep`,
  `typos`, `arch`, and `style`.
- For mechanical fixes, run `just lint fix <path>`. The path is required and
  formatting stays on that path. Inspect the diff and rerun `just lint fast`.
- If only formatting fails, run `just fmt`, review the diff, and rerun
  `just lint fast`.
- `just fmt` only formats files. The commit hook runs `just lint fast` and does
  not rewrite files or push.
- Fix new errors before committing. Do not suppress lints.

### 3. Stage and commit cleanly

1. Stage explicit paths (`git add path/to/file`). Do not run `git add -A`.
1. Never stage `.env`, secrets, or unrelated edits.
1. Use **Conventional Commits**: `type(scope): imperative lowercase summary`
  under 72 chars with no trailing period.
1. Valid types: `feat`, `fix`, `refactor`, `docs`, `test`, `chore`. Scopes use
  comma-separated crate or area names (for example, `hls,audio` or `tooling`).
1. Keep subjects short. Put multi-sentence context in the body:

```bash
git commit -m "$(cat <<'EOF'
fix(hls): avoid duplicate segment fetch on seek

Cancels superseded range requests before scheduling the post-seek window.
EOF
)"
```

1. Do not pass `--no-verify`, `--amend` unasked, or `git push` unless asked.
1. After splitting commits, check the remaining tree with `git status --short`.

## Examples

- **Trigger - split unrelated edits**:
  User: *"Commit my work."* (`git status` shows `crates/kithara-hls/src/loader.rs`
  and `docs/guides/tooling.md`).
  Action: Run `just lint fast`, propose two commits (`fix(hls): ...` and
  `docs(tooling): ...`), stage explicit paths, and check `git status --short`.
- **Trigger - formatting fixes before commit**:
  `just lint fast` reports format diffs -> run `just fmt` -> rerun
  `just lint fast` -> stage and commit.
- **Do NOT trigger - PR description**:
  *"Write a PR description for this branch"* -> use `pr`.

## Limitations

- `just lint fast` skips `xtask` tests (`just lint gate`) because commit hooks
  export `GIT_DIR`. Run `just lint gate` outside a hook before merging.

## Troubleshooting

- **Pre-commit hook fails after staging**: Fix reported errors, stage the fix,
  and create a **new** commit. Do not use `--amend` unless asked.
- **`command-guard` rejects raw formatters, `cargo sort --check`, broad tests,
  or destructive git**: Use `just fmt`, `just lint fast`, or `just test`. Set
  `KITHARA_AGENT_ALLOW_DESTRUCTIVE_GIT=1` only after user approval.
- **Pre-existing failure outside touched files**: Report the exact error. Do not
  add `#[allow(...)]`, baseline entries, or `--no-verify`.
