---
name: run-kithara-app
description: Use when building or running Kithara desktop app by default, or gallery, iOS, and Android demos when asked.
metadata:
  author: kithara-team
  version: "1.0.0"
  tags:
    - kithara
    - build
    - run
    - platform
---

# Run Kithara App

Build and launch Kithara across supported surfaces using the repository `just` recipes rather than ad-hoc Cargo flags.

## Purpose

Use this skill when the user asks to run, launch, or smoke-test Kithara on desktop (default), the UI design-system gallery, iOS simulator, or Android emulator.

Do not invent raw platform commands or launch iOS/Android/gallery builds unless the user explicitly asks for that surface.

## Prerequisites

- Repository checked out at canonical root (`justfile` and `.config/just/platform.just` present).
- **Desktop / gallery**: Rust toolchain and `ffmpeg@8` installed (`brew install ffmpeg@8` on macOS for build headers).
- **Apple / iOS**: macOS with Xcode CLI tools initialized (`xcodebuild -checkFirstLaunchStatus`), `xcodegen`, and an iOS Simulator runtime matching `.config/ci-pins.toml`.
- **Android**: Android SDK, NDK, Java, and an existing AVD configured in `avdmanager`.

## Instructions

### 1. Choose the requested surface

| Request | Command | Notes |
|---|---|---|
| Default desktop app (`kithara-app`) | `just run` | Pass track paths/URLs after `--` if needed |
| Design-system gallery (standard) | `just gallery` | Releases build environment cleanly |
| Design-system gallery (retained host screenshots) | `cargo run -p kithara-ui-gallery --features masonry --bin gallery -- --host retained` | Explicit `--features masonry` required for retained host |
| iOS demo app on simulator | `just platform apple run` | Supports `--simulator <name>`, `--skip-framework` |
| Android demo APK on emulator | `just platform android run` | Boots AVD if needed; supports `--avd <name>`, `--debug` |

### 2. Run the selected target

1. Confirm whether custom track inputs or platform flags were requested (pass extra app args to `just run -- <track-path-or-url>`).
1. Run the mapped command directly without guessing alternative workspace binaries.
1. For retained gallery capture flags before invoking, check `--help` via `just gallery -- --help` or `cargo run -p kithara-ui-gallery --bin gallery -- --help`.

## Examples

- **Should trigger — default desktop run**:
  User: *"Run Kithara locally on desktop with `/tmp/sample.mp3`."*
  Command: `just run -- /tmp/sample.mp3`
- **Should trigger — explicit gallery retained host**:
  User: *"Launch the Kithara UI gallery with the retained host."*
  Command: `cargo run -p kithara-ui-gallery --features masonry --bin gallery -- --host retained`
- **Should trigger — explicit mobile demo**:
  User: *"Boot and run the Kithara iOS demo"* / *"Run the Android app on emulator"*.
  Commands: `just platform apple run` / `just platform android run`
- **Should NOT trigger — test suite or lint check**:
  *"Run unit tests"* or *"Check formatting"* -> run `just test` or `just lint fast` instead.

## Limitations

- `just platform apple run` requires macOS and Xcode; Linux/Windows hosts cannot execute Apple simulator builds.
- `just gallery` uses release defaults without `--features masonry`; only the explicit Cargo invocation enables the retained host mode.
- Mobile `run` commands install and launch demo apps; they do not substitute for full `just platform apple test` or `just platform android test` verification.

## Troubleshooting

- **Missing `ffmpeg@8` headers on macOS**: Install the keg-only formula (`brew install ffmpeg@8`); `justfile` resolves `PKG_CONFIG_PATH` automatically so `ffmpeg-next` links the pinned ABI.
- **CoreSimulator / Xcode error in `just platform apple run`**: Run `xcodebuild -checkFirstLaunchStatus` and verify a recent iPhone simulator exists (or pass `--simulator "<device-name>"`).
- **Android AVD missing or emulator fails to boot**: List available AVDs with `emulator -list-avds` or pass `--avd <name>`; verify Android SDK/NDK versions match `.config/ci-pins.toml`.
- **Dirty `core.bare` Git worktree error on desktop**: `just run` runs `_desktop-ready` automatically to repair linked-worktree metadata; inspect `git status` if a Cargo lock conflict persists.
