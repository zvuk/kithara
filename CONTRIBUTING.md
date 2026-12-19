# Contributing to kithara

Bug reports, feature requests, and pull requests are welcome. For a large
change, open an issue first to agree on the design.

## Setup

System packages: `libasound2-dev` on Linux, Xcode Command Line Tools on macOS.

```bash
git clone https://github.com/zvuk/kithara.git && cd kithara
cargo install just --locked
just tooling install                       # nextest, ast-grep, typos, formatters, audits
cargo install cargo-hakari --locked
rustup toolchain install nightly --component rustfmt
```

Optional: `prek install -f` (`pip install prek`) runs `just lint fast` before
each commit.

## Everyday commands

| Command | Role |
| --- | --- |
| `just test` | Product test suite (nextest, virtual clock) |
| `just test run seek` | Tests matching `seek` |
| `just test run -E 'package(kithara-hls)'` | Nextest filter expression |
| `just test all` | Suite plus doc-tests |
| `just fmt` | Format Rust, TOML, JSON, and Markdown |
| `just check clippy` | Clippy on the workspace |
| `just lint fast` | Format, Clippy, ast-grep, typos, arch, and style checks |
| `cargo run -p kithara-app` | Desktop demo app |

Recipes live in `.config/just/`. [TESTING.md](TESTING.md) documents the test
harness and virtual clock.

## Pull requests

Before you open a PR:

```bash
just fmt check
just lint fast
just test
```

- One change per PR, with a test that fails without it.
- Use [Conventional Commits](https://www.conventionalcommits.org/):
  `fix(hls): ...`, `feat(play): ...`.
- Fix warnings and lint findings. Do not add suppressions.

[AGENTS.md](AGENTS.md) holds the repo rules for human and AI contributors. Crate
contracts live on the [wiki](https://github.com/zvuk/kithara/wiki/kithara).

## Mobile builds

**Android AAR.** Needs NDK (`ANDROID_NDK_HOME`), `cargo-ndk`, and targets
`aarch64-linux-android` and `x86_64-linux-android`.

```bash
just platform android aar
```

Outputs: `android/lib/build/outputs/aar/kithara.aar` and `kithara-okhttp.aar`
(HTTP over OkHttp). See [android/README.md](android/README.md).

**Apple XCFramework.** Needs Xcode and targets `aarch64-apple-ios`,
`aarch64-apple-ios-sim`, `aarch64-apple-darwin`, and `x86_64-apple-darwin`.

```bash
just platform apple xcframework                   # release
just platform apple xcframework --profile debug   # faster local build
```

Output: `apple/KitharaFFIInternal.xcframework`. To build an app against a local
checkout, set `KITHARA_DIR=/path/to/kithara KITHARA_LOCAL_DEV=1`. See
[apple/README.md](apple/README.md).

## License

Contributions use [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
