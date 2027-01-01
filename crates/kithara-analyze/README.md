<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-analyze

Analyze a batch of audio tracks and export one record per track, as JSON or as
a binary analysis document. Sources open through Kithara's file and HLS loaders at their decoded native sample rate.
Offline analysis disables playback gapless trimming and keeps the decoder's raw source frame axis.
The reported media origin maps that axis to track-media seconds.
The default analysis includes waveform, beat and musical key.

## Usage

Inspect the built analyzer's CLI without reading media or loading a model:

```sh,doctest
cargo run --locked --profile test-release -p kithara-analyze -- --help
```

```sh
cargo run -p kithara-analyze -- /music/one.flac https://host/two.mp3
cargo run -p kithara-analyze -- --artifacts beat,key --jobs 4 --out ./analysis - < tracks.ndjson
cargo run -p kithara-analyze -- --waveform-fold 10 /music/one.flac
cargo run -p kithara-analyze -- --format binary --out ./analysis /music/one.flac
```

Paths and URLs use the file stem as their identifier. With `-`, standard input
contains one object per line:

```json
{"id":"one","src":"/music/one.flac"}
{"id":"two","src":"https://host/two.mp3"}
```

Identifiers must be distinct single file names. All input is validated before
analysis starts. `--jobs` defaults to the available processor count and limits
concurrent source loads and passes. Records are written in completion order;
one job processes the input in order.

`--artifacts waveform,beat,key` selects the analyzers to build. `--waveform-fold`
is a positive integer, 1 by default: factor 10 folds ten native waveform columns
into each bucket. `--format json` (default) or `--format binary` selects the
record encoding; one run writes one format, and any other value is a usage
error. `--format binary` requires `--out`: a binary record has no line
delimiter.

Without `--out`, stdout contains one JSON line per record and diagnostics go to
stderr. `--out DIR` writes to a same-directory temporary file and flushes it.
It publishes the file as `<id>.json` (or `<id>.analysis` for binary) without
replacing an occupied path. Conflicts keep the existing file and exit 1. On Unix
without no-replace rename, publication uses a hard link and removes the
temporary name. Cleanup errors can leave an extra temporary hard link to the
completed file.

The decoder uses the platform default. With the `symphonia` feature enabled,
pass `--symphonia` to select Symphonia for one batch.

### Pop mixing baseline

The [pop mixing guide](../kithara-analyze/docs/pop-mixing.md) describes the public
controls, private corpus, and independent scoring receipts.

## Key Types

Complete and incomplete records include `id`, `src`, `status`, `tool_version`,
`decoder_backend`, `fingerprint`, `source`, `coverage`, and `missing`.
Artifact fields include `beat`, `grid`, `grid_unavailable`, `grid_support`,
`key`, and `waveform`. Absent artifacts are null.

Markers and half-open `grid_support.clean_spans` use raw source frames.
The grid uses media seconds. Without a complete drift window,
`grid_support.phase_drift_seconds` is null.

Waveform records include the bucket span and four companded heights per side.
Each `[left, right]` bucket lists low, low_mid, high_mid, and high in order.
At 48 kHz a column spans 64 frames.

Failed records carry `id`, `src`, `status: "failed"` and `error`. Cancelled
records carry `id`, `src` and `status: "cancelled"`.

A binary record is the track's `TrackAnalysis` snapshot exactly as `write_to`
encodes it, with the track identifier as its token; read it with
`TrackAnalysis::try_from(&[u8])`. Nothing else marks an incomplete pass: the
read snapshot is settled, `is_complete()` is false and `missing()` returns the
ranges the JSON record lists as `missing`. A failed or cancelled track writes
no binary file; instead a warning on stderr names its `id`, `src`, `status` and,
for a failure, the `cause`.

SIGINT cancels in-flight tracks, preserves written records and leaves queued
tracks without records.
Exit codes are 0 for complete/incomplete records, 1 for failure or cancellation,
and 2 for invalid input or options.

## Features

Default features are `beat-nn-small`, `symphonia` and `fdk-aac`. Alternative beat
features are `beat-nn-full`, `beat-nn-full-int8` and `beat-dsp`. A server build
selects the full model explicitly:

```sh
cargo build -p kithara-analyze --release --no-default-features --features beat-nn-full,symphonia,fdk-aac
```

The beat fingerprint identifies the selected model.

## Integration

The [kithara-analysis contract](https://github.com/zvuk/kithara/wiki/kithara-analysis)
owns analysis snapshots, fingerprints and terminal outcomes.
