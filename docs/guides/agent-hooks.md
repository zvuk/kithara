# Agent Hooks

Use when editing tool adapters, hook behavior, or command routing. Hooks guard
workflows; repository lint recipes enforce code style and architecture.

## Execution Route

Claude and Codex send hook JSON on stdin to one entry point:

```text
tool adapter -> just _agent-hook
             -> _xtask-cached optional agent-hook
             -> cached xtask
```

- Adapters only check that `just` exists; `just` finds the nearest `justfile`.
- `_agent-hook` runs in `optional` mode: if the cache transport is missing, it
  warns and skips. After Rust starts, denials, malformed payloads, invalid
  config, and formatter failures propagate (no fail-open).
- Prime or refresh the shared cache (no hook install command exists):

```sh
just tooling xtask --help
just tooling refresh
```

## Payload Routing

`_agent-hook` parses `hook_event_name`, `tool_name`, and `tool_input` from stdin
and maps them to routes in `.config/xtask.toml` (no CLI discriminator):

```toml
[ext.agent_hook]
destructive_git_override_env = "KITHARA_AGENT_ALLOW_DESTRUCTIVE_GIT"

[[ext.agent_hook.routes]]
event = "pre-tool-use"
tool_kind = "shell"
handler = "command-guard"

[[ext.agent_hook.routes]]
event = "post-tool-use"
tool_kind = "file-edit"
handler = "format-edited-paths"
```

- Claude sends `PreToolUse` (`Bash`) and `PostToolUse` (`Write|Edit|MultiEdit`).
- Codex sends `PreToolUse` (`Bash`) and `PostToolUse` (`apply_patch`).
- Add new events or tools as typed payload mappings and routes, not launcher
  arguments.

## Command Guard

`command-guard` blocks common mistakes (scoped Cargo probes stay allowed):

- Broad raw tests (`cargo test`, `cargo nextest run`); use `just test`.
- Direct formatter gates; use `just fmt` or `just fmt check`.
- Outer timeouts around the full test harness.
- Destructive Git (`git reset --hard`, `git clean`, `git checkout -- ...`).
  The override env var still needs explicit user approval.

## Edited-Path Formatting

`format-edited-paths` formats only reported paths (delegating commands and
containment to `kithara-devtools`):

- `.rs`: nightly `rustfmt` with child-module traversal off.
- Non-Cargo `.toml`: Taplo.
- `.json` / `.jsonc`: `tidy-json`.
- Skips `Cargo.toml` (run `just fmt cargo`) and unknown extensions.

## Shared xtask Cache

```text
just tooling xtask <args> -> _xtask-ready -> current: cached run
                                          -> stale: single-flight refresh
                                          -> missing: Cargo bootstrap
                            _xtask-cached strict <args>
```

- Ignored `xtask/.xtask-cache` stores an absolute path to an immutable
  generation in the worktree Git dir. Warm runs bypass Cargo and Git.
- `[ext.xtask.cache]` in `.config/xtask.toml` owns inputs, retention, and
  cleanup grace. Hook route edits are runtime policy and never stale the binary.
- Hooks never refresh or block on the refresh lock; they use the last-good
  generation while a normal command refreshes.
- Refresh supervises the Cargo process group, reaps it if the parent exits, and
  refuses activation if inputs changed during build.
- Legacy `xtask/.agent-hook-cache` and `<git-dir>/kithara-agent-hook` stay
  ignored and unread; delete them after old agents exit.

## Tool Adapter Rule

Tool JSON files keep only event matchers and the `_agent-hook` call. Keep
policy, cache logic, root lookup, and formatting out of adapters.
