set shell := ["bash", "-euo", "pipefail", "-c"]
set working-directory := "../.."

# Run all workspace architecture, style, and idiom ratchets.
[default]
[positional-arguments]
all *ARGS:
    just _xtask lint "$@"

[positional-arguments]
arch *ARGS:
    just _xtask lint arch "$@"

[positional-arguments]
style *ARGS:
    just _xtask lint style "$@"

[positional-arguments]
idioms *ARGS:
    just _xtask lint idioms "$@"

_shared:
    just deps hakari-check
    just fmt check
    just check clippy
    just lint ast-grep
    just lint typos
    just lint arch
    just lint style

# Fast local chain: formatting, Clippy, ast-grep, typos, and both ratchets.
# `pure_collect_loop` is not in this chain or in `gate`. It runs with
# `just lint idioms`, and therefore with `static` and `full`.
fast:
    just lint _shared
    just lint idioms --check derivable_getter --check derivable_delegation

# Merge gate chain: the fast chain plus this tool's own tests. They resolve the
# shipped package graph and the configured lane commands as they stand, so they
# answer a diff and belong before a merge rather than after it. They stay out of
# `fast`, which the commit hook runs: a git hook exports `GIT_DIR`, and the tests
# that drive temporary repositories inherit it.
gate:
    just lint fast
    just test run --lane=tooling '--narrow=package(xtask)' --retries=0

# Every static gate, with no test execution: the scan chain CI's lint lane runs,
# and the first half of `full`. Keeping the scans ahead of any test keeps a test
# failure from hiding a scan result.
static:
    just lint _shared
    just quality unimock-check
    just quality rstest-audit
    just quality trait-mock-audit
    just quality trait-mock-exceptions
    just lint idioms
    just lint similarity --gate

# Complete standalone chain: every static gate, then the tooling tests. CI runs
# the static half in `linux-lint` and the tests once in `linux-tooling`.
full:
    just lint static
    just test run --lane=tooling '--narrow=package(xtask)' --retries=0

# Apply the existing mechanical autofixes to the given workspace-relative
# paths, then format those paths. Without a path the command refuses, so it
# does not rewrite the workspace or another owner's dirty files. Formatting
# stays on the same paths; `just fmt` remains the whole-tree command. A step
# that still reports diagnostics does not skip the rest. Inspect the diff
# before committing. The commit hook and CI stay check-only.
[positional-arguments]
fix *PATHS:
    #!/usr/bin/env bash
    set -uo pipefail
    if [ "$#" -eq 0 ]; then
      echo "just lint fix requires a workspace-relative path. It does not rewrite the workspace." >&2
      exit 2
    fi
    status=0
    path_args=()
    for path in "$@"; do
      path_args+=(--path "$path")
    done
    just lint ast-grep --fix --allow-dirty -- "$@" || status=1
    just lint style --fix --allow-dirty "${path_args[@]}" || status=1
    just lint idioms --fix --allow-dirty "${path_args[@]}" || status=1
    just lint typos --fix --allow-dirty -- "$@" || status=1
    for path in "$@"; do
      just _xtask format --allow-dirty -- "$path" || status=1
    done
    exit "$status"

# Deterministic offline Tier 1 validation for Kithara-owned skills (skips
# upstream vendor skills marked with `generatedBy:`).
skills:
    #!/usr/bin/env bash
    set -euo pipefail
    out_dir=$(mktemp -d)
    trap 'rm -rf "$out_dir"' EXIT
    for dir in docs/skills/*/; do
      skill_file="${dir}SKILL.md"
      [ -f "$skill_file" ] || continue
      if grep -qE '^\s*generatedBy:' "$skill_file"; then
        continue
      fi
      skillevaluator validate "${dir%/}" --tiers 1 --no-llm -o "$out_dir"
    done

[positional-arguments]
ast-grep *ARGS:
    just _xtask ast-grep "$@"

[positional-arguments]
audit-clippy *ARGS:
    just _xtask audit-clippy "$@"

[positional-arguments]
typos *ARGS:
    just _xtask typos "$@"

[positional-arguments]
similarity *ARGS:
    just _xtask similarity "$@"

[positional-arguments]
deadlock *ARGS:
    toolchain="${KITHARA_LOCKBUD_TOOLCHAIN:-$(sed -nE 's/^lockbud_toolchain = "([^"]+)"$/\1/p' .config/ci-pins.toml)}"; \
    test -n "$toolchain"; \
    exec cargo "+$toolchain" lockbud -k deadlock -- --workspace "$@"

unused-pub:
    cargo workspace-unused-pub
