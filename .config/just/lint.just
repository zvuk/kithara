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

# Full CI chain: fast checks, xtask tests, quality scans, idioms, and struct twins.
# It runs every idiom check below, so it takes the shared part directly rather
# than through `fast`, whose two-check pass it would then repeat.
full:
    just lint _shared
    just test run --lane=tooling '--narrow=package(xtask)' --retries=0
    just quality unimock-check
    just quality rstest-audit
    just quality trait-mock-audit
    just quality trait-mock-exceptions
    just lint idioms
    just lint similarity --gate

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
    exec cargo "+${KITHARA_LOCKBUD_TOOLCHAIN:-nightly}" lockbud -k deadlock --workspace "$@"

unused-pub:
    cargo workspace-unused-pub
