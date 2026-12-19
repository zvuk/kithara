<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-app

The desktop DJ demo built on the engine. It includes two decks with waveforms,
BPM and beat sync, a mixer with EQ and crossfader, tempo with key lock, and a
track library. It also builds for the browser (WebGPU).

<p align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/docs/assets/kithara-app.webp" alt="kithara-app: two decks with waveforms, mixer, and library" width="100%">

</p>

## Usage

```bash
cargo run -p kithara-app --release -- <FILE_OR_URL> [<FILE_OR_URL> ...]
```

Inspect the CLI without opening a window or audio device:

```sh,doctest
cargo run --locked --profile test-release -p kithara-app --bin kithara -- --help
```

The embedded configuration supplies the default Startup playlist. Build with
`--features zvuk` to include the Zvuk catalogue; other build options are
listed in [Cargo.toml](Cargo.toml).

### macOS application

```bash
just release app --identity 'Apple Development: Your Name (TEAMID)'
```

Builds a signed universal macOS 13+ app in `target/release-app/Kithara.app`
and `Kithara-macos-universal.zip` at the workspace root. See the
[distribution contract](https://github.com/zvuk/kithara/wiki/kithara-app#signed-macos-distribution)
for signing prerequisites and recipient instructions.

### Configuration and logs

`--config <path>` overlays the embedded `app.yaml`; `--dump-config` prints
the merged document. Bundled macOS apps keep user configuration in
`~/Library/Application Support/Kithara/kithara.yaml`.

Packaged macOS apps log to Console.app; local builds use `app.log`.
See [runtime logging](https://github.com/zvuk/kithara/wiki/kithara-app#runtime-logging)
for filters and destination settings.

### Browser

```bash
just platform wasm build --package kithara-app
```

Builds `dist/` for a WebGPU browser. Serve it with cross-origin isolation
(`Cross-Origin-Opener-Policy: same-origin`,
`Cross-Origin-Embedder-Policy: require-corp`); `dist/_headers` sets both on
hosts that read it.

## Integration

See the [crate contract](https://github.com/zvuk/kithara/wiki/kithara-app)
for ownership, configuration, and lifecycle details.
