# Contributing to kithara

Bug reports, features, and PRs are welcome. Open an issue first for large
changes.

## Setup

Install `libasound2-dev` (Linux) or Xcode CLI Tools (macOS).

```bash
git clone https://github.com/zvuk/kithara.git && cd kithara
cargo install just --locked
just tooling install
cargo install cargo-hakari --locked
rustup toolchain install nightly --component rustfmt
```

Optional: `prek install -f` (`pip install prek`) runs `just lint fast` on
commit.

## Everyday commands

| Command | Role |
| --- | --- |
| `just test` | Product suite (virtual clock) |
| `just test run seek` | Substring filter `seek` |
| `just test run -E 'package(kithara-hls)'` | Nextest filter |
| `just test all` | Suite + doc-tests |
| `just fmt` | Format Rust, TOML, JSON, MD |
| `just check clippy` | Workspace Clippy |
| `just lint fast` | Fmt, Clippy, ast-grep, typos, arch, style |
| `cargo run -p kithara-app` | Desktop demo |

Recipes: `.config/just/`. Test harness: [TESTING.md](TESTING.md).

## Pull requests

```bash
just fmt check
just lint fast
just test
```

- One change per PR, with a test failing without it.
- [Conventional Commits](https://www.conventionalcommits.org/): `fix(hls): ...`.
- Fix warnings and lints; add no suppressions.

Rules: [AGENTS.md](AGENTS.md). Contracts:
[wiki](https://github.com/zvuk/kithara/wiki/kithara).

## Mobile builds

**Android AAR** (`ANDROID_NDK_HOME`, `cargo-ndk`, `aarch64-linux-android`,
`x86_64-linux-android`): `just platform android aar` outputs `kithara.aar` and
`kithara-okhttp.aar` in `android/lib/build/outputs/aar/`. See
[android/README.md](android/README.md).

**Apple XCFramework** (Xcode, `aarch64-apple-ios`, `aarch64-apple-ios-sim`,
`aarch64-apple-darwin`, `x86_64-apple-darwin`):

```bash
just platform apple xcframework                   # release
just platform apple xcframework --profile debug   # debug
```

Output: `apple/KitharaFFIInternal.xcframework`. Local app override:
`KITHARA_DIR=/path/to/kithara KITHARA_LOCAL_DEV=1`. See
[apple/README.md](apple/README.md).

## License

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
