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

Use to run, launch, or smoke-test desktop (default), UI gallery, iOS
simulator, or Android emulator. Build non-desktop surfaces only when asked.

## Prerequisites

- Repo checkout with `justfile` and `.config/just/platform.just`.
- **Desktop and gallery**: Rust and `ffmpeg@8` (`brew install ffmpeg@8`).
- **Apple / iOS**: macOS, Xcode CLI (`xcodebuild -checkFirstLaunchStatus`),
  `xcodegen`, and matching simulator runtime (`.config/ci-pins.toml`).
- **Android**: SDK, NDK, Java, and an AVD in `avdmanager`.

## Instructions

### 1. Choose the requested surface

| Request | Command | Notes |
| --- | --- | --- |
| Desktop (`kithara-app`) | `just run` | Pass tracks after `--` |
| UI gallery (standard) | `just gallery` | Release build |
| UI gallery (retained host) | `cargo run -p kithara-ui-gallery --features masonry --bin gallery -- --host retained` | Needs `masonry` feature |
| iOS demo on simulator | `just platform apple run` | `--simulator <name>`, `--skip-framework` |
| Android demo on emulator | `just platform android run` | `--avd <name>`, `--debug` |

### 2. Run the selected target

1. Check for custom tracks or platform flags.
1. Pass app args after `just run -- <track-path-or-url>`.
1. Run the matching recipe directly.
1. Inspect gallery flags with `just gallery -- --help`.

## Examples

- **Trigger - desktop**: *"Run Kithara with `/tmp/sample.mp3`."* ->
  `just run -- /tmp/sample.mp3`.
- **Trigger - retained gallery**: *"Launch gallery with retained host."* ->
  `cargo run -p kithara-ui-gallery --features masonry --bin gallery -- --host retained`.
- **Trigger - mobile**: `just platform apple run` or `just platform android run`.
- **Do NOT trigger**: *"Run unit tests"* -> `just test`; *"Check format"* ->
  `just lint fast`.

## Limitations

- `just platform apple run` needs macOS and Xcode.
- `just gallery` omits `--features masonry`; only the Cargo command enables
  retained host mode.
- Mobile `run` recipes do not replace `just platform apple test` or
  `just platform android test`.

## Troubleshooting

- **Missing `ffmpeg@8` headers on macOS**: run `brew install ffmpeg@8`.
- **Xcode or simulator error**: run `xcodebuild -checkFirstLaunchStatus` or
  pass `--simulator "<device-name>"`.
- **Android AVD error**: list with `emulator -list-avds` or pass `--avd <name>`.
- **`core.bare` worktree error**: `just run` runs `_desktop-ready` to fix
  linked-worktree metadata; check `git status` on lock errors.
