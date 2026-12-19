# Agent Hooks

Use this guide when you edit tool adapters, hook behavior, or command routing.
Hooks guard workflows; they do not set code style.
Repository lint recipes enforce architecture and Rust shape.

## Execution Route

Claude and Codex send hook JSON unchanged on stdin to one repository entry
point:

```text
tool adapter -> just _agent-hook
             -> _xtask-cached optional agent-hook
             -> cached xtask
```

Adapters only check that `just` is available.
They do not find the repository root, read agent-specific project-directory
variables, run Cargo, or select a hook subcommand.
Parent-directory lookup in `just` selects the nearest repository `justfile`.
The payload names the event and tool.

`_agent-hook` runs the generic cached xtask transport in `optional` mode.
If the transport is absent or unusable, it prints a warning and skips the guard.
After the Rust hook starts, it propagates policy denials, malformed payloads,
invalid config, and formatter failures to the calling agent.
It does not fail open.

No hook install command exists.
Prime or refresh the shared xtask cache with:

```sh
just tooling xtask --help
just tooling refresh
```

The first command bootstraps only when the cache is absent and refreshes only
when it is stale.
The second command forces a refresh.

## Payload Routing

`_agent-hook` has no `pre-bash` or `post-edit` CLI discriminator.
It parses `hook_event_name`, `tool_name`, and `tool_input` from stdin.
It maps them to typed event and tool kinds, then selects a configured handler.
Handler routes and the destructive-Git override variable live in
`.config/xtask.toml`:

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

Adapter matchers choose which tool events reach the hook.
Claude sends `PreToolUse` for `Bash` and `PostToolUse` for
`Write|Edit|MultiEdit`.
Codex sends `PreToolUse` for `Bash` and `PostToolUse` for `apply_patch`.
To support another event or tool, add a typed payload mapping and a route.
Do not add a new launcher argument.

## Command Guard

`command-guard` denies common expensive or destructive command mistakes:

- Broad raw test acceptance, such as unfiltered workspace `cargo test` or
  `cargo nextest run`. Use `just test`.
- Direct formatter gates that bypass the repository harness. Use `just fmt` or
  `just fmt check`.
- An outer timeout around the full test harness.
- Destructive Git commands, such as `git reset --hard`, `git clean`, or
  `git checkout -- ...`.

`.config/xtask.toml` configures the destructive-Git override variable.
Using that override still requires explicit user approval.
Scoped Cargo probes stay allowed.

## Edited-Path Formatting

`format-edited-paths` formats only the paths reported by the hook:

- `.rs`: nightly `rustfmt` with child-module traversal disabled.
- Non-Cargo `.toml`: Taplo.
- `.json` and `.jsonc`: `tidy-json`.

The handler skips `Cargo.toml` because its dependency-order rewrite is
workspace-wide. Run `just fmt cargo` explicitly.
The handler ignores unknown file types.
`kithara-devtools` owns formatter commands and path containment.
The hook does not duplicate formatter flags or scan the workspace.

## Shared xtask Cache

Agent hooks share the self-cache used by every `just` recipe that runs xtask.
The generic recipe graph is:

```text
just tooling xtask <args> -> _xtask-ready -> current: cached run
                                          -> stale: cached single-flight refresh
                                          -> missing: Cargo bootstrap
                            _xtask-cached strict <args>
```

The ignored `xtask/.xtask-cache` locator holds one absolute path to an
immutable generation under the concrete worktree Git directory.
A warm command reads that locator and starts the binary directly.
It does not start Cargo or Git.
Cargo runs only for a cold bootstrap or stale refresh, in the build directory
named by `_xtask-bootstrap` through `CARGO_TARGET_DIR`.

The `just` recipes only resolve the locator, make sure a current generation
exists, and run it.
Rust owns freshness, single-flight locking, publication, leases, and bounded
generation cleanup.
`[ext.xtask.cache]` in `.config/xtask.toml` holds typed cache policy: extra
inputs, retained generations, and cleanup grace period.
Hook route changes are runtime policy and do not make the binary stale by
themselves.

Hooks never refresh and never wait for the refresh lock.
They run the active last-good generation while a normal xtask command refreshes
in parallel.
Publication replaces the locator only after the new immutable generation
completes, so a failed build leaves the active generation intact.

The builder only returns a Cargo artifact; it cannot publish.
If the refresh parent exits, the supervisor stops and reaps the Cargo process
group.
The publisher compares source identities from before and after the build.
If an input changed during the build, the publisher refuses activation.

The legacy `xtask/.agent-hook-cache` locator stays ignored for checkout
transitions, but the new transport never reads it.
Its `<git-dir>/kithara-agent-hook` generations are legacy artifacts.
You can remove them after old agent processes exit.

## Tool Adapter Rule

Tool-specific JSON files hold only event matchers and the small command that
calls `_agent-hook`.
Keep policy, cache ownership, root discovery, and formatter behavior out of
adapters.
