---
name: commit
description: Use when linting, staging, and committing changes with Conventional Commits via just fmt and lint fast.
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

Validate formatting and project gates, group coherent changes cleanly, and record Conventional Commits without bypassing hooks.

## Purpose

Use this skill when the user asks to commit changes, split uncommitted work into clean commits, or invoke commit workflows.

Do not use this skill to write PR descriptions (use `pr`) or push branches unasked.

## Prerequisites

- Working tree with staged or unstaged changes inside Kithara.
- `just`, `cargo`, and `git` available on `PATH` (pre-commit hooks invoke `just lint fast`).

## Instructions

### 1. Inspect and group changes

1. Run `git status` (never `-uall`) and `git diff` / `git diff --cached` to inventory touched files.
1. Propose splitting changes into separate commits when intents are unrelated (e.g., core bugfix vs documentation/CI tweak) and confirm grouping with the user before staging if ambiguous.

### 2. Run repository format and lint gates

Use Kithara's `just` recipes matching `AGENTS.md` and `command-guard` (never raw `cargo fmt -p` or `cargo clippy -p`):

```bash
just fmt check
just lint fast
```

- If `just fmt check` fails, run `just fmt` to apply deterministic formatting, inspect the resulting diff, and re-run `just fmt check`.
- If `just lint fast` fails on newly introduced code, fix all reported errors before committing.

### 3. Stage and commit cleanly

1. Stage explicit file paths (`git add path/to/file`). Never run `git add -A` or `git add .`, and never stage `.env`, secrets, or unrelated user modifications.
1. Follow **Conventional Commits** (`type(scope): imperative lowercase summary` under 72 chars, no trailing period; types: `feat`, `fix`, `refactor`, `docs`, `test`, `chore`; optional comma-separated crate/area scopes such as `hls,audio` or `tooling`).
1. Pass commit messages via HEREDOC:

```bash
git commit -m "$(cat <<'EOF'
fix(hls): avoid duplicate segment fetch on seek

Cancels superseded range requests before scheduling the post-seek window.
EOF
)"
```

1. Verify clean state with `git status --short`. Never pass `--no-verify`, never `--amend` unasked, and never `git push` unless explicitly requested.

## Examples

- **Should trigger — multi-intent split before committing**:
  User: *"Commit my work."* (`git status` shows edits in `crates/kithara-hls/src/loader.rs` and `docs/guides/tooling.md`).
  Action: Run `just fmt check && just lint fast`, propose two separate commits (`fix(hls): ...` and `docs(tooling): ...`), stage explicit paths per commit, verify with `git status --short`.
- **Should trigger — formatting check fixes before commit**:
  `just fmt check` fails -> run `just fmt` -> re-run `just lint fast` -> stage and commit.
- **Should NOT trigger — PR body generation**:
  *"Write a PR description for this branch"* -> use `pr`.

## Limitations

- `just lint fast` intentionally omits `xtask` unit tests (`just lint gate`), because pre-commit hooks set `GIT_DIR` in the environment. Run `just lint gate` separately outside a commit hook before merging.

## Troubleshooting

- **Pre-commit hook fails after staging**: Fix all reported diagnostics, stage the fix, and create a **new** commit rather than using `--amend` unless requested.
- **`command-guard` rejects raw `cargo fmt -p` or `cargo clippy -p`**: Switch immediately to `just fmt`, `just fmt check`, `just check clippy`, or `just lint fast`.
- **Pre-existing failure outside touched files**: Report the exact failure clearly to the user; do not silence lints with `#[allow(...)]` or baseline entries, and do not bypass hooks with `--no-verify`.
