set shell := ["bash", "-euo", "pipefail", "-c"]
set working-directory := "../.."

# Type-check the workspace or a configured lane (`--lane=<name>`).
[default]
[positional-arguments]
workspace *ARGS:
    just _xtask check "$@"

# The compiler cache and incremental compilation exclude each other, and a
# workstation and a CI job want opposite halves of that trade. `xtask` owns the
# choice; see `kithara-devtools::sccache::clippy_cleared_for`.
[positional-arguments]
clippy *ARGS:
    just _xtask clippy "$@"

[positional-arguments]
clippy-fix *ARGS:
    #!/bin/sh
    set -eu
    exec cargo clippy --fix --workspace --all-targets "$@" -- -D warnings

doc:
    cargo doc --workspace --no-deps --open
