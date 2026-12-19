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

Build and launch Kithara with repository `just` recipes instead of ad-hoc Cargo
flags.

## Purpose

Use this skill when the user asks to run, launch, or smoke-test Kithara on
desktop (default), the UI gallery, iOS simulator, or Android emulator.

Do not invent raw platform commands or build iOS, Android, or gallery targets
unless the user asks for that surface.

## Prerequisites

- Repo checkout with `justfile` and `.config/just/platform.just`.
- **Desktop and gallery**: Rust toolchain and `ffmpeg@8` (`brew install ffmpeg@8`
  on macOS).
- **Apple and iOS**: macOS with Xcode CLI tools (`xcodebuild -checkFirstLaunchStatus`),
  `xcodegen`, and a simulator runtime matching `.config/ci-pins.toml`.
- **Android**: Android SDK, NDK, Java, and an AVD configured in `avdmanager`.

## Instructions

### 1. Choose the requested surface

| Request | Command | Notes |
| --- | --- | --- |
| Default desktop app (`kithara-app`) | `just run` | Pass track paths or URLs after `--` |
| UI gallery (standard) | `just gallery` | Builds release mode cleanly |
| UI gallery (retained host screenshots) | `cargo run -p kithara-ui-gallery --features masonry --bin gallery -- --host retained` | Needs `--features masonry` |
| iOS demo on simulator | `just platform apple run` | Supports `--simulator <name>`, `--skip-framework` |
| Android demo APK on emulator | `just platform android run` | Boots AVD; supports `--avd <name>`, `--debug` |

### 2. Run the selected target

1. Check if custom track inputs or platform flags were requested.
1. Pass extra app arguments to `just run -- <track-path-or-url>`.
1. Run the matching recipe directly.
1. Check gallery capture flags with `just gallery -- --help` or
  `cargo run -p kithara-ui-gallery --bin gallery -- --help`.

## Examples

- **Trigger - default desktop run**:
  User: *"Run Kithara locally on desktop with `/tmp/sample.mp3`."*
  Command: `just run -- /tmp/sample.mp3`
- **Trigger - explicit gallery retained host**:
  User: *"Launch the Kithara UI gallery with the retained host."*
  Command: `cargo run -p kithara-ui-gallery --features masonry --bin gallery -- --host retained`
- **Trigger - explicit mobile demo**:
  User: *"Boot and run the Kithara iOS demo"* or *"Run the Android app on emulator"*.
  Commands: `just platform apple run` or `just platform android run`.
- **Do NOT trigger - test suite or lint**:
  *"Run unit tests"* or *"Check formatting"* -> run `just test` or `just lint fast`.

## Limitations

- `just platform apple run` needs macOS and Xcode. Linux and Windows hosts
  cannot build Apple simulator apps.
- `just gallery` omits `--features masonry`. Only the explicit Cargo command
  enables retained host mode.
- Mobile `run` recipes install and launch demo apps. They do not replace
  `just platform apple test` or `just platform android test`.

## Troubleshooting

- **Missing `ffmpeg@8` headers on macOS**: Install `brew install ffmpeg@8`.
  `justfile` sets `PKG_CONFIG_PATH` so `ffmpeg-next` links the pinned ABI.
- **CoreSimulator or Xcode error**: Run `xcodebuild -checkFirstLaunchStatus` and
  check simulator list (or pass `--simulator "<device-name>"`).
- **Android AVD missing or boot failure**: List AVDs with `emulator -list-avds`
  or pass `--avd <name>`. Check SDK and NDK versions in `.config/ci-pins.toml`.
- **Dirty `core.bare` Git worktree error**: `just run` runs `_desktop-ready` to
  fix linked-worktree metadata. Check `git status` if a Cargo lock persists.
